//! Nested Linux Wayland surfaces: [`WaylandManager`] runs `glyph_wayland::WaylandHost`
//! and routes its events; each toplevel is a [`WaylandSurfaceProvider`] that turns committed
//! `wl_shm` buffers into [`PixelFrame`]s and compositor messages into [`WaylandCommand`]s.
//!
//! Providers never hold the server handle: commands collect in an outbox that the app
//! flushes through [`WaylandManager::send`] once per event-loop turn (and before a closed
//! provider is dropped), so the provider stays a plain, testable value.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use glyph_port::{
    CompositorMessage, ContentKind, MouseButton, PixelFormat, PixelFrame, SurfaceInput,
    SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_wayland::{
    ClientId, ShmFormat, ShmFrame, SurfaceKey, WaylandCommand, WaylandConfig, WaylandEvent,
    WaylandHost,
};
use glyph_wm::{SizeConstraints, SurfaceId, WindowConfigure};

use super::pixels::{validate_frame, AckMode, PixelSurface};

/// Linux `BTN_LEFT`.
pub const BTN_LEFT: u32 = 0x110;
/// Linux `BTN_RIGHT`.
pub const BTN_RIGHT: u32 = 0x111;
/// Linux `BTN_MIDDLE`.
pub const BTN_MIDDLE: u32 = 0x112;
/// Linux `BTN_SIDE` (browser back).
pub const BTN_SIDE: u32 = 0x113;
/// Linux `BTN_EXTRA` (browser forward).
pub const BTN_EXTRA: u32 = 0x114;

/// Shared child-process table reaped lazily without spawning a thread per launched app.
static SPAWNED_CHILDREN: OnceLock<Mutex<Vec<(u32, String, Child)>>> = OnceLock::new();

/// Non-blockingly reap any exited Wayland apps launched via [`spawn_wayland_app`].
pub fn reap_spawned_wayland_apps() {
    let Some(lock) = SPAWNED_CHILDREN.get() else {
        return;
    };
    let Ok(mut list) = lock.lock() else {
        return;
    };
    list.retain_mut(|(pid, name, child)| match child.try_wait() {
        Ok(Some(status)) => {
            log::info!("glyph-host: wayland app {name:?} (pid {pid}) exited: {status}");
            false
        }
        Ok(None) => true,
        Err(e) => {
            log::warn!("glyph-host: wayland app {name:?} (pid {pid}) try_wait failed: {e}");
            false
        }
    });
}

/// Map a W3C `KeyboardEvent.code` (as winit names it, `Super*` included) to a Linux evdev
/// keycode (`input-event-codes.h`; XKB adds 8 on the server side).
#[must_use]
pub fn w3c_code_to_evdev(code: &str) -> Option<u32> {
    let k = match code {
        "Escape" => 1,
        "Digit1" => 2,
        "Digit2" => 3,
        "Digit3" => 4,
        "Digit4" => 5,
        "Digit5" => 6,
        "Digit6" => 7,
        "Digit7" => 8,
        "Digit8" => 9,
        "Digit9" => 10,
        "Digit0" => 11,
        "Minus" => 12,
        "Equal" => 13,
        "Backspace" => 14,
        "Tab" => 15,
        "KeyQ" => 16,
        "KeyW" => 17,
        "KeyE" => 18,
        "KeyR" => 19,
        "KeyT" => 20,
        "KeyY" => 21,
        "KeyU" => 22,
        "KeyI" => 23,
        "KeyO" => 24,
        "KeyP" => 25,
        "BracketLeft" => 26,
        "BracketRight" => 27,
        "Enter" => 28,
        "ControlLeft" => 29,
        "KeyA" => 30,
        "KeyS" => 31,
        "KeyD" => 32,
        "KeyF" => 33,
        "KeyG" => 34,
        "KeyH" => 35,
        "KeyJ" => 36,
        "KeyK" => 37,
        "KeyL" => 38,
        "Semicolon" => 39,
        "Quote" => 40,
        "Backquote" => 41,
        "ShiftLeft" => 42,
        "Backslash" => 43,
        "KeyZ" => 44,
        "KeyX" => 45,
        "KeyC" => 46,
        "KeyV" => 47,
        "KeyB" => 48,
        "KeyN" => 49,
        "KeyM" => 50,
        "Comma" => 51,
        "Period" => 52,
        "Slash" => 53,
        "ShiftRight" => 54,
        "NumpadMultiply" => 55,
        "AltLeft" => 56,
        "Space" => 57,
        "CapsLock" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "NumLock" => 69,
        "ScrollLock" => 70,
        "Numpad7" => 71,
        "Numpad8" => 72,
        "Numpad9" => 73,
        "NumpadSubtract" => 74,
        "Numpad4" => 75,
        "Numpad5" => 76,
        "Numpad6" => 77,
        "NumpadAdd" => 78,
        "Numpad1" => 79,
        "Numpad2" => 80,
        "Numpad3" => 81,
        "Numpad0" => 82,
        "NumpadDecimal" => 83,
        "IntlBackslash" => 86,
        "F11" => 87,
        "F12" => 88,
        "IntlRo" => 89,
        "NumpadEnter" => 96,
        "ControlRight" => 97,
        "NumpadDivide" => 98,
        "PrintScreen" => 99,
        "AltRight" => 100,
        "Home" => 102,
        "ArrowUp" => 103,
        "PageUp" => 104,
        "ArrowLeft" => 105,
        "ArrowRight" => 106,
        "End" => 107,
        "ArrowDown" => 108,
        "PageDown" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "AudioVolumeMute" => 113,
        "AudioVolumeDown" => 114,
        "AudioVolumeUp" => 115,
        "NumpadEqual" => 117,
        "Pause" => 119,
        "NumpadComma" => 121,
        "Lang1" => 122,
        "Lang2" => 123,
        "IntlYen" => 124,
        "MetaLeft" | "SuperLeft" | "OSLeft" => 125,
        "MetaRight" | "SuperRight" | "OSRight" => 126,
        "ContextMenu" => 127,
        "MediaTrackNext" => 163,
        "MediaPlayPause" => 164,
        "MediaTrackPrevious" => 165,
        "MediaStop" => 166,
        "NumpadParenLeft" => 179,
        "NumpadParenRight" => 180,
        "F13" => 183,
        "F14" => 184,
        "F15" => 185,
        "F16" => 186,
        "F17" => 187,
        "F18" => 188,
        "F19" => 189,
        "F20" => 190,
        "F21" => 191,
        "F22" => 192,
        "F23" => 193,
        "F24" => 194,
        _ => return None,
    };
    Some(k)
}

/// Map a pointer button to its Linux `BTN_*` code (winit's back/forward arrive as `Other(8|9)`).
#[must_use]
pub fn mouse_button_to_linux(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(BTN_LEFT),
        MouseButton::Right => Some(BTN_RIGHT),
        MouseButton::Middle => Some(BTN_MIDDLE),
        MouseButton::Other(8) => Some(BTN_SIDE),
        MouseButton::Other(9) => Some(BTN_EXTRA),
        MouseButton::Other(_) => None,
    }
}

/// Convert a committed `wl_shm` buffer into a [`PixelFrame`]: `ARGB8888` is little-endian
/// BGRA with premultiplied alpha, `XRGB8888` is BGRX drawn opaque.
pub fn shm_to_pixel_frame(frame: ShmFrame) -> Result<PixelFrame, String> {
    let (format, premultiplied) = match frame.format {
        ShmFormat::Argb8888 => (PixelFormat::Bgra8, true),
        ShmFormat::Xrgb8888 => (PixelFormat::Xrgb8, false),
    };
    let pf = PixelFrame {
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        format,
        premultiplied,
        data: frame.data,
    };
    validate_frame(&pf)?;
    Ok(pf)
}

/// Convert a committed `wl_shm` buffer into a [`PixelFrame`], optionally cropping to a
/// client's `xdg_surface.set_window_geometry` rect (strips CSD shadow margins).
pub fn shm_to_pixel_frame_cropped(
    frame: ShmFrame,
    geometry: Option<(i32, i32, u32, u32)>,
) -> Result<PixelFrame, String> {
    let pf = shm_to_pixel_frame(frame)?;
    let Some((gx, gy, gw, gh)) = geometry else {
        return Ok(pf);
    };
    let x0 = gx.max(0) as u32;
    let y0 = gy.max(0) as u32;
    if x0 >= pf.width || y0 >= pf.height || gw == 0 || gh == 0 {
        return Ok(pf);
    }
    let cw = gw.min(pf.width - x0);
    let ch = gh.min(pf.height - y0);
    if x0 == 0 && y0 == 0 && cw == pf.width && ch == pf.height {
        return Ok(pf);
    }
    let dst_stride = cw * 4;
    let mut data = Vec::with_capacity((dst_stride as usize) * (ch as usize));
    let src_stride = pf.stride as usize;
    let row_bytes = dst_stride as usize;
    let x_off = (x0 as usize) * 4;
    for row in 0..(ch as usize) {
        let start = ((y0 as usize) + row) * src_stride + x_off;
        data.extend_from_slice(&pf.data[start..start + row_bytes]);
    }
    Ok(PixelFrame {
        width: cw,
        height: ch,
        stride: dst_stride,
        format: pf.format,
        premultiplied: pf.premultiplied,
        data,
    })
}

/// Environment every nested Wayland child gets, so toolkits pick the nested display.
#[must_use]
pub fn wayland_child_env(wayland_display: &str) -> BTreeMap<String, String> {
    wayland_child_env_with_runtime(wayland_display, None)
}

/// Like [`wayland_child_env`], also exporting `XDG_RUNTIME_DIR` when `runtime_dir` is known.
#[must_use]
pub fn wayland_child_env_with_runtime(
    wayland_display: &str,
    runtime_dir: Option<&Path>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = [
        ("WAYLAND_DISPLAY", wayland_display),
        ("QT_QPA_PLATFORM", "wayland"),
        ("GDK_BACKEND", "wayland"),
        ("MOZ_ENABLE_WAYLAND", "1"),
        ("SDL_VIDEODRIVER", "wayland"),
        ("WINIT_UNIX_BACKEND", "wayland"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    if let Some(dir) = runtime_dir {
        env.insert(
            "XDG_RUNTIME_DIR".to_owned(),
            dir.to_string_lossy().into_owned(),
        );
    }
    env
}

/// Spawn `argv` as a detached child of the nested compositor (own process group, null stdio)
/// and return its pid. Removes `WAYLAND_SOCKET` and `DISPLAY` so child GUI apps never escape
/// to the outer X11/Wayland server; reaped via [`reap_spawned_wayland_apps`] (no thread leak).
pub fn spawn_wayland_app(argv: &[String], wayland_display: &str) -> Result<u32, String> {
    spawn_wayland_app_with_runtime(argv, wayland_display, None)
}

/// Like [`spawn_wayland_app`], also exporting `XDG_RUNTIME_DIR` when `runtime_dir` is provided.
pub fn spawn_wayland_app_with_runtime(
    argv: &[String],
    wayland_display: &str,
    runtime_dir: Option<&Path>,
) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;

    let (program, args) = argv
        .split_first()
        .ok_or_else(|| "spawn_wayland_app: empty argv".to_owned())?;
    if program.trim().is_empty() {
        return Err("spawn_wayland_app: empty program name".to_owned());
    }
    if wayland_display.trim().is_empty() {
        return Err("spawn_wayland_app: no WAYLAND_DISPLAY".to_owned());
    }
    reap_spawned_wayland_apps();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .envs(wayland_child_env_with_runtime(wayland_display, runtime_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {program:?} failed: {e}"))?;
    let pid = child.id();
    let lock = SPAWNED_CHILDREN.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut list) = lock.lock() {
        list.push((pid, program.clone(), child));
    }
    Ok(pid)
}

/// Where one [`WaylandEvent`] should go, resolved by [`WaylandManager::route`].
#[derive(Debug)]
pub enum WaylandRoute {
    /// A new toplevel: create a provider and open a window for it.
    New {
        key: SurfaceKey,
        title: String,
        app_id: String,
    },
    /// An event for an already-hosted surface.
    Surface(SurfaceId, WaylandEvent),
    /// These surfaces' toplevels are gone (closed or their client disconnected).
    Closed(Vec<SurfaceId>),
    /// Nothing to do (unknown surface, selection change).
    Ignore,
}

/// Owns the optional nested Wayland server and maps its surfaces to host [`SurfaceId`]s.
pub struct WaylandManager {
    host: Option<WaylandHost>,
    display: Option<String>,
    surfaces: HashMap<SurfaceKey, SurfaceId>,
    epoch: Instant,
}

impl WaylandManager {
    /// A manager with no server (`--stage-wayland none`, non-Linux, or start failure).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            host: None,
            display: None,
            surfaces: HashMap::new(),
            epoch: Instant::now(),
        }
    }

    /// Start the nested server unless `requested_display` is `Some("none")`. Never fails:
    /// an unavailable server is logged and the manager stays disabled.
    pub fn start(
        requested_display: Option<&str>,
        output_size: (u32, u32),
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let requested = requested_display.map(str::trim).filter(|s| !s.is_empty());
        if requested.is_some_and(|s| s.eq_ignore_ascii_case("none")) {
            log::info!("glyph-host: nested Wayland disabled (--stage-wayland none)");
            return Self::disabled();
        }
        let config = WaylandConfig {
            socket_name: requested.map(str::to_owned),
            output_size: (output_size.0.max(1), output_size.1.max(1)),
            output_scale: 1,
            advertise_dmabuf: false,
        };
        match WaylandHost::start(config, wake) {
            Ok(host) => {
                let display = host.socket_name().to_owned();
                log::info!(
                    "glyph-host: nested Wayland compositor listening on WAYLAND_DISPLAY={display} ({})",
                    host.socket_path().display()
                );
                Self {
                    host: Some(host),
                    display: Some(display),
                    surfaces: HashMap::new(),
                    epoch: Instant::now(),
                }
            }
            Err(err) => {
                log::info!("glyph-host: nested Wayland unavailable ({err}); continuing without it");
                Self::disabled()
            }
        }
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.host.is_some()
    }

    /// `WAYLAND_DISPLAY` value for children, when the server runs.
    #[must_use]
    pub fn display(&self) -> Option<&str> {
        self.display.as_deref()
    }

    /// Directory containing the nested Wayland socket (`XDG_RUNTIME_DIR` for children).
    #[must_use]
    pub fn runtime_dir(&self) -> Option<PathBuf> {
        self.host
            .as_ref()
            .and_then(|h| h.socket_path().parent().map(Path::to_path_buf))
    }

    /// Release all depressed keys in the seat XKB tracker (prevents latched modifiers across
    /// host focus loss or WM chord focus switches).
    pub fn release_all_keys(&self) {
        if self.host.is_some() {
            self.send(WaylandCommand::ReleaseAllKeys {
                time_ms: self.now_ms(),
            });
        }
    }

    /// Milliseconds since the manager started (Wayland event timestamps; wraps at `u32`).
    #[must_use]
    pub fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() & u128::from(u32::MAX)) as u32
    }

    #[must_use]
    pub fn epoch(&self) -> Instant {
        self.epoch
    }

    pub fn send(&self, cmd: WaylandCommand) {
        if let Some(host) = &self.host {
            host.send(cmd);
        }
    }

    #[must_use]
    pub fn drain_events(&self) -> Vec<WaylandEvent> {
        self.host
            .as_ref()
            .map(WaylandHost::drain_events)
            .unwrap_or_default()
    }

    /// Record that `key` is hosted as `surface`.
    pub fn bind(&mut self, key: SurfaceKey, surface: SurfaceId) {
        self.surfaces.insert(key, surface);
    }

    /// Forget a host surface (its window closed or its provider unregistered).
    pub fn forget(&mut self, surface: SurfaceId) {
        self.surfaces.retain(|_, sid| *sid != surface);
    }

    #[must_use]
    pub fn surface_count(&self) -> usize {
        self.surfaces.len()
    }

    /// Resolve where `ev` goes. A `ToplevelNew` for an already-bound key routes as a
    /// title/app-id update rather than a second window.
    pub fn route(&mut self, ev: WaylandEvent) -> WaylandRoute {
        match ev {
            WaylandEvent::ToplevelNew {
                surface,
                title,
                app_id,
            } => match self.surfaces.get(&surface) {
                Some(&sid) => WaylandRoute::Surface(
                    sid,
                    WaylandEvent::ToplevelNew {
                        surface,
                        title,
                        app_id,
                    },
                ),
                None => WaylandRoute::New {
                    key: surface,
                    title,
                    app_id,
                },
            },
            WaylandEvent::ToplevelClosed { surface } => match self.surfaces.remove(&surface) {
                Some(sid) => WaylandRoute::Closed(vec![sid]),
                None => WaylandRoute::Ignore,
            },
            WaylandEvent::ClientDisconnected { client } => {
                let gone = self.take_client(client);
                if gone.is_empty() {
                    WaylandRoute::Ignore
                } else {
                    WaylandRoute::Closed(gone)
                }
            }
            WaylandEvent::SelectionChanged { .. } => WaylandRoute::Ignore,
            WaylandEvent::ToplevelTitle { surface, .. }
            | WaylandEvent::ToplevelAppId { surface, .. }
            | WaylandEvent::ToplevelLimits { surface, .. }
            | WaylandEvent::CommitShm { surface, .. }
            | WaylandEvent::FrameRequested { surface }
            | WaylandEvent::WindowGeometry { surface, .. }
            | WaylandEvent::AckConfigure { surface, .. }
            | WaylandEvent::Mapped { surface }
            | WaylandEvent::Unmapped { surface } => match self.surfaces.get(&surface) {
                Some(&sid) => WaylandRoute::Surface(sid, ev),
                None => WaylandRoute::Ignore,
            },
        }
    }

    fn take_client(&mut self, client: ClientId) -> Vec<SurfaceId> {
        let mut gone: Vec<SurfaceId> = self
            .surfaces
            .iter()
            .filter(|(k, _)| k.client == client)
            .map(|(_, sid)| *sid)
            .collect();
        gone.sort();
        self.surfaces.retain(|k, _| k.client != client);
        gone
    }
}

/// One nested Wayland toplevel presented as an [`ContentKind::ExternalTexture`] surface.
pub struct WaylandSurfaceProvider {
    surface_id: SurfaceId,
    key: SurfaceKey,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    outbox: Vec<WaylandCommand>,
    epoch: Instant,
    last_configure: Option<WindowConfigure>,
    window_geometry: Option<(i32, i32, u32, u32)>,
    geo_origin: (f64, f64),
    frame_requested: bool,
    focused: bool,
    visible: bool,
    pointer_inside: bool,
    keys_down: HashSet<u32>,
    meta_dirty: bool,
    constraints_dirty: bool,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
}

impl WaylandSurfaceProvider {
    #[must_use]
    pub fn new(
        surface_id: SurfaceId,
        key: SurfaceKey,
        texture_id: u64,
        title: String,
        app_id: String,
        epoch: Instant,
    ) -> Self {
        let title = if title.trim().is_empty() {
            if app_id.trim().is_empty() {
                format!("wayland-{}", key.object_id)
            } else {
                app_id.clone()
            }
        } else {
            title
        };
        Self {
            surface_id,
            key,
            meta: SurfaceMeta {
                title,
                app_id: if app_id.is_empty() {
                    "glyph.wayland".to_owned()
                } else {
                    app_id
                },
                kind: ContentKind::ExternalTexture,
                constraints: SizeConstraints::default(),
                initial_depth: 0.0,
                takes_key_focus: true,
            },
            pixels: PixelSurface::new(texture_id, AckMode::NextFrame),
            outbox: Vec::new(),
            epoch,
            last_configure: None,
            window_geometry: None,
            geo_origin: (0.0, 0.0),
            frame_requested: false,
            focused: false,
            visible: true,
            pointer_inside: false,
            keys_down: HashSet::new(),
            meta_dirty: false,
            constraints_dirty: false,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
        }
    }

    #[must_use]
    pub fn key(&self) -> SurfaceKey {
        self.key
    }

    #[must_use]
    pub fn pixels(&self) -> &PixelSurface {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns `true` (and clears the flag) if the client committed a frame callback without a buffer.
    pub fn take_frame_requested(&mut self) -> bool {
        std::mem::take(&mut self.frame_requested)
    }

    /// Request a graceful close via `xdg_toplevel.close` without immediately marking the surface
    /// closed (so a client showing a "Save changes?" dialog stays visible and interactive).
    pub fn request_graceful_close(&mut self) {
        if !self.closed {
            self.outbox
                .push(WaylandCommand::CloseToplevel { surface: self.key });
        }
    }

    fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() & u128::from(u32::MAX)) as u32
    }

    /// Commands queued for the Wayland server since the last call.
    pub fn take_commands(&mut self) -> Vec<WaylandCommand> {
        std::mem::take(&mut self.outbox)
    }

    /// Queue `wl_surface.frame` completion after a rendered frame that drew this surface.
    pub fn frame_done(&mut self, time_ms: u32) {
        if !self.closed {
            self.outbox.push(WaylandCommand::FrameDone {
                surface: self.key,
                time_ms,
            });
        }
    }

    /// The toplevel is gone server-side: unregister on the next poll, send nothing more.
    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Apply one surface-scoped event from the server.
    pub fn handle_wayland_event(&mut self, ev: WaylandEvent) {
        match ev {
            WaylandEvent::ToplevelNew { title, app_id, .. } => {
                if !title.trim().is_empty() && title != self.meta.title {
                    self.meta.title = title;
                    self.meta_dirty = true;
                }
                if !app_id.is_empty() {
                    self.meta.app_id = app_id;
                }
            }
            WaylandEvent::ToplevelTitle { title, .. } => {
                if title != self.meta.title {
                    self.meta.title = title;
                    self.meta_dirty = true;
                }
            }
            WaylandEvent::ToplevelAppId { app_id, .. } => {
                self.meta.app_id = app_id;
            }
            WaylandEvent::ToplevelLimits {
                min_size, max_size, ..
            } => {
                let defaults = SizeConstraints::default();
                let mut c = self.meta.constraints;
                c.min_width = if min_size.0 > 0 {
                    min_size.0 as f32
                } else {
                    defaults.min_width
                };
                c.min_height = if min_size.1 > 0 {
                    min_size.1 as f32
                } else {
                    defaults.min_height
                };
                c.max_width = (max_size.0 > 0).then_some(max_size.0 as f32);
                c.max_height = (max_size.1 > 0).then_some(max_size.1 as f32);
                if c != self.meta.constraints {
                    self.meta.constraints = c;
                    self.constraints_dirty = true;
                }
            }
            WaylandEvent::WindowGeometry {
                x,
                y,
                width,
                height,
                ..
            } => {
                self.window_geometry = Some((x, y, width, height));
                self.geo_origin = (f64::from(x.max(0)), f64::from(y.max(0)));
            }
            WaylandEvent::FrameRequested { .. } => {
                self.frame_requested = true;
            }
            WaylandEvent::AckConfigure { .. } => {}
            WaylandEvent::CommitShm { frame, .. } => {
                match shm_to_pixel_frame_cropped(frame, self.window_geometry) {
                    Ok(pf) => self.pixels.push_frame(pf, None),
                    Err(err) => log::warn!(
                        "glyph-host: wayland surface {:?} sent an unusable buffer: {err}",
                        self.key
                    ),
                }
            }
            WaylandEvent::Mapped { .. } => self.visible = true,
            WaylandEvent::Unmapped { .. } => self.visible = false,
            WaylandEvent::ToplevelClosed { .. } | WaylandEvent::ClientDisconnected { .. } => {
                self.closed = true;
            }
            WaylandEvent::SelectionChanged { .. } => {}
        }
    }

    fn send_configure(&mut self, configure: &WindowConfigure) {
        let (width, height) = super::pixels::configure_px(configure);
        self.outbox.push(WaylandCommand::ConfigureToplevel {
            surface: self.key,
            width,
            height,
            activated: self.focused || configure.flags.focused,
            maximized: configure.flags.maximized,
            fullscreen: configure.flags.fullscreen,
            resizing: configure.flags.resizing,
        });
    }

    fn ensure_pointer_at(&mut self, x: f32, y: f32, time_ms: u32) {
        // Offset surface-local pointer coords by CSD window geometry origin so clicks align.
        let x = f64::from(x) + self.geo_origin.0;
        let y = f64::from(y) + self.geo_origin.1;
        if self.pointer_inside {
            self.outbox.push(WaylandCommand::PointerMotion {
                surface: self.key,
                x,
                y,
                time_ms,
            });
        } else {
            self.pointer_inside = true;
            self.outbox.push(WaylandCommand::PointerEnter {
                surface: self.key,
                x,
                y,
            });
        }
    }

    fn release_held_keys(&mut self, time_ms: u32) {
        let mut held: Vec<u32> = self.keys_down.drain().collect();
        held.sort_unstable();
        for evdev_keycode in held {
            self.outbox.push(WaylandCommand::Key {
                evdev_keycode,
                pressed: false,
                time_ms,
            });
        }
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        let time_ms = self.now_ms();
        match event {
            SurfaceInput::Key {
                key, code, pressed, ..
            } => {
                let evdev =
                    code.as_deref()
                        .and_then(w3c_code_to_evdev)
                        .or_else(|| match key.as_str() {
                            " " => Some(57),
                            other => w3c_code_to_evdev(other),
                        });
                let Some(evdev_keycode) = evdev else {
                    log::debug!("glyph-host: no evdev code for key {key:?} / {code:?}");
                    return;
                };
                // Clients run their own key repeat (wl_keyboard.repeat_info): forward each
                // physical press once, and always forward releases so seat modifiers never latch.
                let forward = if pressed {
                    self.keys_down.insert(evdev_keycode)
                } else {
                    self.keys_down.remove(&evdev_keycode);
                    true
                };
                if forward {
                    self.outbox.push(WaylandCommand::Key {
                        evdev_keycode,
                        pressed,
                        time_ms,
                    });
                }
            }
            SurfaceInput::PointerMotion { x, y } => self.ensure_pointer_at(x, y, time_ms),
            SurfaceInput::PointerLeave => {
                if self.pointer_inside {
                    self.pointer_inside = false;
                    self.outbox
                        .push(WaylandCommand::PointerLeave { surface: self.key });
                }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
            } => {
                let Some(linux_button) = mouse_button_to_linux(button) else {
                    return;
                };
                self.ensure_pointer_at(x, y, time_ms);
                self.outbox.push(WaylandCommand::PointerButton {
                    surface: self.key,
                    linux_button,
                    pressed,
                    time_ms,
                });
            }
            SurfaceInput::Scroll { dx, dy, x, y } => {
                if !(dx.is_finite() && dy.is_finite()) || (dx == 0.0 && dy == 0.0) {
                    return;
                }
                self.ensure_pointer_at(x, y, time_ms);
                // Host deltas are positive for wheel-up; Wayland axis is positive downward.
                self.outbox.push(WaylandCommand::PointerWheel {
                    surface: self.key,
                    dx_steps: -f64::from(dx),
                    dy_steps: -f64::from(dy),
                    time_ms,
                });
            }
            SurfaceInput::Paste(_) => {
                // Do not clobber the user's clipboard on IME commits; text-input-v3 will route
                // composed text directly without mutating wl_data_device selection.
            }
        }
    }
}

impl SurfaceProvider for WaylandSurfaceProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }
        if self.meta_dirty || self.constraints_dirty {
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title: self.meta_dirty.then(|| self.meta.title.clone()),
                urgent: None,
                constraints: self.constraints_dirty.then_some(self.meta.constraints),
            });
            self.meta_dirty = false;
            self.constraints_dirty = false;
        }
        if let Some(commit) = self.pixels.poll_commit(self.surface_id) {
            out.push(commit);
        }
        if self.closed && !self.unregister_emitted {
            self.unregister_emitted = true;
            out.push(SurfaceMessage::Unregister {
                surface: self.surface_id,
            });
        }
        out
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        if self.closed {
            return;
        }
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.pixels.configure(&configure);
                self.last_configure = Some(configure);
                self.send_configure(&configure);
            }
            CompositorMessage::Focus { focused, .. } => {
                if focused == self.focused {
                    return;
                }
                self.focused = focused;
                if focused {
                    self.outbox.push(WaylandCommand::KeyboardFocus {
                        surface: Some(self.key),
                    });
                } else {
                    let time_ms = self.now_ms();
                    self.release_held_keys(time_ms);
                    // Surface-scoped leave so out-of-order outbox flushes never strip a newly focused window.
                    self.outbox
                        .push(WaylandCommand::KeyboardLeave { surface: self.key });
                }
                if let Some(mut configure) = self.last_configure {
                    configure.flags.focused = focused;
                    self.send_configure(&configure);
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                self.visible = visible;
            }
            CompositorMessage::Input { event, .. } => self.handle_input(event),
            CompositorMessage::CloseRequested { .. } => {
                if self.focused {
                    self.focused = false;
                    let time_ms = self.now_ms();
                    self.release_held_keys(time_ms);
                    self.outbox
                        .push(WaylandCommand::KeyboardLeave { surface: self.key });
                }
                self.outbox
                    .push(WaylandCommand::CloseToplevel { surface: self.key });
                self.closed = true;
                self.unregister_emitted = true;
            }
        }
    }

    fn external_texture(&self) -> Option<glyph_port::ExternalTextureDesc> {
        self.pixels.external_texture()
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        self.pixels.take_frame()
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::Modifiers;
    use glyph_wm::{ConfigureSerial, WindowStateFlags};

    use super::*;

    fn key(object_id: u32) -> SurfaceKey {
        SurfaceKey {
            client: ClientId(1),
            object_id,
        }
    }

    fn provider() -> WaylandSurfaceProvider {
        WaylandSurfaceProvider::new(
            SurfaceId(40),
            key(3),
            900,
            "Kate".to_owned(),
            "org.kde.kate".to_owned(),
            Instant::now(),
        )
    }

    fn key_input(key: &str, code: Option<&str>, pressed: bool) -> CompositorMessage {
        CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::Key {
                key: key.to_owned(),
                code: code.map(str::to_owned),
                text: None,
                pressed,
                mods: Modifiers::default(),
            },
        }
    }

    #[test]
    fn w3c_code_table_covers_letters_digits_named_and_modifiers() {
        let letters = "QWERTYUIOP";
        for (i, c) in letters.chars().enumerate() {
            assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(16 + i as u32));
        }
        let home = "ASDFGHJKL";
        for (i, c) in home.chars().enumerate() {
            assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(30 + i as u32));
        }
        let bottom = "ZXCVBNM";
        for (i, c) in bottom.chars().enumerate() {
            assert_eq!(w3c_code_to_evdev(&format!("Key{c}")), Some(44 + i as u32));
        }
        for d in 1..=9u32 {
            assert_eq!(w3c_code_to_evdev(&format!("Digit{d}")), Some(1 + d));
        }
        assert_eq!(w3c_code_to_evdev("Digit0"), Some(11));
        for f in 1..=10u32 {
            assert_eq!(w3c_code_to_evdev(&format!("F{f}")), Some(58 + f));
        }
        assert_eq!(w3c_code_to_evdev("F11"), Some(87));
        assert_eq!(w3c_code_to_evdev("F12"), Some(88));
        let named = [
            ("Escape", 1),
            ("Backspace", 14),
            ("Tab", 15),
            ("Enter", 28),
            ("Space", 57),
            ("ArrowUp", 103),
            ("ArrowLeft", 105),
            ("ArrowRight", 106),
            ("ArrowDown", 108),
            ("Minus", 12),
            ("Equal", 13),
            ("BracketLeft", 26),
            ("BracketRight", 27),
            ("Semicolon", 39),
            ("Quote", 40),
            ("Backquote", 41),
            ("Backslash", 43),
            ("Comma", 51),
            ("Period", 52),
            ("Slash", 53),
            ("ShiftLeft", 42),
            ("ShiftRight", 54),
            ("ControlLeft", 29),
            ("ControlRight", 97),
            ("AltLeft", 56),
            ("AltRight", 100),
            ("MetaLeft", 125),
            ("SuperLeft", 125),
            ("MetaRight", 126),
            ("Delete", 111),
            ("Home", 102),
            ("End", 107),
            ("PageUp", 104),
            ("PageDown", 109),
        ];
        for (code, ev) in named {
            assert_eq!(w3c_code_to_evdev(code), Some(ev), "{code}");
        }
        assert_eq!(w3c_code_to_evdev("KeyÄ"), None);
        assert_eq!(w3c_code_to_evdev(""), None);
    }

    #[test]
    fn mouse_buttons_map_to_linux_btn_codes() {
        assert_eq!(mouse_button_to_linux(MouseButton::Left), Some(0x110));
        assert_eq!(mouse_button_to_linux(MouseButton::Right), Some(0x111));
        assert_eq!(mouse_button_to_linux(MouseButton::Middle), Some(0x112));
        assert_eq!(mouse_button_to_linux(MouseButton::Other(8)), Some(BTN_SIDE));
        assert_eq!(mouse_button_to_linux(MouseButton::Other(42)), None);
    }

    #[test]
    fn shm_frames_convert_to_pixel_frames() {
        let argb = shm_to_pixel_frame(ShmFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: ShmFormat::Argb8888,
            data: vec![1; 16],
        })
        .expect("argb");
        assert_eq!(argb.format, PixelFormat::Bgra8);
        assert!(argb.premultiplied);
        let xrgb = shm_to_pixel_frame(ShmFrame {
            width: 2,
            height: 2,
            stride: 12,
            format: ShmFormat::Xrgb8888,
            data: vec![1; 24],
        })
        .expect("xrgb");
        assert_eq!(xrgb.format, PixelFormat::Xrgb8);
        assert!(!xrgb.premultiplied);
        assert_eq!(xrgb.stride, 12);
        assert!(shm_to_pixel_frame(ShmFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: ShmFormat::Argb8888,
            data: vec![0; 7],
        })
        .is_err());
    }

    #[test]
    fn commit_shm_becomes_pending_upload_and_commit() {
        let mut p = provider();
        let first = p.poll(0.0);
        assert!(matches!(first[0], SurfaceMessage::Register { .. }));
        assert!(p.external_texture().is_none());

        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(40),
            configure: WindowConfigure {
                serial: ConfigureSerial(2),
                width: 800.0,
                height: 600.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(p.pixels().expect_px(), (800, 600));

        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(3),
            frame: ShmFrame {
                width: 800,
                height: 600,
                stride: 3200,
                format: ShmFormat::Argb8888,
                data: vec![0x80; 3200 * 600],
            },
        });
        let msgs = p.poll(0.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(2)),
                committed_size: (800.0, 600.0),
                ..
            }
        )));

        let frame = p.take_pixel_frame().expect("frame pending for upload");
        assert_eq!((frame.width, frame.height), (800, 600));
        assert!(p.take_pixel_frame().is_none());
        p.pixels_mut().mark_presented(&frame);
        let desc = p.external_texture().expect("texture after upload");
        assert_eq!(desc.texture_id, 900);
        assert_eq!(desc.expect_px, (800, 600));
    }

    #[test]
    fn configure_focus_input_and_close_translate_to_wayland_commands() {
        let mut p = provider();
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(40),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 1023.6,
                height: 700.2,
                depth: 0.0,
                flags: WindowStateFlags {
                    resizing: true,
                    ..WindowStateFlags::default()
                },
            },
        });
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(40),
            focused: true,
        });
        let cmds = p.take_commands();
        assert!(matches!(
            cmds[0],
            WaylandCommand::ConfigureToplevel {
                width: 1024,
                height: 700,
                activated: false,
                resizing: true,
                ..
            }
        ));
        assert!(matches!(
            cmds[1],
            WaylandCommand::KeyboardFocus { surface: Some(k) } if k == key(3)
        ));
        assert!(matches!(
            cmds[2],
            WaylandCommand::ConfigureToplevel {
                activated: true,
                ..
            }
        ));

        // Press (with a repeat) and release of KeyA: one press, one release.
        p.handle_message(key_input("a", Some("KeyA"), true));
        p.handle_message(key_input("a", Some("KeyA"), true));
        p.handle_message(key_input("a", Some("KeyA"), false));
        // No physical code: the logical name of a named key still maps.
        p.handle_message(key_input("Enter", None, true));
        let keys: Vec<(u32, bool)> = p
            .take_commands()
            .into_iter()
            .filter_map(|c| match c {
                WaylandCommand::Key {
                    evdev_keycode,
                    pressed,
                    ..
                } => Some((evdev_keycode, pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(keys, vec![(30, true), (30, false), (28, true)]);

        // Pointer: first event enters, later ones move; buttons map to BTN_*; scroll inverts.
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Right,
                pressed: true,
                x: 5.0,
                y: 6.0,
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::Scroll {
                dx: 0.0,
                dy: 1.0,
                x: 5.0,
                y: 6.0,
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::PointerLeave,
        });
        let ptr = p.take_commands();
        assert!(
            matches!(ptr[0], WaylandCommand::PointerEnter { x, y, .. } if x == 5.0 && y == 6.0)
        );
        assert!(matches!(
            ptr[1],
            WaylandCommand::PointerButton {
                linux_button: 0x111,
                pressed: true,
                ..
            }
        ));
        assert!(matches!(ptr[2], WaylandCommand::PointerMotion { .. }));
        assert!(matches!(
            ptr[3],
            WaylandCommand::PointerWheel { dy_steps, .. } if dy_steps < 0.0
        ));
        assert!(matches!(ptr[4], WaylandCommand::PointerLeave { .. }));

        p.frame_done(16);
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(40),
        });
        let tail = p.take_commands();
        assert!(matches!(
            tail[0],
            WaylandCommand::FrameDone { time_ms: 16, .. }
        ));
        assert!(tail
            .iter()
            .any(|c| matches!(c, WaylandCommand::KeyboardLeave { .. })));
        assert!(matches!(
            tail.last(),
            Some(WaylandCommand::CloseToplevel { .. })
        ));
        // Closed: nothing more is queued.
        p.frame_done(32);
        p.handle_message(key_input("a", Some("KeyA"), true));
        assert!(p.take_commands().is_empty());
    }

    #[test]
    fn manager_routes_new_surface_events_and_client_disconnects() {
        let mut m = WaylandManager::disabled();
        assert!(!m.is_active());
        assert!(m.display().is_none());
        assert!(m.drain_events().is_empty());

        let route = m.route(WaylandEvent::ToplevelNew {
            surface: key(3),
            title: "t".to_owned(),
            app_id: "a".to_owned(),
        });
        assert!(matches!(route, WaylandRoute::New { key: k, .. } if k == key(3)));
        m.bind(key(3), SurfaceId(40));
        m.bind(key(4), SurfaceId(41));
        assert!(matches!(
            m.route(WaylandEvent::Mapped { surface: key(3) }),
            WaylandRoute::Surface(SurfaceId(40), _)
        ));
        assert!(matches!(
            m.route(WaylandEvent::Mapped { surface: key(99) }),
            WaylandRoute::Ignore
        ));
        match m.route(WaylandEvent::ClientDisconnected {
            client: ClientId(1),
        }) {
            WaylandRoute::Closed(sids) => assert_eq!(sids, vec![SurfaceId(40), SurfaceId(41)]),
            other => panic!("expected Closed, got {other:?}"),
        }
        assert_eq!(m.surface_count(), 0);
    }

    #[test]
    fn start_with_none_stays_disabled() {
        let m = WaylandManager::start(Some("none"), (800, 600), Arc::new(|| {}));
        assert!(!m.is_active());
    }

    #[test]
    fn child_env_and_spawn_validation() {
        let env = wayland_child_env("glyph-stage-7");
        assert_eq!(env["WAYLAND_DISPLAY"], "glyph-stage-7");
        assert_eq!(env["QT_QPA_PLATFORM"], "wayland");
        assert_eq!(env["GDK_BACKEND"], "wayland");
        assert_eq!(env["MOZ_ENABLE_WAYLAND"], "1");
        assert_eq!(env["SDL_VIDEODRIVER"], "wayland");
        assert_eq!(env["WINIT_UNIX_BACKEND"], "wayland");
        assert!(spawn_wayland_app(&[], "glyph-stage-7").is_err());
        assert!(spawn_wayland_app(&["true".to_owned()], "").is_err());
        let pid = spawn_wayland_app(&["true".to_owned()], "glyph-stage-7").expect("spawn true");
        assert!(pid > 0);
        reap_spawned_wayland_apps();
    }

    #[test]
    fn window_geometry_crops_csd_margins_and_offsets_pointer_coordinates() {
        let mut p = provider();
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(3),
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        });
        // 4x4 buffer where inner 2x2 rect at (1,1) has distinct pixels [9,8,7,255].
        let mut data = vec![0u8; 4 * 4 * 4];
        for y in 1..3 {
            for x in 1..3 {
                let i = (y * 4 + x) * 4;
                data[i..i + 4].copy_from_slice(&[9, 8, 7, 255]);
            }
        }
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(3),
            frame: ShmFrame {
                width: 4,
                height: 4,
                stride: 16,
                format: ShmFormat::Argb8888,
                data,
            },
        });
        let frame = p.take_pixel_frame().expect("cropped frame");
        assert_eq!((frame.width, frame.height, frame.stride), (2, 2, 8));
        assert_eq!(frame.data, [9, 8, 7, 255].repeat(4));

        // Pointer at (5, 6) inside the logical window maps to (6, 7) in buffer space.
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::PointerMotion { x: 5.0, y: 6.0 },
        });
        let cmds = p.take_commands();
        assert!(
            matches!(cmds[0], WaylandCommand::PointerEnter { x, y, .. } if x == 6.0 && y == 7.0),
            "expected pointer offset by geometry origin (1,1), got {cmds:?}"
        );
    }

    #[test]
    fn focus_loss_releases_held_keys_and_sends_surface_scoped_keyboard_leave() {
        let mut p = provider();
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(40),
            focused: true,
        });
        p.handle_message(key_input("Control", Some("ControlLeft"), true));
        p.handle_message(key_input("Alt", Some("AltLeft"), true));
        let _ = p.take_commands();

        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(40),
            focused: false,
        });
        let cmds = p.take_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::Key {
                    evdev_keycode: 29,
                    pressed: false,
                    ..
                }
            )),
            "ControlLeft must be released on focus loss: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::Key {
                    evdev_keycode: 56,
                    pressed: false,
                    ..
                }
            )),
            "AltLeft must be released on focus loss: {cmds:?}"
        );
        assert!(
            cmds.iter().any(
                |c| matches!(c, WaylandCommand::KeyboardLeave { surface } if *surface == key(3))
            ),
            "focus loss must emit surface-scoped KeyboardLeave: {cmds:?}"
        );
    }
}
