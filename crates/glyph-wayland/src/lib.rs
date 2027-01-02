//! `glyph-wayland` — self-contained pure-Rust nested Linux Wayland compositor server
//! and XKB v1 keymap generator (zero `libwayland`, zero `libxkbcommon`).
//!
//! Runs the Wayland socket + epoll + wire protocol on a dedicated background thread and
//! exchanges typed [`WaylandCommand`]s and [`WaylandEvent`]s with `glyph-host`, which wraps
//! each toplevel window behind `glyph-port::SurfaceProvider`.
//!
//! On non-Linux targets, [`WaylandHost::start`] cleanly returns `Err("nested Wayland server
//! is only available on Linux")`, keeping cross-platform workspace builds green.
//!
//! Clients always get `wl_shm` (ARGB8888 and XRGB8888): each committed buffer is copied whole into
//! a [`ShmFrame`] and released to the client at once. With [`WaylandConfig::dmabuf`] set, the
//! server also advertises `zwp_linux_dmabuf_v1` v4 (and `wp_linux_drm_syncobj_manager_v1` v1 when
//! the render node opens): a committed single-plane DMA-BUF reaches the host as a zero-copy
//! [`DmabufFrame`] once its writer's fence signalled, and stays the client's until the host
//! answers it with [`WaylandCommand::BufferDone`] (exactly once per received frame).
//!
//! Frames are forwarded for toplevels, mapped `xdg_popup`s and the `wl_subsurface`s of either,
//! each keyed by its own [`SurfaceKey`]; [`WaylandEvent::PopupNew`] and
//! [`WaylandEvent::SubsurfaceTree`] arrive before the first frame of the surface they announce.
//! Every frame carries its surface's committed `wp_viewport` state (logical size, source crop)
//! and input region; a commit that changes only those sends [`WaylandEvent::SurfaceState`].
//! [`WaylandCommand::SetOutputScale`] advertises a fractional scale through
//! `wp_fractional_scale_v1` (and the rounded-up integer scale through `wl_output`).
//!
//! Adapted from Makepad's MIT-licensed `libs/wayland_server` and `libs/xkb_keymap` (`NOTICE`).

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
pub mod xkb;

/// A real `wl_shm` Wayland client for integration tests of hosts built on this crate
/// (`test-client` feature, Linux only).
#[cfg(all(target_os = "linux", feature = "test-client"))]
pub mod test_client {
    pub use crate::linux::test_client::{ClientEvent, ShmClient};
}

/// Unique client connection identifier assigned by the Wayland server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub u32);

/// Unique `(client, wl_surface object_id)` key identifying one Wayland surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SurfaceKey {
    pub client: ClientId,
    pub object_id: u32,
}

/// Pixel encoding of a committed `wl_shm` frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShmFormat {
    /// `WL_SHM_FORMAT_ARGB8888` (little-endian BGRA with premultiplied alpha).
    Argb8888,
    /// `WL_SHM_FORMAT_XRGB8888` (little-endian BGRX, opaque alpha).
    Xrgb8888,
}

/// One rectangle operation in a committed `wl_surface.set_input_region` list (surface-local
/// logical px).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRegionOp {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// `true` adds the rectangle to the region; `false` subtracts it.
    pub add: bool,
}

/// One changed rectangle of a [`ShmFrame`], in buffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// CPU-accessible pixel frame extracted from a committed `wl_shm` buffer.
#[derive(Clone, Debug)]
pub struct ShmFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: ShmFormat,
    pub data: Vec<u8>,
    /// Logical surface size in px after `wp_viewport` destination / buffer scale (`None` = buffer size).
    pub logical_size: Option<(u32, u32)>,
    /// `wp_viewport` source crop `(x, y, width, height)` in buffer pixels (`None` = full buffer).
    pub src_crop: Option<(f64, f64, f64, f64)>,
    /// Committed `wl_surface.set_input_region` ops in surface-local logical px
    /// (`None` = full surface interactive; `Some(vec![])` = click-through).
    pub input_region: Option<Vec<InputRegionOp>>,
    /// Buffer-pixel rectangles that changed since this surface's previous frame the host
    /// received, unioned across frames the server coalesced away. A frame whose pixels may all
    /// have changed (the first, a resize, a buffer transform) carries one rectangle covering the
    /// whole buffer; an empty list means no pixel changed. Whole-buffer client damage is narrowed
    /// to the row bands whose bytes changed.
    pub damage: Vec<DamageRect>,
}

/// Linux DMA-BUF capabilities advertised via `zwp_linux_dmabuf_v1` (v4 feedback) and
/// `wp_linux_drm_syncobj_v1` explicit synchronization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DmabufConfig {
    /// `dev_t` of the host GPU's DRM render node.
    pub main_device: u64,
    /// Single-plane 32-bpp `(drm_fourcc, drm_modifier)` pairs importable by the host GPU
    /// (`AR24`/`XR24`/`AB24`/`XB24`).
    pub formats: Vec<(u32, u64)>,
    /// Optional render node path (e.g. `/dev/dri/renderD128`) for DRM timeline syncobjs.
    pub render_node: Option<PathBuf>,
}

/// Zero-copy DMA-BUF frame handed from a Wayland client to `glyph-host`.
#[derive(Debug)]
pub struct DmabufFrame {
    /// Client's `wl_buffer` object ID, returned via [`WaylandCommand::BufferDone`].
    pub buffer_id: u32,
    /// Unique compositor-assigned token for this specific commit (prevents `wl_buffer` ID-reuse
    /// aliasing across surfaces and out-of-order release corruption).
    pub commit_id: u64,
    pub width: u32,
    pub height: u32,
    pub drm_format: u32,
    pub modifier: u64,
    pub stride: u32,
    pub offset: u32,
    #[cfg(target_os = "linux")]
    pub fd: std::os::fd::OwnedFd,
    #[cfg(target_os = "linux")]
    pub acquire_fence: Option<std::os::fd::OwnedFd>,
    pub premultiplied: bool,
    /// Logical surface size in px after `wp_viewport` destination / buffer scale (`None` = buffer size).
    pub logical_size: Option<(u32, u32)>,
    /// `wp_viewport` source crop `(x, y, width, height)` in buffer pixels (`None` = full buffer).
    pub src_crop: Option<(f64, f64, f64, f64)>,
    /// Committed `wl_surface.set_input_region` ops in surface-local logical px.
    pub input_region: Option<Vec<InputRegionOp>>,
    /// Buffer-pixel rectangles damaged by this commit (unioned across superseded undrained frames;
    /// empty means full-frame damage / unspecified).
    pub damage: Vec<DamageRect>,
}

/// Client-initiated window management request on an `xdg_toplevel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToplevelAction {
    Move,
    Resize { edges: u32 },
    Maximize(bool),
    Fullscreen(bool),
    Minimize,
    WindowMenu { x: i32, y: i32 },
}

/// Startup configuration for [`WaylandHost`].
#[derive(Clone, Debug)]
pub struct WaylandConfig {
    /// Optional explicit socket name under `$XDG_RUNTIME_DIR` (e.g. `"glyph-stage-0"`).
    /// When `None`, the server picks `"glyph-stage-<pid>"`.
    pub socket_name: Option<String>,
    /// Initial advertised `wl_output` logical size.
    pub output_size: (u32, u32),
    /// Initial advertised integer scale factor.
    pub output_scale: i32,
    /// Legacy boolean flag: setting it without [`Self::dmabuf`] is refused (the server needs an
    /// explicit capability table).
    pub advertise_dmabuf: bool,
    /// Optional GPU DMA-BUF capability table to advertise via `zwp_linux_dmabuf_v1` v4.
    pub dmabuf: Option<DmabufConfig>,
}

impl Default for WaylandConfig {
    fn default() -> Self {
        Self {
            socket_name: None,
            output_size: (1920, 1080),
            output_scale: 1,
            advertise_dmabuf: false,
            dmabuf: None,
        }
    }
}

/// Events delivered from the Wayland server thread to `glyph-host`.
#[derive(Debug)]
pub enum WaylandEvent {
    ToplevelNew {
        surface: SurfaceKey,
        title: String,
        app_id: String,
    },
    ToplevelTitle {
        surface: SurfaceKey,
        title: String,
    },
    ToplevelAppId {
        surface: SurfaceKey,
        app_id: String,
    },
    ToplevelLimits {
        surface: SurfaceKey,
        min_size: (u32, u32),
        max_size: (u32, u32),
    },
    /// Client-initiated `xdg_toplevel` request (CSD move, resize, maximize, fullscreen, minimize).
    ToplevelRequest {
        surface: SurfaceKey,
        action: ToplevelAction,
    },
    CommitShm {
        surface: SurfaceKey,
        frame: ShmFrame,
    },
    /// Zero-copy DMA-BUF buffer committed on a toplevel, subsurface, or popup surface; the host
    /// answers it exactly once with [`WaylandCommand::BufferDone`].
    CommitDmabuf {
        surface: SurfaceKey,
        frame: DmabufFrame,
    },
    /// A surface the host shows committed new viewport or input-region state without a new
    /// buffer (the fields mean what they mean on [`ShmFrame`]). Frames carry the same state, so
    /// this arrives only when it changed since the surface's last forwarded frame or state.
    SurfaceState {
        surface: SurfaceKey,
        logical_size: Option<(u32, u32)>,
        src_crop: Option<(f64, f64, f64, f64)>,
        input_region: Option<Vec<InputRegionOp>>,
    },
    /// A new `xdg_popup` anchored relative to `parent` (`x, y, width, height` in logical px).
    PopupNew {
        surface: SurfaceKey,
        parent: SurfaceKey,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        grab: bool,
    },
    /// An existing `xdg_popup` moved/resized via `xdg_popup.reposition`.
    PopupMoved {
        surface: SurfaceKey,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    /// An `xdg_popup` was dismissed or destroyed.
    PopupClosed {
        surface: SurfaceKey,
    },
    /// Bottom-to-top stacking of `wl_subsurface` children on `parent` (`None` marks `parent` itself).
    SubsurfaceTree {
        parent: SurfaceKey,
        stack: Vec<Option<(SurfaceKey, (i32, i32))>>,
    },
    /// Client requested a named cursor shape (`wp_cursor_shape_v1` shape enum `1..=34`).
    CursorShape {
        client: ClientId,
        shape: u32,
    },
    /// Client set a custom cursor with `wl_pointer.set_cursor`: `frame` is the cursor surface's
    /// latest `wl_shm` buffer (again on each new commit of it), `None` when the cursor is hidden
    /// (a null surface or a detached buffer). `hotspot` is in surface-local logical px.
    CursorSurface {
        client: ClientId,
        hotspot: (i32, i32),
        frame: Option<ShmFrame>,
    },
    /// The client committed `wl_surface.frame` callbacks (possibly without a new buffer,
    /// or on a subsurface) and needs a `FrameDone` tick after the next present.
    FrameRequested {
        surface: SurfaceKey,
    },
    /// Logical window geometry set via `xdg_surface.set_window_geometry` (CSD shadow crop).
    WindowGeometry {
        surface: SurfaceKey,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    /// The client explicitly acknowledged a compositor configure serial (`xdg_surface.ack_configure`).
    AckConfigure {
        surface: SurfaceKey,
        serial: u32,
    },
    Mapped {
        surface: SurfaceKey,
    },
    Unmapped {
        surface: SurfaceKey,
    },
    ToplevelClosed {
        surface: SurfaceKey,
    },
    /// A new Wayland client connected to the nested socket (`pid` from `SO_PEERCRED` when available).
    ClientConnected {
        client: ClientId,
        pid: Option<u32>,
    },
    /// The server disconnected a client after a protocol error or output-queue overflow.
    ClientError {
        client: ClientId,
        pid: Option<u32>,
        reason: String,
    },
    ClientDisconnected {
        client: ClientId,
    },
    SelectionChanged {
        text: String,
    },
    /// Client requested or released a pointer constraint (`zwp_pointer_constraints_v1`: locked or
    /// confined pointer) on `surface`.
    PointerConstraint {
        surface: SurfaceKey,
        locked: bool,
    },
}

/// Commands sent from `glyph-host` to the Wayland server thread.
#[derive(Clone, Debug)]
pub enum WaylandCommand {
    ConfigureToplevel {
        surface: SurfaceKey,
        width: u32,
        height: u32,
        activated: bool,
        maximized: bool,
        fullscreen: bool,
        resizing: bool,
    },
    CloseToplevel {
        surface: SurfaceKey,
    },
    KeyboardFocus {
        surface: Option<SurfaceKey>,
    },
    /// Clear keyboard focus only if `surface` still holds it (race-free focus handoff).
    KeyboardLeave {
        surface: SurfaceKey,
    },
    /// Release every key currently depressed in the seat XKB tracker so modifiers never latch.
    ReleaseAllKeys {
        time_ms: u32,
    },
    Key {
        /// Linux evdev keycode (e.g. `30` = KeyA; XKB adds +8 internally).
        evdev_keycode: u32,
        pressed: bool,
        time_ms: u32,
    },
    PointerEnter {
        surface: SurfaceKey,
        x: f64,
        y: f64,
    },
    PointerLeave {
        surface: SurfaceKey,
    },
    PointerMotion {
        surface: SurfaceKey,
        x: f64,
        y: f64,
        time_ms: u32,
    },
    /// Relative pointer motion (`zwp_relative_pointer_v1.relative_motion`), delivered to any
    /// `zwp_relative_pointer_v1` bound by the client owning `surface`.
    PointerRelativeMotion {
        surface: SurfaceKey,
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
        time_us: u64,
    },
    PointerButton {
        surface: SurfaceKey,
        /// Linux `BTN_*` code (`0x110` = left, `0x111` = right, `0x112` = middle).
        linux_button: u32,
        pressed: bool,
        time_ms: u32,
    },
    PointerAxis {
        surface: SurfaceKey,
        dx: f64,
        dy: f64,
        time_ms: u32,
    },
    /// Discrete mouse-wheel detents (`dx_steps`/`dy_steps`, positive down/right).
    PointerWheel {
        surface: SurfaceKey,
        dx_steps: f64,
        dy_steps: f64,
        time_ms: u32,
    },
    FrameDone {
        surface: SurfaceKey,
        time_ms: u32,
    },
    SetOutputSize {
        width: u32,
        height: u32,
        scale: i32,
    },
    /// Advertise a fractional output scale factor (updates `wp_fractional_scale_v1` and `wl_output.scale`).
    SetOutputScale {
        scale: f64,
    },
    /// Advertise the output refresh rate in millihertz (updates `wl_output.mode` and
    /// `wp_presentation_feedback.presented` `refresh_ns`; values `<= 0` are ignored).
    SetOutputRefresh {
        refresh_mhz: i32,
    },
    SetSelection {
        text: String,
    },
    /// Notify the compositor that the GPU has finished sampling a committed DMA-BUF `buffer_id`
    /// (`commit_id`), signalling its explicit-sync release point or emitting `wl_buffer.release`.
    BufferDone {
        surface: SurfaceKey,
        buffer_id: u32,
        commit_id: u64,
    },
    /// Dismiss an active `xdg_popup` (`xdg_popup.popup_done`).
    DismissPopup {
        surface: SurfaceKey,
    },
}

/// Handle to the background pure-Rust Wayland compositor thread.
///
/// Dropping it stops the server thread (joining it) and removes the socket and its lock file.
pub struct WaylandHost {
    socket_name: String,
    socket_path: PathBuf,
    #[cfg(target_os = "linux")]
    server: linux::host::ServerThread,
}

/// A socket name is one path component under the runtime directory.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "only the Linux server binds a socket")
)]
fn valid_socket_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

impl WaylandHost {
    /// Start the nested Wayland server thread and bind its display socket at
    /// `$XDG_RUNTIME_DIR/<socket_name>` (default `glyph-stage-<pid>`, mode `0o600`).
    ///
    /// `wake` runs on the server thread whenever new events are ready for
    /// [`WaylandHost::drain_events`].
    ///
    /// # Errors
    /// On non-Linux targets; when `XDG_RUNTIME_DIR` is unset; for a socket name that is not a
    /// single path component; when `advertise_dmabuf` is set without a [`DmabufConfig`]; or when
    /// the socket cannot be bound (another server holds its lock, for one).
    pub fn start(config: WaylandConfig, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, wake);
            Err("nested Wayland server is only available on Linux".to_owned())
        }
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|d| !d.is_empty())
                .ok_or_else(|| {
                    "XDG_RUNTIME_DIR is not set; cannot place the Wayland socket".to_owned()
                })?;
            Self::start_in(std::path::Path::new(&dir), config, wake)
        }
    }

    /// [`WaylandHost::start`] with an explicit socket directory instead of `XDG_RUNTIME_DIR`
    /// (tests and embedders that own their runtime directory).
    ///
    /// # Errors
    /// As [`WaylandHost::start`], less the `XDG_RUNTIME_DIR` lookup.
    #[cfg(target_os = "linux")]
    pub fn start_in(
        dir: &std::path::Path,
        config: WaylandConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        if config.advertise_dmabuf && config.dmabuf.is_none() {
            return Err(
                "advertise_dmabuf needs a DmabufConfig: zwp_linux_dmabuf_v1 is offered only with \
                 the host GPU's device and format/modifier table"
                    .to_owned(),
            );
        }
        let socket_name = config
            .socket_name
            .clone()
            .unwrap_or_else(|| format!("glyph-stage-{}", std::process::id()));
        if !valid_socket_name(&socket_name) {
            return Err(format!(
                "invalid Wayland socket name {socket_name:?}: must be one path component"
            ));
        }
        let server =
            linux::host::ServerThread::spawn(dir, &socket_name, &config, wake).map_err(|e| {
                format!(
                    "cannot start the Wayland server at {}: {e}",
                    dir.join(&socket_name).display()
                )
            })?;
        let socket_path = server.socket_path().clone();
        Ok(Self {
            socket_name,
            socket_path,
            server,
        })
    }

    /// Value to export as `WAYLAND_DISPLAY` for child apps.
    #[must_use]
    pub fn socket_name(&self) -> &str {
        &self.socket_name
    }

    /// Whether `zwp_linux_dmabuf_v1` is advertised (a [`DmabufConfig`] with a device and formats).
    #[must_use]
    pub fn dmabuf_enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.server.dmabuf().0;
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Whether `wp_linux_drm_syncobj_manager_v1` (explicit sync) is advertised.
    #[must_use]
    pub fn syncobj_enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.server.dmabuf().1;
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Full filesystem path to the bound Wayland socket.
    #[must_use]
    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Send one [`WaylandCommand`] to the server thread.
    pub fn send(&self, cmd: WaylandCommand) {
        #[cfg(target_os = "linux")]
        self.server.send(cmd);
        #[cfg(not(target_os = "linux"))]
        let _ = cmd;
    }

    /// Non-blockingly drain all pending [`WaylandEvent`]s.
    #[must_use]
    pub fn drain_events(&self) -> Vec<WaylandEvent> {
        #[cfg(target_os = "linux")]
        return self.server.drain();
        #[cfg(not(target_os = "linux"))]
        Vec::new()
    }
}
