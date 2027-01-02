//! Zero-copy Linux single-app GPU streamer (`g3d-desk worker --mode app`).
//!
//! Runs a private pure-Rust `glyph-wayland` compositor advertising NVIDIA's headless EGL DMA-BUF
//! formats/modifiers (`0 MiB` VRAM on query), launches the target app (natively on Wayland or
//! wrapped in `gamescope --backend wayland` for X11/Steam/Proton/LWJGL games), and feeds every
//! committed GPU DMA-BUF frame zero-copy straight into `session::run_desk_session_with_identity`
//! (NVENC HEVC -> QUIC `latest_wins` -> Stage VideoToolbox `IOSurface`).
//!
//! Audio isolation: creates a client-scoped PipeWire `support.null-audio-sink` (`object.linger =
//! false`) BEFORE spawning the app (`PULSE_SINK` / `PIPEWIRE_NODE`) and serves ONLY that sink's
//! monitor over `stage.app.<id>.rt/v1`, keeping the host's physical speakers silent.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_media::keymap::{mouse_button_to_evdev, w3c_to_evdev};
use glyph_media::linux_cuda::{
    query_dmabuf_egl_modifiers, DamageRect, LinuxDmaBufFrame, DRM_FORMAT_ABGR8888,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
};
use glyph_media::{
    base64_encode, create_media_encoder, CodecId, MediaFrameInput, PairedControlMsg,
};
use glyph_port::SurfaceInput;
use glyph_wayland::{
    DmabufConfig, ShmFormat, ShmFrame, SurfaceKey, WaylandCommand, WaylandConfig, WaylandEvent,
    WaylandHost,
};
use local_sock::SelfPipe;

use crate::app_ctl::{write_json_line, AppLaunchSpec, AppWorkerInit, AppWorkerReady};
use crate::data_sock::{AcceptError, DataSockListener};
use crate::linux::IsolatedNullSink;
use crate::rt_session::run_rt_audio_worker_for_sink;
use crate::session::{
    run_desk_session_with_identity, DeskSessionConfig, FrameMailbox, InputSink, ResizeCallback,
    SessionIdentity,
};

const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// Maximum time an app worker waits for the launching Stage peer to dial `video_cap` before
/// self-terminating cleanly (`0 MiB` VRAM).
const VIEWER_ATTACH_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum cursor edge dimension forwarded via `PairedControlMsg::CursorShape` (`128*128*4 = 64 KiB`).
const MAX_CURSOR_DIM: u32 = 128;

/// NVIDIA PCI vendor ID string in `/sys/class/drm/renderD*/device/vendor`.
const NVIDIA_VENDOR_HEX: &str = "0x10de";
const NVIDIA_VK_ICD_PATH: &str = "/usr/share/vulkan/icd.d/nvidia_icd.json";

/// Process-wide write FD written by the worker's async-signal-safe `SIGTERM`/`SIGINT` handler.
static APP_SIG_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_app_term_signal(_sig: libc::c_int) {
    // SAFETY: `__errno_location` is async-signal-safe on Linux.
    let err_p = unsafe { libc::__errno_location() };
    // SAFETY: `err_p` points to this thread's valid `errno` storage.
    let saved = unsafe { *err_p };
    let fd = APP_SIG_PIPE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe; pipe stays open for `AppSignalGuard`'s life.
        let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
    // SAFETY: restore `errno`.
    unsafe { *err_p = saved };
}

fn restore_default_app_signals() {
    // SAFETY: restores default disposition for `SIGTERM`/`SIGINT`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut sa.sa_mask);
        let _ = libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
    }
    APP_SIG_PIPE_WRITE_FD.store(-1, Ordering::Release);
}

struct AppSignalGuard {
    _sig_pipe: Arc<SelfPipe>,
    done_pipe: Arc<SelfPipe>,
    join: Option<thread::JoinHandle<()>>,
}

impl AppSignalGuard {
    fn install(
        stop_flag: Arc<AtomicBool>,
        stop_pipe: Arc<SelfPipe>,
        mailbox: Arc<FrameMailbox>,
    ) -> Result<Self, String> {
        let sig_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create app sig pipe: {e}"))?);
        let done_pipe =
            Arc::new(SelfPipe::new().map_err(|e| format!("create app done pipe: {e}"))?);
        APP_SIG_PIPE_WRITE_FD.store(sig_pipe.write_fd(), Ordering::Release);
        // SAFETY: `handle_app_term_signal` is strictly async-signal-safe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_app_term_signal as *const () as usize;
            libc::sigemptyset(&raw mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            let _ = libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        }
        let bg_sig = Arc::clone(&sig_pipe);
        let bg_done = Arc::clone(&done_pipe);
        let join = thread::Builder::new()
            .name("g3d-app-sigwait".to_owned())
            .spawn(move || {
                let mut fds = [
                    libc::pollfd {
                        fd: bg_sig.read_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: bg_done.read_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                loop {
                    // SAFETY: `fds` references two live pipe descriptors.
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if (fds[1].revents & libc::POLLIN) != 0 {
                        bg_done.drain();
                        break;
                    }
                    if (fds[0].revents & libc::POLLIN) != 0 {
                        bg_sig.drain();
                        // Keep the signal handler installed until `AppSignalGuard::drop` runs
                        // (after `ChildGroupGuard` has killed & reaped the app process group),
                        // so a repeated `SIGTERM` never orphans the child group mid-teardown (D3).
                        if !stop_flag.swap(true, Ordering::AcqRel) {
                            log::info!("g3d-desk app: received termination signal; tearing down");
                            stop_pipe.signal();
                            mailbox.close();
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn app sigwait thread: {e}"))?;
        Ok(Self {
            _sig_pipe: sig_pipe,
            done_pipe,
            join: Some(join),
        })
    }
}

impl Drop for AppSignalGuard {
    fn drop(&mut self) {
        restore_default_app_signals();
        self.done_pipe.signal();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Discovered host GPU parameters for `glyph-wayland` DMA-BUF negotiation and child app offload.
#[derive(Clone, Debug)]
struct DiscoveredGpu {
    dmabuf: Option<DmabufConfig>,
    is_nvidia: bool,
    /// `<vendor>:<device>` hex pair for `gamescope --prefer-vk-device` (e.g. `10de:2b85`).
    vk_device_id: Option<String>,
    nvidia_icd: Option<PathBuf>,
}

fn strip_hex_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    (!trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| trimmed.to_ascii_lowercase())
}

/// Discover the preferred DRM render node (NVIDIA first on multi-GPU hosts so apps never fall
/// back to an AMD/Intel iGPU) and query NVIDIA's headless EGL DMA-BUF modifiers (`0 MiB` VRAM).
fn discover_gpu_for_wayland() -> DiscoveredGpu {
    let mut render_nodes: Vec<(PathBuf, bool, Option<String>)> = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("renderD") {
                continue;
            }
            let dev_path = PathBuf::from("/dev/dri").join(name_str);
            if !dev_path.exists() {
                continue;
            }
            let sys_dev = entry.path().join("device");
            let vendor_raw = fs::read_to_string(sys_dev.join("vendor")).unwrap_or_default();
            let is_nv = vendor_raw.trim().eq_ignore_ascii_case(NVIDIA_VENDOR_HEX);
            let vk_id = if let (Some(v), Some(d)) = (
                strip_hex_prefix(&vendor_raw),
                fs::read_to_string(sys_dev.join("device"))
                    .ok()
                    .and_then(|s| strip_hex_prefix(&s)),
            ) {
                Some(format!("{v}:{d}"))
            } else {
                None
            };
            render_nodes.push((dev_path, is_nv, vk_id));
        }
    }
    render_nodes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let Some((render_path, is_nvidia, vk_device_id)) = render_nodes.into_iter().next() else {
        return DiscoveredGpu {
            dmabuf: None,
            is_nvidia: false,
            vk_device_id: None,
            nvidia_icd: None,
        };
    };

    let main_device = fs::metadata(&render_path).map(|m| m.rdev()).unwrap_or(0);
    let mut formats = Vec::new();
    if main_device != 0 {
        for fourcc in [
            DRM_FORMAT_ARGB8888,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_XBGR8888,
        ] {
            for modifier in query_dmabuf_egl_modifiers(fourcc) {
                formats.push((fourcc, modifier));
            }
        }
    }

    let dmabuf = if main_device != 0 && !formats.is_empty() {
        log::info!(
            "g3d-desk app: advertising {} NVIDIA EGL DMA-BUF format/modifier pairs on {}",
            formats.len(),
            render_path.display()
        );
        Some(DmabufConfig {
            main_device,
            formats,
            render_node: Some(render_path),
        })
    } else {
        log::warn!(
            "g3d-desk app: headless EGL DMA-BUF unavailable (main_device={main_device:#x}, pairs={}); using wl_shm",
            formats.len()
        );
        None
    };

    let nvidia_icd = (is_nvidia && Path::new(NVIDIA_VK_ICD_PATH).exists())
        .then(|| PathBuf::from(NVIDIA_VK_ICD_PATH));

    DiscoveredGpu {
        dmabuf,
        is_nvidia,
        vk_device_id,
        nvidia_icd,
    }
}

/// Drops a Wayland DMA-BUF buffer back to the client (`WaylandCommand::BufferDone`) the moment
/// `FrameMailbox` or `session.rs`'s single `last_frame` slot drops or overwrites it.
struct WaylandBufferReleaseGuard {
    host: Arc<Mutex<WaylandHost>>,
    surface: SurfaceKey,
    buffer_id: u32,
    commit_id: u64,
}

impl Drop for WaylandBufferReleaseGuard {
    fn drop(&mut self) {
        if let Ok(host) = self.host.lock() {
            host.send(WaylandCommand::BufferDone {
                surface: self.surface,
                buffer_id: self.buffer_id,
                commit_id: self.commit_id,
            });
        }
    }
}

/// Shared active surface geometry so the input sink, resize callback, and Wayland event bridge
/// always agree on which toplevel receives input and how capture pixels map to logical px.
struct ActiveSurfaceState {
    /// Active toplevel currently receiving frames and input.
    active: Option<SurfaceKey>,
    /// All currently open toplevels (stack order; fallback if a dialog/splash closes).
    toplevels: Vec<SurfaceKey>,
    /// `child -> parent` map populated from `WaylandEvent::SubsurfaceTree` so direct-scanout
    /// subsurfaces owned by the active toplevel can stream when the toplevel commits only a `1x1`
    /// single-pixel backdrop.
    subsurface_parent: HashMap<SurfaceKey, SurfaceKey>,
    /// Whether `active` itself most recently committed a real (`>= 2x2`) buffer rather than a
    /// `1x1` backdrop.
    toplevel_has_content: bool,
    /// Primary content subsurface `(surface, pixel_area)` streamed while `!toplevel_has_content`.
    primary_subsurface: Option<(SurfaceKey, u64)>,
    /// Last configured logical size (`w, h`).
    logical_size: (u32, u32),
    /// Last committed buffer pixel size (`w, h`).
    buffer_size: (u32, u32),
    /// Active output scale factor (`1.0`, `2.0`, ...).
    scale: f64,
}

impl ActiveSurfaceState {
    fn new(w: u16, h: u16) -> Self {
        Self {
            active: None,
            toplevels: Vec::new(),
            subsurface_parent: HashMap::new(),
            toplevel_has_content: false,
            primary_subsurface: None,
            logical_size: (u32::from(w), u32::from(h)),
            buffer_size: (u32::from(w), u32::from(h)),
            scale: 1.0,
        }
    }

    fn set_active(&mut self, next: Option<SurfaceKey>) {
        self.active = next;
        self.toplevel_has_content = false;
        self.primary_subsurface = None;
    }

    fn update_subsurface_tree(
        &mut self,
        parent: SurfaceKey,
        stack: &[Option<(SurfaceKey, (i32, i32))>],
    ) {
        let live: BTreeSet<SurfaceKey> = stack.iter().flatten().map(|(k, _)| *k).collect();
        self.subsurface_parent
            .retain(|child, p| *p != parent || live.contains(child));
        for child in live {
            if child != parent {
                self.subsurface_parent.insert(child, parent);
            }
        }
        if let Some((prim, _)) = self.primary_subsurface {
            if !self.is_descendant_of_active(prim) {
                self.primary_subsurface = None;
            }
        }
    }

    fn drop_subsurfaces_of(&mut self, root: SurfaceKey) {
        let to_remove: Vec<SurfaceKey> = self
            .subsurface_parent
            .keys()
            .copied()
            .filter(|&k| self.is_descendant_of(k, root))
            .collect();
        for k in to_remove {
            self.subsurface_parent.remove(&k);
        }
        if let Some((prim, _)) = self.primary_subsurface {
            if !self.is_descendant_of_active(prim) {
                self.primary_subsurface = None;
            }
        }
    }

    fn is_descendant_of(&self, surf: SurfaceKey, ancestor: SurfaceKey) -> bool {
        let mut cur = surf;
        for _ in 0..32 {
            let Some(&parent) = self.subsurface_parent.get(&cur) else {
                return false;
            };
            if parent == ancestor {
                return true;
            }
            cur = parent;
        }
        false
    }

    fn is_descendant_of_active(&self, surf: SurfaceKey) -> bool {
        self.active
            .is_some_and(|act| surf != act && self.is_descendant_of(surf, act))
    }

    /// Decide whether a committed buffer (`w x h`, already even-aligned) on `surface` should feed
    /// the video encoder:
    /// - The active toplevel always owns the stream when it commits a real (`>= 2x2`) buffer.
    /// - When the active toplevel commits a `1x1` single-pixel backdrop (e.g., direct-scanout /
    ///   letterbox mode), fall back cleanly to its largest child `wl_subsurface` without letting
    ///   smaller cursor/overlay subsurfaces steal the stream.
    fn should_stream_surface(&mut self, surface: SurfaceKey, w: u32, h: u32) -> bool {
        if self.active == Some(surface) {
            if w >= 2 && h >= 2 {
                self.toplevel_has_content = true;
                self.primary_subsurface = None;
                return true;
            }
            self.toplevel_has_content = false;
            return false;
        }
        if self.toplevel_has_content || w < 2 || h < 2 || !self.is_descendant_of_active(surface) {
            return false;
        }
        let area = u64::from(w) * u64::from(h);
        match self.primary_subsurface {
            Some((cur, _)) if cur == surface => {
                self.primary_subsurface = Some((surface, area));
                true
            }
            Some((_, cur_area)) if area >= cur_area => {
                self.primary_subsurface = Some((surface, area));
                true
            }
            None => {
                self.primary_subsurface = Some((surface, area));
                true
            }
            Some(_) => false,
        }
    }
}

struct WaylandInputSink {
    host: Arc<Mutex<WaylandHost>>,
    state: Arc<Mutex<ActiveSurfaceState>>,
    start: Instant,
    remap_super_to_ctrl: bool,
    focused: Option<SurfaceKey>,
    pointer_on: Option<SurfaceKey>,
    held_keys: BTreeSet<u32>,
    relative_mode: bool,
}

struct ActiveSurfaceSnapshot {
    surface: SurfaceKey,
    logical_size: (u32, u32),
    buffer_size: (u32, u32),
}
impl WaylandInputSink {
    fn new(
        host: Arc<Mutex<WaylandHost>>,
        state: Arc<Mutex<ActiveSurfaceState>>,
        start: Instant,
        remap_super_to_ctrl: bool,
    ) -> Self {
        Self {
            host,
            state,
            start,
            remap_super_to_ctrl,
            focused: None,
            pointer_on: None,
            held_keys: BTreeSet::new(),
            relative_mode: false,
        }
    }

    fn time_ms(&self) -> u32 {
        (self.start.elapsed().as_millis() & u128::from(u32::MAX)) as u32
    }

    fn time_us(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn send_cmd(&self, cmd: WaylandCommand) {
        if let Ok(host) = self.host.lock() {
            host.send(cmd);
        }
    }

    fn active_surface(&self) -> Option<ActiveSurfaceSnapshot> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Some(ActiveSurfaceSnapshot {
            surface: st.active?,
            logical_size: st.logical_size,
            buffer_size: st.buffer_size,
        })
    }

    fn ensure_kb_focus(&mut self, surf: SurfaceKey) {
        if self.focused == Some(surf) {
            return;
        }
        if let Some(old) = self.focused.take() {
            self.held_keys.clear();
            self.send_cmd(WaylandCommand::ReleaseAllKeys {
                time_ms: self.time_ms(),
            });
            self.send_cmd(WaylandCommand::KeyboardLeave { surface: old });
        }
        self.focused = Some(surf);
        self.send_cmd(WaylandCommand::KeyboardFocus {
            surface: Some(surf),
        });
    }

    fn map_xy(x: f32, y: f32, logical: (u32, u32), buffer: (u32, u32)) -> (f64, f64) {
        let sx = if buffer.0 > 0 {
            f64::from(logical.0.max(1)) / f64::from(buffer.0)
        } else {
            1.0
        };
        let sy = if buffer.1 > 0 {
            f64::from(logical.1.max(1)) / f64::from(buffer.1)
        } else {
            1.0
        };
        (f64::from(x) * sx, f64::from(y) * sy)
    }

    fn pointer_at(&mut self, surf: SurfaceKey, lx: f64, ly: f64, time_ms: u32) {
        if self.pointer_on == Some(surf) {
            self.send_cmd(WaylandCommand::PointerMotion {
                surface: surf,
                x: lx,
                y: ly,
                time_ms,
            });
        } else {
            if let Some(old) = self.pointer_on.replace(surf) {
                self.send_cmd(WaylandCommand::PointerLeave { surface: old });
            }
            self.send_cmd(WaylandCommand::PointerEnter {
                surface: surf,
                x: lx,
                y: ly,
            });
        }
    }
}

impl InputSink for WaylandInputSink {
    fn set_desktop_size(&mut self, width: u16, height: u16) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.buffer_size = (u32::from(width.max(1)), u32::from(height.max(1)));
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        let Some(ActiveSurfaceSnapshot {
            surface: surf,
            logical_size: logical,
            buffer_size: buffer,
        }) = self.active_surface()
        else {
            return;
        };
        let time_ms = self.time_ms();
        match event {
            SurfaceInput::Key {
                key, code, pressed, ..
            } => {
                let Some(mut evdev_keycode) = w3c_to_evdev(code.as_deref(), &key) else {
                    return;
                };
                if self.remap_super_to_ctrl {
                    evdev_keycode = match evdev_keycode {
                        KEY_LEFTMETA => KEY_LEFTCTRL,
                        KEY_RIGHTMETA => KEY_RIGHTCTRL,
                        k => k,
                    };
                }
                self.ensure_kb_focus(surf);
                let forward = if pressed {
                    self.held_keys.insert(evdev_keycode)
                } else {
                    self.held_keys.remove(&evdev_keycode);
                    true
                };
                if forward {
                    self.send_cmd(WaylandCommand::Key {
                        evdev_keycode,
                        pressed,
                        time_ms,
                    });
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                if !self.relative_mode {
                    let (lx, ly) = Self::map_xy(x, y, logical, buffer);
                    self.pointer_at(surf, lx, ly, time_ms);
                }
            }
            SurfaceInput::PointerLeave => {
                if let Some(old) = self.pointer_on.take() {
                    self.send_cmd(WaylandCommand::PointerLeave { surface: old });
                }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                if !self.relative_mode {
                    let (lx, ly) = Self::map_xy(x, y, logical, buffer);
                    self.pointer_at(surf, lx, ly, time_ms);
                } else if self.pointer_on != Some(surf) {
                    self.pointer_at(
                        surf,
                        f64::from(logical.0) * 0.5,
                        f64::from(logical.1) * 0.5,
                        time_ms,
                    );
                }
                self.ensure_kb_focus(surf);
                let Some(linux_button) = mouse_button_to_evdev(button) else {
                    return;
                };
                self.send_cmd(WaylandCommand::PointerButton {
                    surface: surf,
                    linux_button,
                    pressed,
                    time_ms,
                });
            }
            SurfaceInput::Scroll { dx, dy, x, y, .. } => {
                if !(dx.is_finite() && dy.is_finite()) || (dx == 0.0 && dy == 0.0) {
                    return;
                }
                if !self.relative_mode {
                    let (lx, ly) = Self::map_xy(x, y, logical, buffer);
                    self.pointer_at(surf, lx, ly, time_ms);
                }
                // Stage deltas are positive for wheel-up; Wayland's axis is positive downward.
                self.send_cmd(WaylandCommand::PointerWheel {
                    surface: surf,
                    dx_steps: -f64::from(dx),
                    dy_steps: -f64::from(dy),
                    time_ms,
                });
            }
            SurfaceInput::Paste(text) => {
                self.send_cmd(WaylandCommand::SetSelection { text });
            }
            SurfaceInput::ImePreedit { .. } | SurfaceInput::ImeCommit { .. } => {}
        }
    }

    fn set_pointer_relative(&mut self, relative: bool) {
        self.relative_mode = relative;
    }

    fn move_pointer_by(&mut self, dx: f32, dy: f32) {
        let Some(ActiveSurfaceSnapshot {
            surface: surf,
            logical_size: logical,
            ..
        }) = self.active_surface()
        else {
            return;
        };
        if self.pointer_on != Some(surf) {
            self.pointer_at(
                surf,
                f64::from(logical.0) * 0.5,
                f64::from(logical.1) * 0.5,
                self.time_ms(),
            );
        }
        let dxf = f64::from(dx);
        let dyf = f64::from(dy);
        self.send_cmd(WaylandCommand::PointerRelativeMotion {
            surface: surf,
            dx: dxf,
            dy: dyf,
            dx_unaccel: dxf,
            dy_unaccel: dyf,
            time_us: self.time_us(),
        });
    }

    fn release_all(&mut self) {
        self.held_keys.clear();
        self.send_cmd(WaylandCommand::ReleaseAllKeys {
            time_ms: self.time_ms(),
        });
    }

    fn handle_clipboard(&mut self, text: String) {
        self.send_cmd(WaylandCommand::SetSelection { text });
    }
}

fn fstat_dev_ino(fd: i32) -> (u64, u64) {
    // SAFETY: `libc::stat` is a plain C POD struct valid when zero-initialized.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is an open file descriptor owned by the caller; `st` is valid stack storage.
    let rc = unsafe { libc::fstat(fd, &raw mut st) };
    if rc == 0 {
        (st.st_dev as u64, st.st_ino as u64)
    } else {
        (0, 0)
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Convert a Wayland cursor `ShmFrame` into a bounded `PairedControlMsg::CursorShape` (RGBA).
fn cursor_shm_to_ctrl_msg(hotspot: (i32, i32), frame: &ShmFrame) -> Option<PairedControlMsg> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let w = frame.width.min(MAX_CURSOR_DIM) as usize;
    let h = frame.height.min(MAX_CURSOR_DIM) as usize;
    let stride = frame.stride as usize;
    let opaque = matches!(frame.format, ShmFormat::Xrgb8888);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let row_start = row.checked_mul(stride)?;
        let row_end = row_start.checked_add(w * 4)?;
        if row_end > frame.data.len() {
            return None;
        }
        for px in frame.data[row_start..row_end].as_chunks::<4>().0 {
            // Wayland `ARGB8888` / `XRGB8888` is little-endian `[B, G, R, A/x]`.
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(if opaque { 0xff } else { px[3] });
        }
    }
    let hash = fnv1a64(&rgba).max(1);
    let hx = i16::try_from(hotspot.0).unwrap_or(0);
    let hy = i16::try_from(hotspot.1).unwrap_or(0);
    Some(PairedControlMsg::CursorShape {
        hash,
        width: w as u16,
        height: h as u16,
        hotspot_x: hx,
        hotspot_y: hy,
        rgba_b64: base64_encode(&rgba),
    })
}

fn hidden_cursor_msg() -> PairedControlMsg {
    PairedControlMsg::CursorShape {
        hash: 0,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_b64: String::new(),
    }
}

/// Even-aligned NVENC-safe dimensions for a committed `ShmFrame` (crops at most 1 edge pixel
/// when a Wayland client commits an odd size).
fn shm_to_bgra_frame(frame: ShmFrame, pts_us: u64) -> Option<MediaFrameInput> {
    let w = (frame.width & !1).min(u32::from(u16::MAX - 1));
    let h = (frame.height & !1).min(u32::from(u16::MAX - 1));
    if w < 2 || h < 2 {
        return None;
    }
    let row_bytes = (w as usize) * 4;
    let src_stride = frame.stride as usize;
    if src_stride < row_bytes {
        return None;
    }
    let bgra = if w == frame.width && h == frame.height && src_stride == row_bytes {
        frame.data
    } else {
        let mut packed = Vec::with_capacity(row_bytes * (h as usize));
        for row in 0..(h as usize) {
            let start = row * src_stride;
            let end = start + row_bytes;
            if end > frame.data.len() {
                return None;
            }
            packed.extend_from_slice(&frame.data[start..end]);
        }
        packed
    };
    Some(MediaFrameInput::BgraCpu {
        width: w as u16,
        height: h as u16,
        stride: row_bytes as u32,
        data: bgra,
        pts_us,
    })
}

/// Minimum internal refresh rate (`240 Hz`, `4.17 ms` vblank) given to `gamescope -r`.
///
/// Decoupling gamescope's nested Xwayland/compositor vblank from the NVENC stream rate (`spec.fps`,
/// typically `60 Hz`, enforced downstream by `session::FramePacer`) eliminates 3.5 frames of
/// stacked 60 Hz VSync + composition queuing latency (`60.5 ms -> 22.9 ms` measured click/motion
/// to HEVC on RTX 5090, reducing `--force-composition` overhead from `18.1 ms` to `< 0.1 ms`).
const GAMESCOPE_MIN_INTERNAL_REFRESH_HZ: u16 = 240;

#[must_use]
const fn gamescope_internal_refresh_hz(stream_fps: u16) -> u16 {
    if stream_fps > GAMESCOPE_MIN_INTERNAL_REFRESH_HZ {
        stream_fps
    } else {
        GAMESCOPE_MIN_INTERNAL_REFRESH_HZ
    }
}

/// Whether Stage pane resizes (`Configure`) should resize the private Wayland output dynamically.
///
/// - Native Wayland apps (`!spec.gamescope`) resize dynamically with Retina `scale_pct` so text
///   and UI re-layout crisply to the Stage pane.
/// - `--gamescope` renders a fixed game canvas (`-W spec.width -H spec.height` at `scale = 1.0`)
///   so Retina panes do not force gamescope to upscale/letterbox to e.g. `2560x1600` before NVENC;
///   Stage's Metal compositor fits the native game frame locally with 1:1 pointer mapping.
#[must_use]
const fn app_uses_virtual_output_resize(spec: &AppLaunchSpec) -> bool {
    !spec.gamescope
}

/// Build the `gamescope --backend wayland` argument vector.
///
/// Always passes `--force-composition` (compositing game, overlays, cursor, and scaling onto the
/// main toplevel DMA-BUF instead of splitting into a `1x1` backdrop + `wl_subsurface` planes) and
/// runs internal vblank at `>= 240 Hz` (`GAMESCOPE_MIN_INTERNAL_REFRESH_HZ`) while `FramePacer`
/// paces the outgoing video stream to `spec.fps`.
fn build_gamescope_args(spec: &AppLaunchSpec, gpu: &DiscoveredGpu) -> Vec<String> {
    let mut args = vec![
        "--backend".to_owned(),
        "wayland".to_owned(),
        "--expose-wayland".to_owned(),
        "-W".to_owned(),
        spec.width.to_string(),
        "-H".to_owned(),
        spec.height.to_string(),
        "-r".to_owned(),
        gamescope_internal_refresh_hz(spec.fps).to_string(),
        "--force-windows-fullscreen".to_owned(),
        "--force-composition".to_owned(),
    ];
    if let Some(ref vk_id) = gpu.vk_device_id {
        args.push("--prefer-vk-device".to_owned());
        args.push(vk_id.clone());
    }
    args.push("--".to_owned());
    args.extend(spec.argv.iter().cloned());
    args
}

/// Spawn the user's requested app inside our private Wayland compositor (optionally wrapped in
/// `gamescope --backend wayland`) in its own process group so teardown reaps the whole tree.
fn spawn_child_app(
    spec: &AppLaunchSpec,
    wayland_socket_name: &str,
    runtime_dir: &Path,
    gpu: &DiscoveredGpu,
    isolated_sink: Option<&str>,
) -> Result<Child, String> {
    let mut cmd = if spec.gamescope {
        let mut c = Command::new("gamescope");
        c.args(build_gamescope_args(spec, gpu));
        c
    } else {
        let (prog, args) = spec
            .argv
            .split_first()
            .ok_or_else(|| "empty app argv".to_owned())?;
        let mut c = Command::new(prog);
        c.args(args);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env_remove("DISPLAY")
        .env("WAYLAND_DISPLAY", wayland_socket_name)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1")
        .env("ELECTRON_OZONE_PLATFORM_HINT", "wayland")
        .env("SDL_VIDEODRIVER", "wayland")
        .env("PROTON_ENABLE_WAYLAND", "1");

    if gpu.is_nvidia {
        cmd.env("__NV_PRIME_RENDER_OFFLOAD", "1")
            .env("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
        if let Some(ref icd) = gpu.nvidia_icd {
            cmd.env("VK_ICD_FILENAMES", icd);
        }
    }

    if let Some(sink) = isolated_sink {
        cmd.env("PULSE_SINK", sink);
        cmd.env("PIPEWIRE_NODE", sink);
    }

    if let Some(ref cwd) = spec.cwd {
        if !cwd.is_empty() {
            cmd.current_dir(cwd);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    // Isolate into its own process group AND arm `PR_SET_PDEATHSIG(SIGTERM)` so teardown cleanly
    // stops gamescope + Xwayland + app even if the worker crashes or is SIGKILLed (D3).
    cmd.process_group(0);
    // SAFETY: `getpid(2)` is always safe.
    let parent_pid = unsafe { libc::getpid() };
    // SAFETY: only async-signal-safe syscalls (`prctl`, `getppid`, `kill`) run inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent_pid {
                let _ = libc::kill(libc::getpid(), libc::SIGTERM);
            }
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|e| format!("spawn remote app {:?}: {e}", spec.argv[0]))
}

/// Observe `child_pid` exit WITHOUT reaping (`waitid(P_PID, WEXITED | WNOWAIT)`) so the kernel
/// cannot recycle `child_pid` / its PGID before [`ChildGroupGuard`] signals `-child_pid` (D4).
fn wait_child_exit_nowait(child_pid: u32) -> Result<Option<i32>, String> {
    let raw = libc::id_t::try_from(child_pid).map_err(|_| format!("invalid pid {child_pid}"))?;
    loop {
        // SAFETY: `libc::siginfo_t` is plain C POD valid when zero-initialized.
        let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `child_pid` is our own unreaped child process.
        let rc =
            unsafe { libc::waitid(libc::P_PID, raw, &raw mut si, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            let exit_code = (si.si_code == libc::CLD_EXITED).then(|| {
                // SAFETY: `si_status()` is valid when `si_code == CLD_EXITED`.
                unsafe { si.si_status() }
            });
            return Ok(exit_code);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(format!("waitid({child_pid}): {err}"));
    }
}

/// Terminate an UNREAPED child process group cleanly (`SIGTERM`, single event-driven `pidfd`
/// `poll(2)` up to 1.5 s with zero sleep loop, then `SIGKILL` for any surviving group member).
fn kill_unreaped_process_group(pgid: u32) {
    let Ok(raw) = libc::pid_t::try_from(pgid) else {
        return;
    };
    if raw <= 1 {
        return;
    }
    // Open a `pidfd` on the unreaped leader BEFORE signaling so we can wait event-driven with
    // `poll(2)` instead of a sleep loop (J3).
    // SAFETY: `SYS_pidfd_open` is a standard Linux syscall (>= 5.3); negative result is handled.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0 as libc::c_uint) } as i32;
    // SAFETY: `raw` is our own unreaped child process group leader (`process_group(0)`).
    unsafe {
        let _ = libc::kill(-raw, libc::SIGTERM);
    }
    if pidfd >= 0 {
        let mut pfd = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let ms = rem.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
            // SAFETY: `pfd.fd` is our open pidfd.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, ms.max(1)) };
            if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        // SAFETY: closing our owned `pidfd`.
        unsafe {
            let _ = libc::close(pidfd);
        }
    }
    // Force-kill any remaining sub-processes in the process group (e.g. Xwayland or child helper).
    // SAFETY: leader is still unreaped, so `-raw` cannot belong to another group (D4).
    if unsafe { libc::kill(-raw, 0) } == 0 {
        // SAFETY: force-killing remaining members of our still-owned process group.
        unsafe {
            let _ = libc::kill(-raw, libc::SIGKILL);
        }
    }
}

/// RAII owner of the spawned app `Child` and its `WNOWAIT` exit-watcher thread (D3 + D4).
///
/// Created immediately after `spawn_child_app` so every early `?` return or normal exit kills
/// `-child_pid` BEFORE reaping the leader (zero orphan groups, zero stale-PGID kills, zero zombies).
struct ChildGroupGuard {
    child: Option<Child>,
    pid: u32,
    stop_flag: Arc<AtomicBool>,
    watcher: Option<thread::JoinHandle<()>>,
}

impl ChildGroupGuard {
    fn new(
        child: Child,
        mailbox: Arc<FrameMailbox>,
        stop_flag: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let pid = child.id();
        let w_stop = Arc::clone(&stop_flag);
        let watcher = thread::Builder::new()
            .name("g3d-app-child-wait".to_owned())
            .spawn(move || match wait_child_exit_nowait(pid) {
                Ok(code) => {
                    if !w_stop.load(Ordering::Acquire) {
                        match code {
                            Some(0) => {
                                log::info!("g3d-desk app: child pid={pid} exited cleanly");
                                mailbox.close();
                            }
                            Some(c) => {
                                log::info!("g3d-desk app: child pid={pid} exited with code {c}");
                                mailbox.close_with_error(format!("app exited (code {c})"));
                            }
                            None => {
                                log::info!("g3d-desk app: child pid={pid} terminated by signal");
                                mailbox.close_with_error("app terminated by signal".to_owned());
                            }
                        }
                    }
                }
                Err(err) => {
                    if !w_stop.load(Ordering::Acquire) {
                        mailbox.close_with_error(err);
                    }
                }
            })
            .map_err(|e| format!("spawn child wait thread: {e}"));

        match watcher {
            Ok(watcher) => Ok(Self {
                child: Some(child),
                pid,
                stop_flag,
                watcher: Some(watcher),
            }),
            Err(err) => {
                let mut c = child;
                kill_unreaped_process_group(pid);
                let _ = c.wait();
                Err(err)
            }
        }
    }
}

impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        kill_unreaped_process_group(self.pid);
        if let Some(w) = self.watcher.take() {
            let _ = w.join();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

/// Wait for one peer channel on `listener`, enforcing `notice.caller == expected_caller` and a
/// bounded attach deadline using event-driven `accept_or_stop` (zero polling, J3), resilient to
/// malformed deliveries.
fn wait_for_viewer_channel(
    listener: &mut DataSockListener,
    expected_caller: &str,
    stop_pipe: &Arc<SelfPipe>,
    timeout: Duration,
) -> Result<(UnixStream, UnixStream), String> {
    let timed_out = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let wd_timed_out = Arc::clone(&timed_out);
    let wd_pipe = Arc::clone(stop_pipe);
    let watchdog = thread::Builder::new()
        .name("g3d-app-attach-deadline".to_owned())
        .spawn(move || {
            if matches!(
                done_rx.recv_timeout(timeout),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                wd_timed_out.store(true, Ordering::Release);
                wd_pipe.signal();
            }
        })
        .map_err(|e| format!("spawn attach deadline thread: {e}"))?;

    let result = loop {
        match listener.accept_or_stop(stop_pipe.read_fd()) {
            Ok(Some((notice, mut fds))) => {
                if notice.caller != expected_caller {
                    log::warn!(
                        "g3d-desk app: rejecting unexpected caller={} (expected={expected_caller})",
                        notice.caller
                    );
                    continue;
                }
                if fds.len() != 2 {
                    log::warn!(
                        "g3d-desk app: expected 2 split FDs, got {}; ignoring",
                        fds.len()
                    );
                    continue;
                }
                let data_fd = fds.pop().expect("data fd");
                let ctrl_fd = fds.pop().expect("ctrl fd");
                break Ok((UnixStream::from(ctrl_fd), UnixStream::from(data_fd)));
            }
            Ok(None) => {
                if timed_out.load(Ordering::Acquire) {
                    break Err(format!(
                        "timed out waiting {}s for {expected_caller} to attach",
                        timeout.as_secs()
                    ));
                }
                break Err("stopped before viewer attached".to_owned());
            }
            Err(AcceptError::BadDelivery(err)) => {
                log::warn!("g3d-desk app: ignoring malformed viewer delivery: {err}");
            }
            Err(AcceptError::BusClosed(err)) => {
                break Err(format!("bus closed while waiting for viewer: {err}"));
            }
        }
    };
    drop(done_tx);
    let _ = watchdog.join();
    result
}

/// Run one ephemeral Linux single-app GPU worker (`g3d-desk worker --mode app`).
///
/// Protocol on `ipc_stream`:
/// 1. Reads one JSON [`AppWorkerInit`] line from `g3d-desk serve`.
/// 2. Binds `video_cap` (and optional isolated PipeWire null sink + `audio_cap`) on `data.sock`.
/// 3. Replies [`AppWorkerReady::Ready`] (or `Error`) on `ipc_stream` and closes it.
/// 4. Accepts the viewer's split `(ctrl_fd, data_fd)`, spawns the private Wayland compositor +
///    app, and streams zero-copy RTX DMA-BUF frames through NVENC until the app or viewer exits.
///
/// # Errors
/// Returns an error if initialization, listener registration, compositor startup, or encoding fails.
pub fn run_linux_app_worker(
    mut ipc_stream: UnixStream,
    data_sock: &Path,
    expected_caller: &str,
    codec_id: CodecId,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
) -> Result<(), String> {
    let init: AppWorkerInit = crate::app_ctl::read_json_line(&mut ipc_stream)?;
    let mut spec = init.spec;
    spec.validate_and_normalize()?;
    let title = spec.display_title();

    // 1. Register `video_cap` FIRST (0 MiB VRAM until viewer attaches).
    let mut video_listener =
        match DataSockListener::register(data_sock, &init.video_cap, &["latest_wins"], true, 1) {
            Ok(l) => l,
            Err(e) => {
                let _ = write_json_line(
                    &mut ipc_stream,
                    &AppWorkerReady::Error { message: e.clone() },
                );
                return Err(e);
            }
        };

    // 2. If isolated audio is enabled, create the client-scoped PipeWire null sink BEFORE acking
    //    `serve` or spawning the app, and register `audio_cap` on `data.sock`.
    let (null_sink, audio_listener) = if let Some(ref audio_cap) = init.audio_cap {
        let sink_name = format!("g3d-app-{}", init.id);
        let sink_desc = format!("Stage App: {title}");
        match IsolatedNullSink::create(sink_name, sink_desc) {
            Ok(sink) => {
                match DataSockListener::register(data_sock, audio_cap, &["datagram"], true, 2) {
                    Ok(al) => (Some(sink), Some(al)),
                    Err(e) => {
                        sink.stop();
                        let _ = write_json_line(
                            &mut ipc_stream,
                            &AppWorkerReady::Error { message: e.clone() },
                        );
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                log::warn!("g3d-desk app: isolated PipeWire null sink failed ({e}); continuing without audio");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    let active_audio_cap = if audio_listener.is_some() {
        init.audio_cap.clone()
    } else {
        None
    };

    // 3. Notify `g3d-desk serve` that capabilities are bound and ready for Stage to dial.
    write_json_line(&mut ipc_stream, &AppWorkerReady::Ready)?;
    drop(ipc_stream);

    let stop_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create app stop pipe: {e}"))?);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mailbox = Arc::new(FrameMailbox::new());
    let _sig_guard = AppSignalGuard::install(
        Arc::clone(&stop_flag),
        Arc::clone(&stop_pipe),
        Arc::clone(&mailbox),
    )?;

    let (ctrl_stream, data_stream) = wait_for_viewer_channel(
        &mut video_listener,
        expected_caller,
        &stop_pipe,
        VIEWER_ATTACH_TIMEOUT,
    )?;
    // Viewer attached: drop the video listener so no second viewer can hijack the session.
    drop(video_listener);

    // Create the hardware video encoder BEFORE spawning the app so an unsupported codec fails
    // fast without launching or orphaning any child process (D3).
    let encoder = create_media_encoder(codec_id)?;

    // 4. Discover NVIDIA render node + headless EGL DMA-BUF modifiers and start private WaylandHost.
    let gpu = discover_gpu_for_wayland();
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let wl_socket_name = format!("g3d-app-{}", init.id);
    let (wl_wake_tx, wl_wake_rx) = mpsc::channel::<()>();
    let wl_wake_cb = wl_wake_tx.clone();
    let wl_config = WaylandConfig {
        socket_name: Some(wl_socket_name.clone()),
        output_size: (u32::from(spec.width), u32::from(spec.height)),
        output_scale: 1,
        advertise_dmabuf: gpu.dmabuf.is_some(),
        dmabuf: gpu.dmabuf.clone(),
    };
    let wayland_host = WaylandHost::start_in(
        &runtime_dir,
        wl_config,
        Arc::new(move || {
            let _ = wl_wake_cb.send(());
        }),
    )?;
    // Advertise the high-refresh internal cadence on `wl_output.mode` and
    // `wp_presentation_feedback.presented` BEFORE launching the app so `gamescope`'s Wayland
    // `xdg_backend` does not clamp its output refresh back down to 60.000 Hz.
    wayland_host.send(WaylandCommand::SetOutputRefresh {
        refresh_mhz: i32::from(gamescope_internal_refresh_hz(spec.fps)) * 1000,
    });
    log::info!(
        "g3d-desk app: private Wayland compositor {} (dmabuf={}, syncobj={})",
        wayland_host.socket_path().display(),
        wayland_host.dmabuf_enabled(),
        wayland_host.syncobj_enabled(),
    );

    let host_shared = Arc::new(Mutex::new(wayland_host));
    let surface_state = Arc::new(Mutex::new(ActiveSurfaceState::new(spec.width, spec.height)));
    let start = Instant::now();

    // 6. Spawn the child app inside the private Wayland compositor + isolated PipeWire sink,
    //    immediately protected by `ChildGroupGuard` (zero orphans on any `?` error path, D3/D4).
    let child = spawn_child_app(
        &spec,
        &wl_socket_name,
        &runtime_dir,
        &gpu,
        null_sink.as_ref().map(IsolatedNullSink::sink_name),
    )?;
    let child_pid = child.id();
    let child_guard = ChildGroupGuard::new(child, Arc::clone(&mailbox), Arc::clone(&stop_flag))?;
    log::info!(
        "g3d-desk app: launched {:?} (pid={child_pid}, gamescope={}, audio={})",
        spec.argv,
        spec.gamescope,
        active_audio_cap.is_some()
    );

    // 7. Wayland event -> FrameMailbox + CursorShape + Clipboard bridge thread.
    let br_host = Arc::clone(&host_shared);
    let br_state = Arc::clone(&surface_state);
    let br_mailbox = Arc::clone(&mailbox);
    let br_stop = Arc::clone(&stop_flag);
    let bridge_join = thread::Builder::new()
        .name("g3d-app-wl-bridge".to_owned())
        .spawn(move || {
            run_wayland_event_bridge(br_host, br_state, br_mailbox, br_stop, wl_wake_rx, start);
        })
        .map_err(|e| format!("spawn wayland bridge thread: {e}"))?;

    // 8. Resize callback: Stage pane resize -> Wayland output + toplevel configure.
    let r_host = Arc::clone(&host_shared);
    let r_state = Arc::clone(&surface_state);
    let on_resize: ResizeCallback = Box::new(move |w: u16, h: u16, scale_pct: u16| {
        let scale = if scale_pct >= 100 {
            f64::from(scale_pct) / 100.0
        } else {
            1.0
        };
        let logical_w = ((f64::from(w) / scale).round() as u32).max(1);
        let logical_h = ((f64::from(h) / scale).round() as u32).max(1);
        let active = {
            let mut st = r_state.lock().unwrap_or_else(|e| e.into_inner());
            st.scale = scale;
            st.logical_size = (logical_w, logical_h);
            st.active
        };
        if let Ok(host) = r_host.lock() {
            host.send(WaylandCommand::SetOutputScale { scale });
            host.send(WaylandCommand::SetOutputSize {
                width: logical_w,
                height: logical_h,
                scale: scale.ceil() as i32,
            });
            if let Some(surface) = active {
                host.send(WaylandCommand::ConfigureToplevel {
                    surface,
                    width: logical_w,
                    height: logical_h,
                    activated: true,
                    maximized: false,
                    fullscreen: false,
                    resizing: false,
                });
            }
        }
    });

    // 8. Spawn per-app RT audio accept loop (after WaylandHost + child + bridge are up so no
    //    earlier `?` return can leave it running), sharing `stop_flag` + live stream shutdown
    //    handles so teardown never blocks on a silent/partitioned viewer (D2).
    let active_audio_streams: Arc<Mutex<Option<(UnixStream, UnixStream)>>> =
        Arc::new(Mutex::new(None));
    let audio_join = if let (Some(mut al), Some(ref sink)) = (audio_listener, &null_sink) {
        let sink_name = sink.sink_name().to_owned();
        let caller_owned = expected_caller.to_owned();
        let audio_stop_pipe = Arc::clone(&stop_pipe);
        let audio_stop_flag = Arc::clone(&stop_flag);
        let audio_streams_ref = Arc::clone(&active_audio_streams);
        match thread::Builder::new()
            .name("g3d-app-audio-accept".to_owned())
            .spawn(move || {
                while !audio_stop_flag.load(Ordering::Acquire) {
                    match al.accept_or_stop(audio_stop_pipe.read_fd()) {
                        Ok(Some((notice, mut fds))) => {
                            if notice.caller != caller_owned || fds.len() != 2 {
                                continue;
                            }
                            let d = UnixStream::from(fds.pop().expect("data"));
                            let c = UnixStream::from(fds.pop().expect("ctrl"));
                            if let (Ok(cc), Ok(dc)) = (c.try_clone(), d.try_clone()) {
                                *audio_streams_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((cc, dc));
                            }
                            let res = run_rt_audio_worker_for_sink(
                                c,
                                d,
                                &notice.caller,
                                Some(&sink_name),
                                false,
                                Some(Arc::clone(&audio_stop_flag)),
                            );
                            *audio_streams_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if let Err(err) = res {
                                log::warn!("g3d-desk app audio session ended: {err}");
                            }
                        }
                        Ok(None) => break,
                        Err(AcceptError::BadDelivery(err)) => {
                            log::warn!("g3d-desk app audio bad delivery: {err}");
                        }
                        Err(AcceptError::BusClosed(_)) => break,
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                stop_flag.store(true, Ordering::Release);
                let _ = wl_wake_tx.send(());
                drop(child_guard);
                let _ = bridge_join.join();
                return Err(format!("spawn app audio accept thread: {e}"));
            }
        }
    } else {
        None
    };

    // 9. Run the canonical `g3d-desk` NVENC + MediaGopSender + ABR session.
    let input_sink = Box::new(WaylandInputSink::new(
        Arc::clone(&host_shared),
        Arc::clone(&surface_state),
        start,
        spec.remap_super_to_ctrl,
    ));
    let max_virtual_dim = if matches!(codec_id, CodecId::HevcAnnexB) {
        7680
    } else {
        4096
    };
    let virtual_output = app_uses_virtual_output_resize(&spec);
    let effective_max_kbps = max_bitrate_kbps.max(spec.bitrate_kbps);
    let session_cfg = DeskSessionConfig {
        title: title.clone(),
        codec_id,
        initial_width: spec.width,
        initial_height: spec.height,
        target_fps: spec.fps,
        initial_bitrate_kbps: spec
            .bitrate_kbps
            .clamp(min_bitrate_kbps, effective_max_kbps),
        max_bitrate_kbps: effective_max_kbps,
        min_bitrate_kbps,
        virtual_output,
        max_virtual_dim,
        sibling_monitors: Vec::new(),
    };
    let identity = SessionIdentity {
        app_id: "glyph.app".to_owned(),
        audio_capability: active_audio_cap,
    };

    let session_res = run_desk_session_with_identity(
        ctrl_stream,
        data_stream,
        session_cfg,
        identity,
        encoder,
        Arc::clone(&mailbox),
        input_sink,
        virtual_output.then_some(on_resize),
        None,
    );

    // 10. Clean teardown: stop child process group (while AppSignalGuard still masks repeated
    //     SIGTERM), wake bridge & audio threads (including shutting down live audio sockets, D2),
    //     drop WaylandHost, and destroy the isolated PipeWire null sink.
    stop_flag.store(true, Ordering::Release);
    stop_pipe.signal();
    mailbox.close();
    if let Some((c, d)) = active_audio_streams
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = c.shutdown(std::net::Shutdown::Both);
        let _ = d.shutdown(std::net::Shutdown::Both);
    }
    let _ = wl_wake_tx.send(());
    drop(child_guard);
    let _ = bridge_join.join();
    drop(host_shared);
    if let Some(aj) = audio_join {
        let _ = aj.join();
    }
    if let Some(sink) = null_sink {
        sink.stop();
    }
    session_res
}

/// Pure, unit-testable state machine handling Wayland bridge events -> commands / frames / ctrl.
struct BridgeProcessor {
    last_cursor_hash: Option<u64>,
    clipboard_seq: u64,
}

#[derive(Default)]
struct BridgeStep {
    cmds: Vec<WaylandCommand>,
    frame: Option<MediaFrameInput>,
    ctrl: Option<PairedControlMsg>,
}

impl BridgeProcessor {
    fn new() -> Self {
        Self {
            last_cursor_hash: None,
            clipboard_seq: 1,
        }
    }

    fn handle_event(
        &mut self,
        ev: WaylandEvent,
        state: &mut ActiveSurfaceState,
        host_for_release: Option<&Arc<Mutex<WaylandHost>>>,
        now_ms: u32,
        now_us: u64,
    ) -> BridgeStep {
        let mut step = BridgeStep::default();
        match ev {
            WaylandEvent::ToplevelNew {
                surface,
                title,
                app_id,
            } => {
                log::info!(
                    "g3d-desk app: toplevel mapped {:?} title={title:?} app_id={app_id:?}",
                    surface
                );
                if !state.toplevels.contains(&surface) {
                    state.toplevels.push(surface);
                }
                state.set_active(Some(surface));
                let (lw, lh) = state.logical_size;
                step.cmds.push(WaylandCommand::ConfigureToplevel {
                    surface,
                    width: lw,
                    height: lh,
                    activated: true,
                    maximized: false,
                    fullscreen: false,
                    resizing: false,
                });
                step.cmds.push(WaylandCommand::KeyboardFocus {
                    surface: Some(surface),
                });
            }
            WaylandEvent::SubsurfaceTree { parent, stack } => {
                state.update_subsurface_tree(parent, &stack);
            }
            WaylandEvent::ToplevelClosed { surface } => {
                state.toplevels.retain(|&s| s != surface);
                state.drop_subsurfaces_of(surface);
                if state.active == Some(surface) {
                    let next = state.toplevels.last().copied();
                    state.set_active(next);
                }
                if let Some(next) = state.active {
                    let (lw, lh) = state.logical_size;
                    // Re-configure, re-focus, and wake frame callbacks on the restored toplevel so
                    // it redraws immediately after a dialog/splash closes (D1).
                    step.cmds.push(WaylandCommand::ConfigureToplevel {
                        surface: next,
                        width: lw,
                        height: lh,
                        activated: true,
                        maximized: false,
                        fullscreen: false,
                        resizing: false,
                    });
                    step.cmds.push(WaylandCommand::KeyboardFocus {
                        surface: Some(next),
                    });
                    step.cmds.push(WaylandCommand::FrameDone {
                        surface: next,
                        time_ms: now_ms,
                    });
                }
            }
            WaylandEvent::CommitDmabuf { surface, frame } => {
                // Always answer frame callbacks on every committed surface (even inactive ones) so
                // background windows / dialogs / presentation feedbacks never starve (D1).
                step.cmds.push(WaylandCommand::FrameDone {
                    surface,
                    time_ms: now_ms,
                });
                let w = (frame.width & !1).min(u32::from(u16::MAX - 1));
                let h = (frame.height & !1).min(u32::from(u16::MAX - 1));
                if !state.should_stream_surface(surface, w, h) {
                    step.cmds.push(WaylandCommand::BufferDone {
                        surface,
                        buffer_id: frame.buffer_id,
                        commit_id: frame.commit_id,
                    });
                    return step;
                }
                if state.active == Some(surface) {
                    if let Some(logical) = frame.logical_size {
                        state.logical_size = logical;
                    }
                }
                state.buffer_size = (w, h);
                let (dev_id, inode) = fstat_dev_ino(frame.fd.as_raw_fd());
                let damage_rects: Vec<DamageRect> = frame
                    .damage
                    .into_iter()
                    .filter_map(|r| {
                        let x = u16::try_from(r.x).ok()?;
                        let y = u16::try_from(r.y).ok()?;
                        let rw = u16::try_from(r.width.min(w.saturating_sub(r.x))).ok()?;
                        let rh = u16::try_from(r.height.min(h.saturating_sub(r.y))).ok()?;
                        (rw > 0 && rh > 0).then_some(DamageRect {
                            x,
                            y,
                            width: rw,
                            height: rh,
                        })
                    })
                    .collect();
                let on_release = host_for_release.map(|h| {
                    Arc::new(WaylandBufferReleaseGuard {
                        host: Arc::clone(h),
                        surface,
                        buffer_id: frame.buffer_id,
                        commit_id: frame.commit_id,
                    }) as Arc<dyn std::any::Any + Send + Sync>
                });
                step.frame = Some(MediaFrameInput::DmaBuf(LinuxDmaBufFrame {
                    width: w as u16,
                    height: h as u16,
                    drm_fourcc: frame.drm_format,
                    drm_modifier: frame.modifier,
                    offset: frame.offset,
                    stride: frame.stride,
                    pts_us: now_us,
                    dev_id,
                    inode,
                    fd: Arc::new(frame.fd),
                    damage_rects,
                    on_release,
                }));
            }
            WaylandEvent::CommitShm { surface, frame } => {
                // Always answer frame callbacks even for inactive surfaces (D1).
                step.cmds.push(WaylandCommand::FrameDone {
                    surface,
                    time_ms: now_ms,
                });
                let w = (frame.width & !1).min(u32::from(u16::MAX - 1));
                let h = (frame.height & !1).min(u32::from(u16::MAX - 1));
                if !state.should_stream_surface(surface, w, h) {
                    return step;
                }
                if state.active == Some(surface) {
                    if let Some(logical) = frame.logical_size {
                        state.logical_size = logical;
                    }
                }
                state.buffer_size = (w, h);
                step.frame = shm_to_bgra_frame(frame, now_us);
            }
            WaylandEvent::FrameRequested { surface } => {
                step.cmds.push(WaylandCommand::FrameDone {
                    surface,
                    time_ms: now_ms,
                });
            }
            WaylandEvent::CursorSurface { hotspot, frame, .. } => {
                let msg = match frame {
                    Some(ref shm) => cursor_shm_to_ctrl_msg(hotspot, shm),
                    None => Some(hidden_cursor_msg()),
                };
                if let Some(msg) = msg {
                    let h = match &msg {
                        PairedControlMsg::CursorShape { hash, .. } => *hash,
                        _ => 0,
                    };
                    if self.last_cursor_hash != Some(h) {
                        self.last_cursor_hash = Some(h);
                        step.ctrl = Some(msg);
                    }
                }
            }
            WaylandEvent::PointerConstraint { locked, .. } => {
                if locked && self.last_cursor_hash != Some(0) {
                    self.last_cursor_hash = Some(0);
                    step.ctrl = Some(hidden_cursor_msg());
                }
            }
            WaylandEvent::SelectionChanged { text } => {
                if text.len() <= glyph_media::MAX_CLIPBOARD_CTRL_BYTES {
                    let seq = self.clipboard_seq;
                    self.clipboard_seq = self.clipboard_seq.wrapping_add(1);
                    step.ctrl = Some(PairedControlMsg::Clipboard {
                        seq,
                        mime: "text/plain;charset=utf-8".to_owned(),
                        text,
                    });
                }
            }
            WaylandEvent::ClientError {
                client,
                pid,
                reason,
            } => {
                log::warn!(
                    "g3d-desk app: wayland client {client:?} (pid={pid:?}) protocol error: {reason}"
                );
            }
            _ => {}
        }
        step
    }
}

fn run_wayland_event_bridge(
    host: Arc<Mutex<WaylandHost>>,
    state: Arc<Mutex<ActiveSurfaceState>>,
    mailbox: Arc<FrameMailbox>,
    stop: Arc<AtomicBool>,
    wake_rx: mpsc::Receiver<()>,
    start: Instant,
) {
    let mut proc = BridgeProcessor::new();

    while !stop.load(Ordering::Acquire) {
        if wake_rx.recv().is_err() {
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        while wake_rx.try_recv().is_ok() {}
        let events = match host.lock() {
            Ok(h) => h.drain_events(),
            Err(_) => break,
        };
        let now_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let now_ms = (start.elapsed().as_millis() & u128::from(u32::MAX)) as u32;

        for ev in events {
            let step = {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                proc.handle_event(ev, &mut st, Some(&host), now_ms, now_us)
            };
            if let Some(frame) = step.frame {
                mailbox.push_frame(frame);
            }
            if let Some(ctrl) = step.ctrl {
                mailbox.push_outbound_ctrl(ctrl);
            }
            if !step.cmds.is_empty() {
                if let Ok(h) = host.lock() {
                    for cmd in step.cmds {
                        h.send(cmd);
                    }
                }
            }
        }
    }
}

/// Helper to construct a `UnixStream` from an inherited worker IPC fd.
///
/// # Safety
/// Caller guarantees `ipc_fd` is a valid, uniquely owned Unix socket descriptor inherited across `exec`.
pub unsafe fn unix_stream_from_raw_fd(ipc_fd: i32) -> UnixStream {
    // SAFETY: caller upholds ownership of `ipc_fd`.
    let owned = unsafe { OwnedFd::from_raw_fd(ipc_fd) };
    UnixStream::from(owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_hex_prefix_normalizes_sysfs_pci_ids() {
        assert_eq!(strip_hex_prefix("0x10de\n").as_deref(), Some("10de"));
        assert_eq!(strip_hex_prefix("0X2B85").as_deref(), Some("2b85"));
        assert_eq!(strip_hex_prefix("not-hex"), None);
        assert_eq!(strip_hex_prefix(""), None);
    }

    #[test]
    fn shm_to_bgra_frame_even_aligns_odd_surfaces() {
        let shm = ShmFrame {
            width: 5,
            height: 3,
            stride: 5 * 4,
            format: ShmFormat::Argb8888,
            data: vec![0x42; 5 * 3 * 4],
            logical_size: None,
            src_crop: None,
            input_region: None,
            damage: vec![],
        };
        let frame = shm_to_bgra_frame(shm, 99).expect("even aligned frame");
        match frame {
            MediaFrameInput::BgraCpu {
                width,
                height,
                stride,
                data,
                pts_us,
            } => {
                assert_eq!((width, height, stride, pts_us), (4, 2, 16, 99));
                assert_eq!(data.len(), 32);
            }
            other => panic!("expected BgraCpu, got {other:?}"),
        }
    }

    #[test]
    fn cursor_shm_converts_bgra_to_rgba_and_sets_opaque_alpha_for_xrgb() {
        let shm = ShmFrame {
            width: 2,
            height: 1,
            stride: 8,
            format: ShmFormat::Xrgb8888,
            // Two little-endian BGRX pixels: (B=1,G=2,R=3,x=0), (B=4,G=5,R=6,x=0).
            data: vec![1, 2, 3, 0, 4, 5, 6, 0],
            logical_size: None,
            src_crop: None,
            input_region: None,
            damage: vec![],
        };
        let msg = cursor_shm_to_ctrl_msg((1, 0), &shm).expect("cursor msg");
        match msg {
            PairedControlMsg::CursorShape {
                hash,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_b64,
            } => {
                assert_ne!(hash, 0);
                assert_eq!((width, height, hotspot_x, hotspot_y), (2, 1, 1, 0));
                let decoded = glyph_media::base64_decode_bounded(&rgba_b64, 64).expect("decode");
                assert_eq!(decoded, vec![3, 2, 1, 255, 6, 5, 4, 255]);
            }
            other => panic!("expected CursorShape, got {other:?}"),
        }
    }

    #[test]
    fn map_xy_scales_buffer_pixels_to_logical_surface_coords() {
        assert_eq!(
            WaylandInputSink::map_xy(400.0, 200.0, (1000, 500), (2000, 1000)),
            (200.0, 100.0)
        );
    }

    #[test]
    fn bridge_processor_paces_inactive_surfaces_and_wakes_main_window_after_dialog_close() {
        use glyph_wayland::ClientId;

        let main_surf = SurfaceKey {
            client: ClientId(1),
            object_id: 10,
        };
        let dialog_surf = SurfaceKey {
            client: ClientId(1),
            object_id: 20,
        };
        let mut proc = BridgeProcessor::new();
        let mut st = ActiveSurfaceState::new(1280, 720);

        // Map main window, then a modal dialog on top (dialog becomes active).
        let _ = proc.handle_event(
            WaylandEvent::ToplevelNew {
                surface: main_surf,
                title: "Main".to_owned(),
                app_id: "test".to_owned(),
            },
            &mut st,
            None,
            10,
            10_000,
        );
        let _ = proc.handle_event(
            WaylandEvent::ToplevelNew {
                surface: dialog_surf,
                title: "Dialog".to_owned(),
                app_id: "test".to_owned(),
            },
            &mut st,
            None,
            20,
            20_000,
        );
        assert_eq!(st.active, Some(dialog_surf));

        // Background commit on the INACTIVE main window must still receive FrameDone so its
        // frame-callback queue never stalls, while not overwriting the active video stream (D1).
        let inactive_commit = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: main_surf,
                frame: ShmFrame {
                    width: 4,
                    height: 4,
                    stride: 16,
                    format: ShmFormat::Argb8888,
                    data: vec![0; 64],
                    logical_size: None,
                    src_crop: None,
                    input_region: None,
                    damage: vec![],
                },
            },
            &mut st,
            None,
            30,
            30_000,
        );
        assert!(inactive_commit.frame.is_none());
        assert!(
            inactive_commit.cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::FrameDone { surface, time_ms: 30 } if *surface == main_surf
            )),
            "inactive surface commit must still receive FrameDone (D1)"
        );

        // Closing the dialog must restore `main_surf` as active AND emit ConfigureToplevel +
        // KeyboardFocus + FrameDone so the main window immediately redraws (D1).
        let close_step = proc.handle_event(
            WaylandEvent::ToplevelClosed {
                surface: dialog_surf,
            },
            &mut st,
            None,
            40,
            40_000,
        );
        assert_eq!(st.active, Some(main_surf));
        assert!(close_step.cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::ConfigureToplevel { surface, activated: true, .. } if *surface == main_surf
        )));
        assert!(close_step.cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::KeyboardFocus { surface: Some(s) } if *s == main_surf
        )));
        assert!(close_step.cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::FrameDone { surface, time_ms: 40 } if *surface == main_surf
        )));
    }

    #[test]
    fn gamescope_launch_args_decouple_internal_refresh_and_enable_force_composition() {
        let mut spec = AppLaunchSpec {
            argv: vec!["./SlayTheSpire".to_owned()],
            gamescope: true,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            audio: true,
            title: None,
            cwd: None,
            env: vec![],
            remap_super_to_ctrl: false,
        };
        let gpu = DiscoveredGpu {
            dmabuf: None,
            is_nvidia: true,
            vk_device_id: Some("10de:2b85".to_owned()),
            nvidia_icd: None,
        };
        let args = build_gamescope_args(&spec, &gpu);
        assert!(args.iter().any(|a| a == "--force-composition"));
        assert!(args.iter().any(|a| a == "--force-windows-fullscreen"));
        assert!(args.windows(2).any(|w| w == ["--backend", "wayland"]));
        assert!(args.windows(2).any(|w| w == ["-r", "240"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--prefer-vk-device", "10de:2b85"]));
        assert_eq!(args.last().map(String::as_str), Some("./SlayTheSpire"));

        spec.fps = 360;
        let hi_args = build_gamescope_args(&spec, &gpu);
        assert!(hi_args.windows(2).any(|w| w == ["-r", "360"]));
    }

    #[test]
    fn gamescope_uses_fixed_canvas_while_native_wayland_resizes_dynamically() {
        let mut spec = AppLaunchSpec {
            argv: vec!["./SlayTheSpire".to_owned()],
            gamescope: true,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            audio: true,
            title: None,
            cwd: None,
            env: vec![],
            remap_super_to_ctrl: false,
        };
        assert!(!app_uses_virtual_output_resize(&spec));
        spec.gamescope = false;
        assert!(app_uses_virtual_output_resize(&spec));
    }

    #[test]
    fn bridge_processor_streams_primary_subsurface_when_toplevel_commits_single_pixel_backdrop() {
        use glyph_wayland::ClientId;

        let toplevel = SurfaceKey {
            client: ClientId(2),
            object_id: 41,
        };
        let game_sub = SurfaceKey {
            client: ClientId(2),
            object_id: 47,
        };
        let cursor_sub = SurfaceKey {
            client: ClientId(2),
            object_id: 49,
        };
        let mut proc = BridgeProcessor::new();
        let mut st = ActiveSurfaceState::new(1920, 1080);

        let _ = proc.handle_event(
            WaylandEvent::ToplevelNew {
                surface: toplevel,
                title: "Gamescope".to_owned(),
                app_id: "gamescope".to_owned(),
            },
            &mut st,
            None,
            10,
            10_000,
        );
        let _ = proc.handle_event(
            WaylandEvent::SubsurfaceTree {
                parent: toplevel,
                stack: vec![None, Some((game_sub, (0, 0))), Some((cursor_sub, (0, 0)))],
            },
            &mut st,
            None,
            11,
            11_000,
        );

        let make_shm = |w: u32, h: u32| ShmFrame {
            width: w,
            height: h,
            stride: w * 4,
            format: ShmFormat::Xrgb8888,
            data: vec![0xaa; (w * h * 4) as usize],
            logical_size: None,
            src_crop: None,
            input_region: None,
            damage: vec![],
        };

        // 1x1 black single-pixel backdrop on the toplevel is skipped and unlocks primary child.
        let backdrop = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: toplevel,
                frame: make_shm(1, 1),
            },
            &mut st,
            None,
            20,
            20_000,
        );
        assert!(backdrop.frame.is_none());

        // Primary child subsurface streams cleanly!
        let primary = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: game_sub,
                frame: make_shm(128, 72),
            },
            &mut st,
            None,
            30,
            30_000,
        );
        assert_eq!(
            primary.frame.as_ref().map(MediaFrameInput::size),
            Some((128, 72))
        );

        // Smaller cursor/overlay subsurface must NOT steal the stream from the primary child.
        let overlay = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: cursor_sub,
                frame: make_shm(24, 24),
            },
            &mut st,
            None,
            35,
            35_000,
        );
        assert!(overlay.frame.is_none());

        // Once the toplevel commits real content directly, it reclaims the stream and ignores
        // subsequent child subsurface commits.
        let direct = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: toplevel,
                frame: make_shm(64, 48),
            },
            &mut st,
            None,
            40,
            40_000,
        );
        assert_eq!(
            direct.frame.as_ref().map(MediaFrameInput::size),
            Some((64, 48))
        );

        let ignored_child = proc.handle_event(
            WaylandEvent::CommitShm {
                surface: game_sub,
                frame: make_shm(128, 72),
            },
            &mut st,
            None,
            50,
            50_000,
        );
        assert!(ignored_child.frame.is_none());
    }

    /// Live hardware smoke test (run on NVIDIA Linux with `--ignored --nocapture`):
    /// verifies headless NVIDIA EGL DMA-BUF discovery, `IsolatedNullSink` creation,
    /// `vkcube --wsi wayland` + `gamescope --backend wayland -- glxgears` zero-copy DMA-BUF
    /// commits into `glyph-wayland`, and real RTX NVENC HEVC encoding of those DMA-BUFs.
    #[test]
    #[ignore = "requires live NVIDIA Linux GPU, PipeWire, vkcube, and gamescope"]
    fn live_rtx_dmabuf_gamescope_and_null_sink_smoke() {
        use glyph_media::{MediaColorInfo, MediaEncoderConfig};

        let gpu = discover_gpu_for_wayland();
        eprintln!(
            "GPU probe: is_nvidia={} vk_device_id={:?} dmabuf_pairs={}",
            gpu.is_nvidia,
            gpu.vk_device_id,
            gpu.dmabuf.as_ref().map_or(0, |d| d.formats.len())
        );
        assert!(gpu.dmabuf.is_some(), "expected NVIDIA EGL DMA-BUF config");

        // 1. Verify client-scoped PipeWire null sink creation & clean teardown.
        let sink_name = format!("g3d-app-smoke-{}", std::process::id());
        let sink = IsolatedNullSink::create(sink_name.clone(), "Stage Smoke Sink".to_owned())
            .expect("create PipeWire null sink");
        eprintln!("PipeWire null sink created: {}", sink.sink_name());

        // 2. Verify both native Vulkan Wayland (`vkcube`) and X11-via-gamescope (`glxgears`)
        //    commit real RTX DMA-BUFs into `glyph-wayland` AND encode through NVENC HEVC.
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        for (label, gamescope, argv) in [
            (
                "vkcube-wayland",
                false,
                vec![
                    "vkcube".to_owned(),
                    "--wsi".to_owned(),
                    "wayland".to_owned(),
                ],
            ),
            ("gamescope-glxgears", true, vec!["glxgears".to_owned()]),
        ] {
            let (wake_tx, wake_rx) = mpsc::channel::<()>();
            let sock_name = format!("g3d-smoke-{}-{label}", std::process::id());
            let host = WaylandHost::start_in(
                &runtime_dir,
                WaylandConfig {
                    socket_name: Some(sock_name.clone()),
                    output_size: (640, 480),
                    output_scale: 1,
                    advertise_dmabuf: true,
                    dmabuf: gpu.dmabuf.clone(),
                },
                Arc::new(move || {
                    let _ = wake_tx.send(());
                }),
            )
            .expect("start WaylandHost");
            host.send(WaylandCommand::SetOutputRefresh {
                refresh_mhz: i32::from(GAMESCOPE_MIN_INTERNAL_REFRESH_HZ) * 1000,
            });
            assert!(host.dmabuf_enabled(), "dmabuf must be enabled");

            let spec = AppLaunchSpec {
                argv,
                gamescope,
                width: 640,
                height: 480,
                fps: 60,
                bitrate_kbps: 8_000,
                audio: true,
                title: Some(label.to_owned()),
                cwd: None,
                env: vec![],
                remap_super_to_ctrl: false,
            };
            let mut child = spawn_child_app(
                &spec,
                &sock_name,
                &runtime_dir,
                &gpu,
                Some(sink.sink_name()),
            )
            .expect("spawn test app");
            let child_pid = child.id();

            let mut dmabuf_encoded = 0usize;
            let mut shm_seen = 0usize;
            let mut encoder: Option<Box<dyn glyph_media::MediaEncoder>> = None;
            let mut enc_dims: (u16, u16) = (0, 0);
            let deadline = Instant::now() + Duration::from_secs(8);
            let start = Instant::now();

            while Instant::now() < deadline && dmabuf_encoded < 3 {
                let rem = deadline.saturating_duration_since(Instant::now());
                if wake_rx
                    .recv_timeout(rem.min(Duration::from_millis(200)))
                    .is_ok()
                {
                    while wake_rx.try_recv().is_ok() {}
                }
                for ev in host.drain_events() {
                    match ev {
                        WaylandEvent::ToplevelNew { surface, title, .. } => {
                            eprintln!("[{label}] ToplevelNew title={title:?}");
                            host.send(WaylandCommand::ConfigureToplevel {
                                surface,
                                width: 640,
                                height: 480,
                                activated: true,
                                maximized: false,
                                fullscreen: false,
                                resizing: false,
                            });
                            host.send(WaylandCommand::KeyboardFocus {
                                surface: Some(surface),
                            });
                        }
                        WaylandEvent::CommitDmabuf { surface, frame } => {
                            let w = (frame.width & !1) as u16;
                            let h = (frame.height & !1) as u16;
                            let (dev_id, inode) = fstat_dev_ino(frame.fd.as_raw_fd());
                            if encoder.is_none() || enc_dims != (w, h) {
                                let mut enc = create_media_encoder(CodecId::HevcAnnexB)
                                    .expect("create HEVC NVENC");
                                enc.configure(MediaEncoderConfig {
                                    codec_id: CodecId::HevcAnnexB,
                                    width: w,
                                    height: h,
                                    color_info: MediaColorInfo::Bt709Limited,
                                    target_fps: 60,
                                    bitrate_kbps: 8_000,
                                    max_gop_frames: 60,
                                })
                                .expect("configure HEVC NVENC");
                                encoder = Some(enc);
                                enc_dims = (w, h);
                            }
                            let media_in = MediaFrameInput::DmaBuf(LinuxDmaBufFrame {
                                width: w,
                                height: h,
                                drm_fourcc: frame.drm_format,
                                drm_modifier: frame.modifier,
                                offset: frame.offset,
                                stride: frame.stride,
                                pts_us: start.elapsed().as_micros() as u64,
                                dev_id,
                                inode,
                                fd: Arc::new(frame.fd),
                                damage_rects: vec![],
                                on_release: None,
                            });
                            let units = encoder
                                .as_mut()
                                .unwrap()
                                .encode(&media_in)
                                .expect("NVENC zero-copy DMA-BUF encode");
                            let bytes: usize = units.iter().map(|u| u.payload.len()).sum();
                            eprintln!(
                                "[{label}] DMA-BUF #{dmabuf_encoded} {}x{} fourcc={:#x} mod={:#x} -> NVENC HEVC {} bytes (units={})",
                                w, h, frame.drm_format, frame.modifier, bytes, units.len()
                            );
                            if bytes > 0 {
                                dmabuf_encoded += 1;
                            }
                            host.send(WaylandCommand::BufferDone {
                                surface,
                                buffer_id: frame.buffer_id,
                                commit_id: frame.commit_id,
                            });
                            host.send(WaylandCommand::FrameDone {
                                surface,
                                time_ms: start.elapsed().as_millis() as u32,
                            });
                        }
                        WaylandEvent::CommitShm { surface, .. } => {
                            shm_seen += 1;
                            host.send(WaylandCommand::FrameDone {
                                surface,
                                time_ms: start.elapsed().as_millis() as u32,
                            });
                        }
                        WaylandEvent::FrameRequested { surface } => {
                            host.send(WaylandCommand::FrameDone {
                                surface,
                                time_ms: start.elapsed().as_millis() as u32,
                            });
                        }
                        _ => {}
                    }
                }
            }
            kill_unreaped_process_group(child_pid);
            let _ = child.wait();
            drop(encoder);
            drop(host);
            assert!(
                dmabuf_encoded >= 3,
                "[{label}] expected >= 3 NVENC-encoded RTX DMA-BUFs, got {dmabuf_encoded} (shm_seen={shm_seen})"
            );
        }

        sink.stop();
    }
}
