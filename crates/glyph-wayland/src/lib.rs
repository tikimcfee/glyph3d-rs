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
//! Clients get `wl_shm` (ARGB8888 and XRGB8888) only: `zwp_linux_dmabuf_v1` is never advertised,
//! so GPU clients (Qt, GTK, Firefox, mpv, Alacritty) negotiate shared memory. Each committed
//! buffer is copied whole into a [`ShmFrame`] and released to the client at once.
//!
//! Adapted from Makepad's MIT-licensed `libs/wayland_server` and `libs/xkb_keymap` (`NOTICE`).

use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
pub mod xkb;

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

/// CPU-accessible pixel frame extracted from a committed `wl_shm` buffer.
#[derive(Clone, Debug)]
pub struct ShmFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: ShmFormat,
    pub data: Vec<u8>,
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
    /// Whether to advertise `zwp_linux_dmabuf_v1` (leave `false` when uploading via `wl_shm`
    /// so GPU clients negotiate `wl_shm` cleanly instead of submitting unimported DMA-BUFs).
    pub advertise_dmabuf: bool,
}

impl Default for WaylandConfig {
    fn default() -> Self {
        Self {
            socket_name: None,
            output_size: (1920, 1080),
            output_scale: 1,
            advertise_dmabuf: false,
        }
    }
}

/// Events delivered from the Wayland server thread to `glyph-host`.
#[derive(Clone, Debug)]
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
    CommitShm {
        surface: SurfaceKey,
        frame: ShmFrame,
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
    ClientDisconnected {
        client: ClientId,
    },
    SelectionChanged {
        text: String,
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
    SetSelection {
        text: String,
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
    /// single path component; when `advertise_dmabuf` is set (DMA-BUF import is not supported);
    /// or when the socket cannot be bound (another server holds its lock, for one).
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

    /// [`WaylandHost::start`] with an explicit socket directory (tests use a private one).
    #[cfg(target_os = "linux")]
    pub(crate) fn start_in(
        dir: &std::path::Path,
        config: WaylandConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        if config.advertise_dmabuf {
            return Err(
                "zwp_linux_dmabuf_v1 is not supported: glyph-wayland delivers wl_shm frames only \
                        (set advertise_dmabuf = false)"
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
