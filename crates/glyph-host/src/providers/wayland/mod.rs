//! Nested Linux Wayland surfaces: [`WaylandManager`] runs `glyph_wayland::WaylandHost`
//! and routes its events; each toplevel is a [`WaylandSurfaceProvider`] that turns committed
//! `wl_shm` buffers into [`PixelFrame`]s and DMA-BUFs into zero-copy [`GpuSurfaceHandle`]s, its
//! popups and subsurfaces into [`SurfaceOverlay`]s, and compositor messages into
//! [`WaylandCommand`]s.
//!
//! Each frame's `wp_viewport` state (logical size, source crop) and the toplevel's CSD window
//! geometry decide how its texture maps onto the window: [`WaylandSurfaceProvider`] reports the
//! texel crop through [`SurfaceProvider::texture_src_rect`] and `expect_px` at the texture's scale
//! through [`SurfaceProvider::external_texture`] (so a 2x HiDPI buffer fills its window), and gives
//! each overlay its logical size and crop. Pointer input goes to the topmost surface whose input
//! region holds the point: popups (and their subsurfaces), then the toplevel's subsurfaces above
//! it, the toplevel, and those below it ([`region_contains`]).
//!
//! Providers never hold the server handle: commands collect in an outbox that the app
//! flushes through [`WaylandManager::send`] once per event-loop turn (and before a closed
//! provider is dropped), so the provider stays a plain, testable value.

#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_compose::SurfaceOverlay;
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, GpuSurfaceHandle, MouseButton,
    PixelFormat, PixelFrame, SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
#[cfg(target_os = "linux")]
use glyph_wayland::DmabufFrame;
use glyph_wayland::{
    ClientId, DmabufConfig, InputRegionOp, ShmFormat, ShmFrame, SurfaceKey, ToplevelAction,
    WaylandCommand, WaylandConfig, WaylandEvent, WaylandHost,
};
use glyph_wm::{Rect2D, SizeConstraints, SurfaceId, WindowConfigure};

use super::pixels::{validate_frame, AckMode, PixelSurface};

mod codes;
mod frames;
mod input;
mod manager;
mod popups;

pub use codes::*;
pub use frames::*;
pub use manager::*;

/// What one toplevel texture holds and how it maps onto the surface.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameMeta {
    /// The committed buffer's size in px.
    buf: (u32, u32),
    /// The surface's logical size (`wp_viewport` destination or buffer / scale).
    logical: Option<(u32, u32)>,
    /// `wp_viewport` source crop in buffer px.
    src_crop: Option<(f64, f64, f64, f64)>,
    /// The texture is already this `wl_shm` buffer cropped (on the CPU, at scale 1) to the
    /// window geometry at this surface-local origin.
    cpu_crop: Option<(u32, u32)>,
}

impl FrameMeta {
    /// How the texture maps onto the content rect, with `geometry` the current window geometry
    /// (applied here unless the CPU already cropped to it).
    fn view(&self, geometry: Option<(i32, i32, u32, u32)>) -> ContentView {
        if self.buf.0 == 0 || self.buf.1 == 0 {
            return ContentView {
                src: None,
                scale: (1.0, 1.0),
                origin: (0.0, 0.0),
                logical: (0.0, 0.0),
            };
        }
        let (bw, bh) = (f64::from(self.buf.0), f64::from(self.buf.1));
        if let Some((ox, oy)) = self.cpu_crop {
            return ContentView {
                src: None,
                scale: (1.0, 1.0),
                origin: (f64::from(ox), f64::from(oy)),
                logical: (bw, bh),
            };
        }
        let (sx, sy, sw, sh) = clamp_crop(self.src_crop, bw, bh);
        let (lw, lh) = self
            .logical
            .filter(|l| l.0 > 0 && l.1 > 0)
            .map_or((sw, sh), |l| (f64::from(l.0), f64::from(l.1)));
        let k = (sw / lw.max(1.0), sh / lh.max(1.0));
        let (ox, oy, cw, ch) = geometry
            .map(|(gx, gy, gw, gh)| {
                let x0 = f64::from(gx).clamp(0.0, lw);
                let y0 = f64::from(gy).clamp(0.0, lh);
                let x1 = (f64::from(gx) + f64::from(gw)).clamp(0.0, lw);
                let y1 = (f64::from(gy) + f64::from(gh)).clamp(0.0, lh);
                (x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
            })
            .filter(|g| g.2 > 0.0 && g.3 > 0.0)
            .unwrap_or((0.0, 0.0, lw, lh));
        let rect = [sx + ox * k.0, sy + oy * k.1, cw * k.0, ch * k.1];
        let whole = rect == [0.0, 0.0, bw, bh];
        ContentView {
            src: (!whole).then(|| rect.map(|v| v as f32)),
            scale: k,
            origin: (ox, oy),
            logical: (lw, lh),
        }
    }

    /// Apply a buffer-less commit's viewport state (a CPU-cropped texture keeps its crop until
    /// the next frame).
    fn update(&mut self, logical: Option<(u32, u32)>, src_crop: Option<(f64, f64, f64, f64)>) {
        if self.cpu_crop.is_none() {
            self.logical = logical;
            self.src_crop = src_crop;
        }
    }
}

/// How the toplevel's shown texture maps onto its window's content rect.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ContentView {
    /// Texel crop shown (`None`: the whole texture).
    src: Option<[f32; 4]>,
    /// Texels per logical px.
    scale: (f64, f64),
    /// Surface-local logical position of the content rect's top-left.
    origin: (f64, f64),
    /// The surface's logical size.
    logical: (f64, f64),
}

/// A child surface's `wp_viewport` state as its frame carried it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct ChildView {
    logical: Option<(u32, u32)>,
    src_crop: Option<(f64, f64, f64, f64)>,
}

/// A parent's subsurfaces bottom to top with offsets (`None` marks the parent itself), as
/// [`WaylandEvent::SubsurfaceTree`] carries it.
pub type SubsurfaceStack = Vec<Option<(SurfaceKey, (i32, i32))>>;

/// What a popup or subsurface upload carries.
#[derive(Debug)]
pub enum ChildContent {
    /// A `wl_shm` frame to upload.
    Pixels(PixelFrame),
    /// A DMA-BUF to import zero-copy. Only Linux makes one; matching it stays portable.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "DMA-BUF children are Linux-only")
    )]
    Gpu(GpuSurfaceHandle),
}

/// One popup or subsurface frame for the app to upload or import into `StageCompositor`
/// texture `texture_id`, then report with [`WaylandSurfaceProvider::mark_child_presented`].
#[derive(Debug)]
pub struct ChildSurfaceUpload {
    pub texture_id: u64,
    pub surface_key: SurfaceKey,
    pub content: ChildContent,
}

/// Texture and buffer state of one popup or subsurface.
#[derive(Debug, Default)]
struct ChildSurface {
    texture_id: Option<u64>,
    size_px: (u32, u32),
    premultiplied: bool,
    presented: bool,
    pending: Option<(ChildContent, Option<DmabufRef>)>,
    /// Taken for upload, not yet reported presented.
    in_flight: Option<DmabufRef>,
    /// The DMA-BUF the texture shows (held until replaced, then retired for GPU-completion wait).
    displayed: Option<DmabufRef>,
    /// Viewport state of the pending, in-flight and shown frames.
    pending_view: ChildView,
    in_flight_view: ChildView,
    view: ChildView,
    /// The latest committed input region (surface-local logical px).
    input_region: Option<Vec<InputRegionOp>>,
}

impl ChildSurface {
    /// Logical size of the shown frame (the texture size without a viewport destination).
    fn logical(&self) -> (f64, f64) {
        self.view.logical.filter(|l| l.0 > 0 && l.1 > 0).map_or(
            (f64::from(self.size_px.0), f64::from(self.size_px.1)),
            |l| (f64::from(l.0), f64::from(l.1)),
        )
    }

    /// Texel crop of the shown frame (`None`: the whole texture).
    fn src_rect(&self) -> Option<[f32; 4]> {
        let (w, h) = (f64::from(self.size_px.0), f64::from(self.size_px.1));
        let r = clamp_crop(self.view.src_crop, w, h);
        (r != (0.0, 0.0, w, h)).then(|| [r.0, r.1, r.2, r.3].map(|v| v as f32))
    }

    /// Whether surface-local `(x, y)` takes pointer input (a child with no frame on screen takes
    /// none).
    fn accepts(&self, x: f64, y: f64) -> bool {
        let (w, h) = self.logical();
        self.presented && region_contains(self.input_region.as_deref(), w, h, x, y)
    }
}

/// An open `xdg_popup`: where it sits relative to its parent's window geometry.
#[derive(Debug, Clone, Copy)]
struct PopupState {
    parent: SurfaceKey,
    rect: (i32, i32, u32, u32),
    grab: bool,
    /// The popup's own `set_window_geometry` (its CSD shadow margin).
    geometry: Option<(i32, i32, u32, u32)>,
}

/// One nested Wayland toplevel presented as an [`ContentKind::ExternalTexture`] surface, with
/// its popups and subsurfaces as [`SurfaceOverlay`]s.
///
/// DMA-BUF buffer contract: every received DMA-BUF frame (the toplevel's and each child's) is
/// answered exactly once with [`WaylandCommand::BufferDone`]:
/// - Immediately via [`Self::take_commands`] if superseded before upload or if GPU import failed.
/// - Deferred via [`Self::take_retired_buffers`] (emitted by `StageApp` only after
///   `gpu.queue.on_submitted_work_done`) once a previously displayed buffer is replaced or closed,
///   so GPU reads never race client writes.
pub struct WaylandSurfaceProvider {
    surface_id: SurfaceId,
    key: SurfaceKey,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    outbox: Vec<WaylandCommand>,
    /// Previously displayed DMA-BUFs awaiting GPU work completion before sending `BufferDone`.
    retired_buffers: Vec<(SurfaceKey, u32, u64)>,
    epoch: Instant,
    last_configure: Option<WindowConfigure>,
    window_geometry: Option<(i32, i32, u32, u32)>,
    geo_origin: (f64, f64),
    /// [`FrameMeta`] of the toplevel's pending and in-flight `wl_shm` frame, pending and
    /// in-flight DMA-BUF, and the frame its texture shows.
    shm_pending_meta: Option<FrameMeta>,
    shm_in_flight_meta: Option<FrameMeta>,
    gpu_pending_meta: Option<FrameMeta>,
    gpu_in_flight_meta: Option<FrameMeta>,
    shown_meta: Option<FrameMeta>,
    /// The toplevel's latest committed input region.
    input_region: Option<Vec<InputRegionOp>>,
    frame_requested: bool,
    focused: bool,
    visible: bool,
    /// The surface (toplevel or popup) the pointer is on.
    pointer_target: Option<SurfaceKey>,
    /// The surface (toplevel or grabbing popup) holding keyboard focus.
    kb_target: Option<SurfaceKey>,
    /// Buttons whose press dismissed a popup: their release is swallowed too.
    swallowed_buttons: HashSet<u32>,
    /// Mouse buttons currently depressed inside this window (implicit Wayland pointer grab).
    buttons_down: HashSet<u32>,
    keys_down: HashSet<u32>,
    meta_dirty: bool,
    constraints_dirty: bool,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
    gpu_pending: Option<(GpuSurfaceHandle, DmabufRef)>,
    gpu_in_flight: Option<DmabufRef>,
    gpu_displayed: Option<DmabufRef>,
    dmabuf_frames_presented: u64,
    shm_frames_presented: u64,
    /// Subsurface stacks per parent (the toplevel, a popup or a subsurface).
    trees: HashMap<SurfaceKey, SubsurfaceStack>,
    children: HashMap<SurfaceKey, ChildSurface>,
    /// Open popups, oldest first (the last is topmost).
    popups: Vec<(SurfaceKey, PopupState)>,
    stale_textures: Vec<u64>,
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
            retired_buffers: Vec::new(),
            epoch,
            last_configure: None,
            window_geometry: None,
            geo_origin: (0.0, 0.0),
            shm_pending_meta: None,
            shm_in_flight_meta: None,
            gpu_pending_meta: None,
            gpu_in_flight_meta: None,
            shown_meta: None,
            input_region: None,
            frame_requested: false,
            focused: false,
            visible: true,
            pointer_target: None,
            kb_target: None,
            swallowed_buttons: HashSet::new(),
            buttons_down: HashSet::new(),
            keys_down: HashSet::new(),
            meta_dirty: false,
            constraints_dirty: false,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
            gpu_pending: None,
            gpu_in_flight: None,
            gpu_displayed: None,
            dmabuf_frames_presented: 0,
            shm_frames_presented: 0,
            trees: HashMap::new(),
            children: HashMap::new(),
            popups: Vec::new(),
            stale_textures: Vec::new(),
        }
    }

    #[must_use]
    pub fn client_id(&self) -> ClientId {
        self.key.client
    }

    #[must_use]
    pub fn pixels(&self) -> &PixelSurface {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// DMA-BUF frames of the toplevel reported presented (diagnostics and smokes).
    #[must_use]
    pub fn dmabuf_frames_presented(&self) -> u64 {
        self.dmabuf_frames_presented
    }

    /// `wl_shm` frames of the toplevel reported presented (diagnostics and stage metrics).
    #[must_use]
    pub fn shm_frames_presented(&self) -> u64 {
        self.shm_frames_presented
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

    /// Previously displayed DMA-BUF `(surface, buffer_id, commit_id)`s awaiting GPU completion
    /// (`queue.on_submitted_work_done`) before `WaylandCommand::BufferDone` is sent.
    pub fn take_retired_buffers(&mut self) -> Vec<(SurfaceKey, u32, u64)> {
        std::mem::take(&mut self.retired_buffers)
    }

    /// Queue `wl_surface.frame` completion after a rendered frame that drew this surface: the
    /// toplevel (whose subsurface tree the server completes with it) and every open popup.
    pub fn frame_done(&mut self, time_ms: u32) {
        if self.closed {
            return;
        }
        self.outbox.push(WaylandCommand::FrameDone {
            surface: self.key,
            time_ms,
        });
        for (k, _) in &self.popups {
            self.outbox.push(WaylandCommand::FrameDone {
                surface: *k,
                time_ms,
            });
        }
    }

    /// The toplevel is gone server-side: unregister on the next poll; the only commands still
    /// sent are the releases of held DMA-BUFs.
    pub fn mark_closed(&mut self) {
        if !self.closed {
            self.closed = true;
            self.release_all();
        }
    }

    /// Apply one event from the server for this toplevel or one of its popups or subsurfaces.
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
            } => self.set_limits(min_size, max_size),
            WaylandEvent::WindowGeometry {
                surface,
                x,
                y,
                width,
                height,
            } => self.window_geometry(surface, x, y, width, height),
            WaylandEvent::FrameRequested { .. } => {
                self.frame_requested = true;
            }
            WaylandEvent::AckConfigure { .. } => {}
            WaylandEvent::CommitShm { surface, frame } if surface != self.key => {
                self.child_shm(surface, frame);
            }
            WaylandEvent::CommitShm { frame, .. } => self.toplevel_shm(frame),
            #[cfg(target_os = "linux")]
            WaylandEvent::CommitDmabuf { surface, frame } => self.commit_dmabuf(surface, frame),
            #[cfg(not(target_os = "linux"))]
            WaylandEvent::CommitDmabuf { .. } => {}
            WaylandEvent::SurfaceState {
                surface,
                logical_size,
                src_crop,
                input_region,
            } => self.surface_state(surface, logical_size, src_crop, input_region),
            WaylandEvent::PopupNew {
                surface,
                parent,
                x,
                y,
                width,
                height,
                grab,
            } => self.popup_opened(
                surface,
                PopupState {
                    parent,
                    rect: (x, y, width, height),
                    grab,
                    geometry: None,
                },
            ),
            WaylandEvent::PopupMoved {
                surface,
                x,
                y,
                width,
                height,
            } => {
                if let Some((_, p)) = self.popups.iter_mut().find(|(k, _)| *k == surface) {
                    p.rect = (x, y, width, height);
                }
            }
            WaylandEvent::PopupClosed { surface } => self.popup_closed(surface),
            WaylandEvent::SubsurfaceTree { parent, stack } => self.tree_changed(parent, stack),
            WaylandEvent::Mapped { .. } => self.visible = true,
            WaylandEvent::Unmapped { .. } => self.visible = false,
            WaylandEvent::ToplevelClosed { .. } | WaylandEvent::ClientDisconnected { .. } => {
                self.mark_closed();
            }
            WaylandEvent::SelectionChanged { .. }
            | WaylandEvent::CursorShape { .. }
            | WaylandEvent::ToplevelRequest { .. }
            | WaylandEvent::ClientConnected { .. }
            | WaylandEvent::ClientError { .. } => {}
        }
    }

    /// Size limits from `xdg_toplevel.set_min_size`/`set_max_size` (0: none).
    fn set_limits(&mut self, min_size: (u32, u32), max_size: (u32, u32)) {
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

    /// The toplevel's or a popup's window geometry within its buffer.
    fn window_geometry(&mut self, surface: SurfaceKey, x: i32, y: i32, width: u32, height: u32) {
        if surface == self.key {
            self.window_geometry = Some((x, y, width, height));
            self.geo_origin = (f64::from(x.max(0)), f64::from(y.max(0)));
        } else if let Some((_, p)) = self.popups.iter_mut().find(|(k, _)| *k == surface) {
            p.geometry = Some((x, y, width, height));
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

    /// Re-emit the last compositor configure (per `xdg-shell`, client state requests such as
    /// `set_maximized` or `set_fullscreen` always expect a configure reply even on no-op).
    pub fn resend_last_configure(&mut self) {
        if self.closed {
            return;
        }
        if let Some(cfg) = self.last_configure {
            self.send_configure(&cfg);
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
                    let surface = self
                        .popups
                        .iter()
                        .rev()
                        .find(|(_, p)| p.grab)
                        .map_or(self.key, |(k, _)| *k);
                    self.kb_target = Some(surface);
                    self.outbox.push(WaylandCommand::KeyboardFocus {
                        surface: Some(surface),
                    });
                } else {
                    self.keyboard_left();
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
                    self.keyboard_left();
                } else {
                    self.dismiss_grab();
                }
                self.outbox
                    .push(WaylandCommand::CloseToplevel { surface: self.key });
                self.closed = true;
                self.unregister_emitted = true;
                self.release_all();
            }
        }
    }

    /// With a crop or a scale (HiDPI buffer, `wp_viewport`), `expect_px` counts texels at the
    /// texture's scale: the configured logical size times texels per logical px, or the crop's
    /// own size before any configure.
    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        let mut desc = self.pixels.external_texture()?;
        let Some(v) = self.shown_view() else {
            return Some(desc);
        };
        if v.src.is_none() && v.scale == (1.0, 1.0) {
            return Some(desc);
        }
        let c = self.pixels.expect_px();
        let (cw, ch) = if c.0 > 0 && c.1 > 0 {
            (f64::from(c.0), f64::from(c.1))
        } else {
            let src = v
                .src
                .map_or((f64::from(desc.width), f64::from(desc.height)), |r| {
                    (f64::from(r[2]), f64::from(r[3]))
                });
            (src.0 / v.scale.0, src.1 / v.scale.1)
        };
        let px = |l: f64, k: f64| (l * k).round().clamp(1.0, f64::from(u32::MAX)) as u32;
        desc.expect_px = (px(cw, v.scale.0), px(ch, v.scale.1));
        Some(desc)
    }

    fn texture_src_rect(&self) -> Option<[f32; 4]> {
        self.pixels.external_texture()?;
        self.shown_view()?.src
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        let frame = self.pixels.take_frame()?;
        self.shm_in_flight_meta = self.shm_pending_meta.take();
        Some(frame)
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        let (handle, token) = self.gpu_pending.take()?;
        self.gpu_in_flight_meta = self.gpu_pending_meta.take();
        if let Some(prev) = self.gpu_in_flight.replace(token) {
            // Taken before but never reported presented: it was never sampled on screen.
            self.buffer_done_immediate(self.key, prev);
        }
        Some(handle)
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::Modifiers;
    use glyph_wm::{ConfigureSerial, WindowStateFlags};

    use super::*;

    /// Environment every nested Wayland child gets, so toolkits pick the nested display.
    pub(crate) fn wayland_child_env(wayland_display: &str) -> BTreeMap<String, String> {
        wayland_child_env_with_runtime(wayland_display, None)
    }

    /// Like [`wayland_child_env`], also exporting `XDG_RUNTIME_DIR` when `runtime_dir` is known.
    pub(crate) fn wayland_child_env_with_runtime(
        wayland_display: &str,
        runtime_dir: Option<&Path>,
    ) -> BTreeMap<String, String> {
        crate::providers::terminal::nested_wayland_terminal_env(wayland_display, runtime_dir)
            .into_iter()
            .filter_map(|(k, v)| v.map(|val| (k, val)))
            .collect()
    }

    impl WaylandManager {
        /// Start the nested server unless `requested_display` is `Some("none")`, `wl_shm` only.
        /// Never fails: an unavailable server is logged and the manager stays disabled.
        pub(crate) fn start(
            requested_display: Option<&str>,
            output_size: (u32, u32),
            wake: Arc<dyn Fn() + Send + Sync>,
        ) -> Self {
            Self::start_with_dmabuf(requested_display, output_size, None, wake)
        }

        pub(crate) fn surface_count(&self) -> usize {
            self.surfaces.len()
        }
    }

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
                repeat: false,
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
            logical_size: None,
            src_crop: None,
            input_region: None,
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
            logical_size: None,
            src_crop: None,
            input_region: None,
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
            logical_size: None,
            src_crop: None,
            input_region: None,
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
                logical_size: None,
                src_crop: None,
                input_region: None,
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
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::Scroll {
                dx: 0.0,
                dy: 1.0,
                x: 5.0,
                y: 6.0,
                mods: Modifiers::default(),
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
        match m.route(WaylandEvent::ClientConnected {
            client: ClientId(7),
            pid: Some(4242),
        }) {
            WaylandRoute::ClientConnected { client, pid } => {
                assert_eq!(client, ClientId(7));
                assert_eq!(pid, Some(4242));
            }
            other => panic!("expected ClientConnected, got {other:?}"),
        }
        match m.route(WaylandEvent::ClientError {
            client: ClientId(7),
            pid: Some(4242),
            reason: "protocol error 0".to_owned(),
        }) {
            WaylandRoute::ClientError {
                client,
                pid,
                reason,
            } => {
                assert_eq!(client, ClientId(7));
                assert_eq!(pid, Some(4242));
                assert_eq!(reason, "protocol error 0");
            }
            other => panic!("expected ClientError, got {other:?}"),
        }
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
    fn child_env_sets_wayland_toolkit_vars() {
        let env = wayland_child_env("glyph-stage-7");
        assert_eq!(env["WAYLAND_DISPLAY"], "glyph-stage-7");
        assert_eq!(env["QT_QPA_PLATFORM"], "wayland");
        assert_eq!(env["GDK_BACKEND"], "wayland");
        assert_eq!(env["MOZ_ENABLE_WAYLAND"], "1");
        assert_eq!(env["SDL_VIDEODRIVER"], "wayland");
        assert_eq!(env["WINIT_UNIX_BACKEND"], "wayland");
        assert_eq!(env["XDG_SESSION_TYPE"], "wayland");
        assert_eq!(env["NIXOS_OZONE_WL"], "1");
        assert_eq!(env["ELECTRON_OZONE_PLATFORM_HINT"], "wayland");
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
                logical_size: None,
                src_crop: None,
                input_region: None,
            },
        });
        let frame = p.take_pixel_frame().expect("cropped frame");
        assert_eq!((frame.width, frame.height, frame.stride), (2, 2, 8));
        assert_eq!(frame.data, [9, 8, 7, 255].repeat(4));

        // Pointer at (5, 6) inside the logical window maps to (6, 7) in buffer space.
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(40),
            event: SurfaceInput::PointerMotion {
                x: 5.0,
                y: 6.0,
                mods: Modifiers::default(),
            },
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

#[cfg(test)]
mod m3_tests {
    use glyph_port::Modifiers;
    #[cfg(target_os = "linux")]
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
            "mpv".to_owned(),
            "mpv".to_owned(),
            Instant::now(),
        )
    }

    fn shm(width: u32, height: u32) -> ShmFrame {
        ShmFrame {
            width,
            height,
            stride: width * 4,
            format: ShmFormat::Argb8888,
            data: vec![0x80; (width * height * 4) as usize],
            logical_size: None,
            src_crop: None,
            input_region: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn dmabuf(buffer_id: u32, width: u32, height: u32) -> DmabufFrame {
        DmabufFrame {
            buffer_id,
            commit_id: u64::from(buffer_id) + 100,
            width,
            height,
            drm_format: glyph_port::DRM_FORMAT_XRGB8888,
            modifier: 0,
            stride: width * 4,
            offset: 0,
            fd: std::fs::File::open("/dev/null").expect("/dev/null").into(),
            acquire_fence: None,
            premultiplied: false,
            logical_size: None,
            src_crop: None,
            input_region: None,
        }
    }

    #[cfg(target_os = "linux")]
    fn done(cmds: &[WaylandCommand]) -> Vec<(u32, u32)> {
        cmds.iter()
            .filter_map(|c| match c {
                WaylandCommand::BufferDone {
                    surface, buffer_id, ..
                } => Some((surface.object_id, *buffer_id)),
                _ => None,
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn retired(bufs: &[(SurfaceKey, u32, u64)]) -> Vec<(u32, u32)> {
        bufs.iter().map(|(s, bid, _)| (s.object_id, *bid)).collect()
    }

    fn input(event: SurfaceInput) -> CompositorMessage {
        CompositorMessage::Input {
            surface: SurfaceId(40),
            event,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_take_present_and_buffer_done_lifecycle() {
        let mut p = provider();
        let _ = p.poll(0.0);
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(40),
            configure: WindowConfigure {
                serial: ConfigureSerial(5),
                width: 64.0,
                height: 32.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        let _ = p.take_commands();
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(11, 64, 32),
        });
        let msgs = p.poll(0.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(5)),
                committed_size: (64.0, 32.0),
                ..
            }
        )));
        assert!(p.take_pixel_frame().is_none());
        let h = p.take_gpu_surface().expect("dmabuf pending");
        assert_eq!(h.size_px(), (64, 32));
        assert!(p.take_gpu_surface().is_none());
        assert!(p.external_texture().is_none(), "nothing presented yet");
        p.mark_gpu_presented(64, 32, false);
        assert_eq!(p.dmabuf_frames_presented(), 1);
        let desc = p.external_texture().expect("presented");
        assert_eq!(
            (desc.texture_id, desc.width, desc.height, desc.premultiplied),
            (900, 64, 32, false)
        );
        assert!(
            done(&p.take_commands()).is_empty(),
            "the shown buffer is held"
        );

        // Two frames before the next take: the superseded one goes back at once.
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(12, 64, 32),
        });
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(13, 64, 32),
        });
        assert_eq!(done(&p.take_commands()), [(3, 12)]);
        assert!(p.take_gpu_surface().is_some());
        assert!(
            done(&p.take_commands()).is_empty(),
            "11 stays until 13 is shown"
        );
        p.mark_gpu_presented(64, 32, false);
        // Replaced displayed buffer goes to `retired_buffers` (waits for GPU completion), NOT immediate outbox!
        assert!(
            done(&p.take_commands()).is_empty(),
            "displayed buffer must wait for GPU submit completion"
        );
        assert_eq!(retired(&p.take_retired_buffers()), [(3, 11)]);
        assert_eq!(p.dmabuf_frames_presented(), 2);

        // A taken frame never reported presented is released immediately by the next take.
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(14, 64, 32),
        });
        let _ = p.take_gpu_surface();
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(15, 64, 32),
        });
        let _ = p.take_gpu_surface();
        assert_eq!(done(&p.take_commands()), [(3, 14)]);

        // Close: unsampled in-flight (15) releases immediately; displayed (13) retires for GPU wait.
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(40),
        });
        let cmds = p.take_commands();
        assert_eq!(done(&cmds), [(3, 15)]);
        assert_eq!(retired(&p.take_retired_buffers()), [(3, 13)]);
        assert!(cmds
            .iter()
            .any(|c| matches!(c, WaylandCommand::CloseToplevel { .. })));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_failed_import_releases_immediately_and_cancels_commit() {
        let mut p = provider();
        let _ = p.poll(0.0);
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(40),
            configure: WindowConfigure {
                serial: ConfigureSerial(9),
                width: 64.0,
                height: 32.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        let _ = p.take_commands();
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(21, 64, 32),
        });
        assert!(p.take_gpu_surface().is_some());
        p.mark_gpu_import_failed();
        assert_eq!(done(&p.take_commands()), [(3, 21)]);
        assert!(
            p.poll(0.0)
                .into_iter()
                .all(|m| !matches!(m, SurfaceMessage::Commit { .. })),
            "failed GPU import must not emit Commit or consume AckConfigure"
        );
        // Next valid SHM frame still acknowledges ConfigureSerial(9) with a monotonic serial.
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(3),
            frame: shm(64, 32),
        });
        let msgs = p.poll(0.0);
        let s1 = msgs
            .iter()
            .find_map(|m| match m {
                SurfaceMessage::Commit {
                    serial,
                    ack_configure: Some(ConfigureSerial(9)),
                    ..
                } => Some(*serial),
                _ => None,
            })
            .expect("SHM commit carries preserved ack");
        // Switching back to DMA-BUF advances the same monotonic serial (never regresses).
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: dmabuf(22, 64, 32),
        });
        let _ = p.take_gpu_surface();
        p.mark_gpu_presented(64, 32, false);
        let s2 = p
            .poll(0.0)
            .iter()
            .find_map(|m| match m {
                SurfaceMessage::Commit { serial, .. } => Some(*serial),
                _ => None,
            })
            .expect("DMA-BUF commit");
        assert!(
            s2 > s1,
            "commit serial must stay monotonic across SHM<->DMA-BUF"
        );
    }

    #[test]
    fn manager_routes_popups_and_subsurfaces_to_their_toplevel() {
        let mut m = WaylandManager::disabled();
        assert!(!m.dmabuf_enabled());
        m.bind(key(3), SurfaceId(40));
        let to_40 = |r: WaylandRoute| matches!(r, WaylandRoute::Surface(SurfaceId(40), _));
        assert!(to_40(m.route(WaylandEvent::PopupNew {
            surface: key(7),
            parent: key(3),
            x: 1,
            y: 2,
            width: 3,
            height: 4,
            grab: true,
        })));
        // A nested popup and a subsurface of the popup resolve to the same toplevel.
        assert!(to_40(m.route(WaylandEvent::PopupNew {
            surface: key(8),
            parent: key(7),
            x: 0,
            y: 0,
            width: 3,
            height: 4,
            grab: true,
        })));
        assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
            parent: key(7),
            stack: vec![None, Some((key(9), (1, 2)))],
        })));
        for k in [7, 8, 9] {
            assert!(to_40(m.route(WaylandEvent::CommitShm {
                surface: key(k),
                frame: shm(2, 2),
            })));
            assert!(to_40(
                m.route(WaylandEvent::FrameRequested { surface: key(k) })
            ));
        }
        assert!(to_40(m.route(WaylandEvent::PopupMoved {
            surface: key(7),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        })));
        assert_eq!(m.root_of(key(9)), key(3));
        // Closing the popup forgets it and its subsurfaces.
        assert!(to_40(
            m.route(WaylandEvent::PopupClosed { surface: key(7) })
        ));
        assert!(matches!(
            m.route(WaylandEvent::CommitShm {
                surface: key(9),
                frame: shm(2, 2),
            }),
            WaylandRoute::Ignore
        ));
        // A tree that drops a subsurface forgets it.
        assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![Some((key(5), (0, 0))), None],
        })));
        assert_eq!(m.root_of(key(5)), key(3));
        assert!(to_40(m.route(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None],
        })));
        assert_eq!(m.root_of(key(5)), key(5));
        assert!(matches!(
            m.route(WaylandEvent::SelectionChanged {
                text: "hi".to_owned()
            }),
            WaylandRoute::SelectionChanged(t) if t == "hi"
        ));
        assert!(matches!(
            m.route(WaylandEvent::CursorShape {
                client: ClientId(1),
                shape: 4
            }),
            WaylandRoute::CursorShape(ClientId(1), 4)
        ));
        // The toplevel's close forgets its remaining children.
        assert!(to_40(m.route(WaylandEvent::PopupNew {
            surface: key(20),
            parent: key(3),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            grab: false,
        })));
        // A second toplevel with a subsurface: its tree survives the first one's close.
        m.bind(key(50), SurfaceId(41));
        assert!(matches!(
            m.route(WaylandEvent::SubsurfaceTree {
                parent: key(50),
                stack: vec![None, Some((key(51), (0, 0)))],
            }),
            WaylandRoute::Surface(SurfaceId(41), _)
        ));
        assert!(matches!(
            m.route(WaylandEvent::ToplevelClosed { surface: key(3) }),
            WaylandRoute::Closed(ref s) if s == &[SurfaceId(40)]
        ));
        assert_eq!(m.root_of(key(20)), key(20));
        assert_eq!(m.root_of(key(51)), key(50));
        // Its next tree drops the subsurface: forgotten (needs the surviving record).
        let _ = m.route(WaylandEvent::SubsurfaceTree {
            parent: key(50),
            stack: vec![None],
        });
        assert_eq!(m.root_of(key(51)), key(51));
    }

    /// Two subsurfaces (one below, one above), a grabbing popup with a CSD shadow, all uploaded.
    fn dressed_provider() -> (WaylandSurfaceProvider, Vec<ChildSurfaceUpload>) {
        let mut p = provider();
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(40),
            focused: true,
        });
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(3),
            x: 10,
            y: 20,
            width: 800,
            height: 600,
        });
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![Some((key(5), (0, 0))), None, Some((key(6), (30, 40)))],
        });
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(5),
            frame: shm(820, 640),
        });
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(6),
            frame: shm(16, 8),
        });
        p.handle_wayland_event(WaylandEvent::PopupNew {
            surface: key(7),
            parent: key(3),
            x: 100,
            y: 50,
            width: 40,
            height: 20,
            grab: true,
        });
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(7),
            x: 4,
            y: 4,
            width: 40,
            height: 20,
        });
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(7),
            frame: shm(48, 28),
        });
        let mut next = 2000;
        let uploads = p.take_child_uploads(&mut || {
            next += 1;
            next
        });
        for u in &uploads {
            let ChildContent::Pixels(f) = &u.content else {
                panic!("pixels expected");
            };
            p.mark_child_presented(u.surface_key, f.width, f.height, f.premultiplied);
        }
        (p, uploads)
    }

    #[test]
    fn overlays_stack_subsurfaces_around_the_toplevel_and_popups_above() {
        let (p, uploads) = dressed_provider();
        let ids: Vec<(u32, u64)> = uploads
            .iter()
            .map(|u| (u.surface_key.object_id, u.texture_id))
            .collect();
        assert_eq!(ids.len(), 3);
        let tex = |k: u32| ids.iter().find(|(o, _)| *o == k).unwrap().1;
        let ov = p.overlays();
        type Row = (u64, (f32, f32), (u32, u32), bool, i32);
        let got: Vec<Row> = ov
            .iter()
            .map(|o| {
                (
                    o.texture_id,
                    o.offset,
                    o.size_px,
                    o.clipped_to_parent,
                    o.z_order,
                )
            })
            .collect();
        // The SHM toplevel is cropped to its geometry at (10, 20): subsurface offsets shift by it.
        // The popup sits at (100, 50) from the window geometry, minus its own 4px shadow.
        assert_eq!(
            got,
            [
                (tex(5), (-10.0, -20.0), (820, 640), true, -1),
                (tex(6), (20.0, 20.0), (16, 8), true, 1),
                (tex(7), (96.0, 46.0), (48, 28), false, 1000),
            ]
        );
    }

    #[test]
    fn popup_pointer_hits_and_outside_click_dismisses() {
        let (mut p, uploads) = dressed_provider();
        let cmds = p.take_commands();
        assert!(
            cmds.iter().any(
                |c| matches!(c, WaylandCommand::KeyboardFocus { surface: Some(k) } if *k == key(7))
            ),
            "a grabbing popup takes the keyboard: {cmds:?}"
        );
        // Inside the popup (its geometry spans 100..140 x 50..70): popup-local coordinates.
        p.handle_message(input(SurfaceInput::PointerMotion {
            x: 110.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 110.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        let cmds = p.take_commands();
        assert!(
            matches!(
                cmds[0],
                WaylandCommand::PointerEnter { surface, x, y } if surface == key(7) && (x, y) == (14.0, 14.0)
            ),
            "{cmds:?}"
        );
        assert!(cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerButton { surface, pressed: true, .. } if *surface == key(7)
        )));
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 110.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        let _ = p.take_commands();
        // Animated menus keep getting frame callbacks.
        p.frame_done(7);
        let cmds = p.take_commands();
        assert!(cmds
            .iter()
            .any(|c| matches!(c, WaylandCommand::FrameDone { surface, .. } if *surface == key(7))));
        assert!(cmds
            .iter()
            .any(|c| matches!(c, WaylandCommand::FrameDone { surface, .. } if *surface == key(3))));

        // A press outside dismisses the grab and reaches nobody; so does its release.
        for pressed in [true, false] {
            p.handle_message(input(SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed,
                x: 500.0,
                y: 500.0,
                mods: Modifiers::default(),
            }));
        }
        let cmds = p.take_commands();
        assert!(
            matches!(cmds.as_slice(), [WaylandCommand::DismissPopup { surface }] if *surface == key(7)),
            "{cmds:?}"
        );

        // The server confirms: keyboard back to the toplevel, its texture is stale, and the
        // pointer re-enters the toplevel (CSD crop offset added back).
        p.handle_wayland_event(WaylandEvent::PopupClosed { surface: key(7) });
        let cmds = p.take_commands();
        assert!(cmds.iter().any(
            |c| matches!(c, WaylandCommand::KeyboardFocus { surface: Some(k) } if *k == key(3))
        ));
        let popup_tex = uploads
            .iter()
            .find(|u| u.surface_key == key(7))
            .unwrap()
            .texture_id;
        assert_eq!(p.stale_child_texture_ids(), [popup_tex]);
        assert_eq!(p.overlays().len(), 2);
        p.handle_message(input(SurfaceInput::PointerMotion {
            x: 110.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        let cmds = p.take_commands();
        assert!(
            matches!(
                cmds[0],
                WaylandCommand::PointerEnter { surface, x, y } if surface == key(3) && (x, y) == (120.0, 80.0)
            ),
            "{cmds:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_dmabuf_frames_are_held_until_replaced_on_screen() {
        let mut p = provider();
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None, Some((key(6), (0, 0)))],
        });
        let mut alloc = || 77;
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(6),
            frame: dmabuf(31, 8, 8),
        });
        let up = p.take_child_uploads(&mut alloc);
        assert!(matches!(
            up.as_slice(),
            [ChildSurfaceUpload {
                texture_id: 77,
                content: ChildContent::Gpu(_),
                ..
            }]
        ));
        p.mark_child_presented(key(6), 8, 8, false);
        // Superseded before upload: released at once.
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(6),
            frame: dmabuf(32, 8, 8),
        });
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(6),
            frame: dmabuf(33, 8, 8),
        });
        assert_eq!(done(&p.take_commands()), [(6, 32)]);
        let _ = p.take_child_uploads(&mut alloc);
        assert!(done(&p.take_commands()).is_empty());
        p.mark_child_presented(key(6), 8, 8, false);
        assert!(done(&p.take_commands()).is_empty());
        assert_eq!(retired(&p.take_retired_buffers()), [(6, 31)]);
        // The subsurface leaves the tree: its shown buffer retires for GPU completion, its texture is stale.
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None],
        });
        assert!(done(&p.take_commands()).is_empty());
        assert_eq!(retired(&p.take_retired_buffers()), [(6, 33)]);
        assert_eq!(p.stale_child_texture_ids(), [77]);
    }

    #[test]
    fn deep_subsurface_teardown_and_nested_popup_cascade_clean_all_textures() {
        let mut p = provider();
        // Depth-3 subsurface chain: 3 -> 10 -> 11 -> 12.
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None, Some((key(10), (0, 0)))],
        });
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(10),
            stack: vec![None, Some((key(11), (0, 0)))],
        });
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(11),
            stack: vec![None, Some((key(12), (0, 0)))],
        });
        for id in [10, 11, 12] {
            p.handle_wayland_event(WaylandEvent::CommitShm {
                surface: key(id),
                frame: shm(8, 8),
            });
        }
        let mut next_tex = 500u64;
        for u in p.take_child_uploads(&mut || {
            next_tex += 1;
            next_tex
        }) {
            p.mark_child_presented(u.surface_key, 8, 8, false);
        }
        // Detaching root child 10 must BFS-reclaim 10, 11, AND depth-3 child 12!
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None],
        });
        let mut stale = p.stale_child_texture_ids();
        stale.sort_unstable();
        assert_eq!(stale, [501, 502, 503]);

        // Nested popup chain: 3 -> popup 20 -> child popup 21.
        p.handle_wayland_event(WaylandEvent::PopupNew {
            surface: key(20),
            parent: key(3),
            x: 10,
            y: 10,
            width: 50,
            height: 50,
            grab: true,
        });
        p.handle_wayland_event(WaylandEvent::PopupNew {
            surface: key(21),
            parent: key(20),
            x: 5,
            y: 5,
            width: 30,
            height: 30,
            grab: true,
        });
        assert_eq!(p.popup_overlay_rects().len(), 2);
        // Closing parent popup 20 must cascade-remove child popup 21 too.
        p.handle_wayland_event(WaylandEvent::PopupClosed { surface: key(20) });
        assert!(p.popup_overlay_rects().is_empty());
    }

    #[test]
    fn cursor_shapes_and_mpv_argv() {
        use winit::window::CursorIcon;
        assert_eq!(wayland_cursor_shape_to_winit(1), CursorIcon::Default);
        assert_eq!(wayland_cursor_shape_to_winit(4), CursorIcon::Pointer);
        assert_eq!(wayland_cursor_shape_to_winit(9), CursorIcon::Text);
        assert_eq!(wayland_cursor_shape_to_winit(29), CursorIcon::NwseResize);
        assert_eq!(wayland_cursor_shape_to_winit(34), CursorIcon::ZoomOut);
        assert_eq!(wayland_cursor_shape_to_winit(0), CursorIcon::Default);
        assert_eq!(wayland_cursor_shape_to_winit(35), CursorIcon::Default);
        // Every protocol shape but `default` maps to a distinct icon.
        let mut icons: Vec<CursorIcon> = (2..=34).map(wayland_cursor_shape_to_winit).collect();
        icons.sort_by_key(|i| format!("{i:?}"));
        icons.dedup();
        assert_eq!(icons.len(), 33);
        assert!(!icons.contains(&CursorIcon::Default));
        assert_eq!(
            mpv_launch_argv(true),
            ["mpv", "--player-operation-mode=pseudo-gui", "--vo=gpu"]
        );
        assert_eq!(
            mpv_launch_argv(false),
            ["mpv", "--player-operation-mode=pseudo-gui", "--vo=wlshm"]
        );
    }
}

#[cfg(test)]
mod m4_tests {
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
            "app".to_owned(),
            "app".to_owned(),
            Instant::now(),
        )
    }

    fn configure(p: &mut WaylandSurfaceProvider, width: f32, height: f32) {
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(40),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width,
                height,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
    }

    fn shm(width: u32, height: u32) -> ShmFrame {
        ShmFrame {
            width,
            height,
            stride: width * 4,
            format: ShmFormat::Argb8888,
            data: vec![0x80; (width * height * 4) as usize],
            logical_size: None,
            src_crop: None,
            input_region: None,
        }
    }

    fn op(x: i32, y: i32, width: i32, height: i32, add: bool) -> InputRegionOp {
        InputRegionOp {
            x,
            y,
            width,
            height,
            add,
        }
    }

    /// Commits `frame` on the toplevel and presents it the way the app does.
    fn present_shm(p: &mut WaylandSurfaceProvider, frame: ShmFrame) -> PixelFrame {
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(3),
            frame,
        });
        let pf = p.take_pixel_frame().expect("frame");
        p.mark_shm_presented(&pf);
        pf
    }

    /// Commits `frame` on child `k` and presents every pending child upload.
    fn present_child(p: &mut WaylandSurfaceProvider, k: u32, frame: ShmFrame) {
        p.handle_wayland_event(WaylandEvent::CommitShm {
            surface: key(k),
            frame,
        });
        let mut next = 5000;
        for u in p.take_child_uploads(&mut || {
            next += 1;
            next
        }) {
            let ChildContent::Pixels(f) = &u.content else {
                panic!("pixels expected");
            };
            p.mark_child_presented(u.surface_key, f.width, f.height, f.premultiplied);
        }
    }

    fn input(event: SurfaceInput) -> CompositorMessage {
        CompositorMessage::Input {
            surface: SurfaceId(40),
            event,
        }
    }

    fn motion(p: &mut WaylandSurfaceProvider, x: f32, y: f32) -> Vec<WaylandCommand> {
        p.take_commands();
        p.handle_message(input(SurfaceInput::PointerMotion {
            x,
            y,
            mods: Modifiers::default(),
        }));
        p.take_commands()
    }

    /// `(enter or motion surface object id, x, y)` and any leave, in order, as plain tuples.
    fn pointer(cmds: &[WaylandCommand]) -> Vec<(&'static str, u32, f64, f64)> {
        cmds.iter()
            .filter_map(|c| match c {
                WaylandCommand::PointerEnter { surface, x, y } => {
                    Some(("enter", surface.object_id, *x, *y))
                }
                WaylandCommand::PointerMotion { surface, x, y, .. } => {
                    Some(("motion", surface.object_id, *x, *y))
                }
                WaylandCommand::PointerLeave { surface } => {
                    Some(("leave", surface.object_id, 0.0, 0.0))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn region_contains_applies_ops_in_order_inside_the_surface() {
        let (w, h) = (100.0, 50.0);
        assert!(region_contains(None, w, h, 0.0, 0.0));
        assert!(region_contains(None, w, h, 99.5, 49.5));
        assert!(!region_contains(None, w, h, 100.0, 10.0));
        assert!(!region_contains(None, w, h, -0.5, 10.0));
        assert!(!region_contains(None, w, h, f64::NAN, 10.0));
        // Empty region: click-through.
        assert!(!region_contains(Some(&[]), w, h, 10.0, 10.0));
        // Add the whole surface, punch a hole, re-add a dot inside the hole.
        let ops = [
            op(0, 0, 100, 50, true),
            op(10, 10, 20, 20, false),
            op(15, 15, 2, 2, true),
        ];
        assert!(region_contains(Some(&ops), w, h, 5.0, 5.0));
        assert!(!region_contains(Some(&ops), w, h, 12.0, 12.0));
        assert!(region_contains(Some(&ops), w, h, 16.0, 16.0));
        // A region larger than the surface is still clipped to it.
        let big = [op(-50, -50, 500, 500, true)];
        assert!(!region_contains(Some(&big), w, h, 120.0, 10.0));
    }

    #[test]
    fn hidpi_shm_buffer_fills_its_logical_window() {
        let mut p = provider();
        configure(&mut p, 800.0, 600.0);
        let mut f = shm(1600, 1200);
        f.logical_size = Some((800, 600));
        let pf = present_shm(&mut p, f);
        // Uploaded whole (no CPU crop at scale 2), shown at 2 texels per logical px.
        assert_eq!((pf.width, pf.height), (1600, 1200));
        let desc = p.external_texture().unwrap();
        assert_eq!((desc.width, desc.height), (1600, 1200));
        assert_eq!(desc.expect_px, (1600, 1200));
        assert_eq!(p.texture_src_rect(), None);
        assert_eq!(p.shm_frames_presented(), 1);

        // A plain scale-1 frame goes back to 1:1.
        present_shm(&mut p, shm(800, 600));
        assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
        assert_eq!(p.texture_src_rect(), None);
        assert_eq!(p.shm_frames_presented(), 2);
    }

    #[test]
    fn viewport_crop_and_csd_geometry_compose_into_one_src_rect() {
        let mut p = provider();
        configure(&mut p, 800.0, 600.0);
        // A 2x buffer with a 20 px (logical) CSD shadow on every side.
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(3),
            x: 20,
            y: 20,
            width: 800,
            height: 600,
        });
        let mut f = shm(1680, 1280);
        f.logical_size = Some((840, 640));
        present_shm(&mut p, f);
        assert_eq!(p.texture_src_rect(), Some([40.0, 40.0, 1600.0, 1200.0]));
        assert_eq!(p.external_texture().unwrap().expect_px, (1600, 1200));
        // The pointer maps through the geometry origin into surface-local logical px.
        let cmds = motion(&mut p, 5.0, 6.0);
        assert_eq!(pointer(&cmds), [("enter", 3, 25.0, 26.0)]);

        // A viewport crop (buffer px) shown at a logical destination, inside the geometry.
        let mut f = shm(1000, 1000);
        f.logical_size = Some((840, 640));
        f.src_crop = Some((100.0, 50.0, 420.0, 320.0));
        present_shm(&mut p, f);
        // 0.5 texels per logical px: the geometry (20, 20, 800x600) is (10, 10, 400x300) texels
        // into the crop.
        assert_eq!(p.texture_src_rect(), Some([110.0, 60.0, 400.0, 300.0]));
        assert_eq!(p.external_texture().unwrap().expect_px, (400, 300));

        // A scale-1 frame with no crop: the CPU crops the geometry, as before.
        let pf = present_shm(&mut p, shm(840, 640));
        assert_eq!((pf.width, pf.height), (800, 600));
        assert_eq!(p.texture_src_rect(), None);
        assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
        let cmds = motion(&mut p, 5.0, 6.0);
        assert_eq!(pointer(&cmds), [("motion", 3, 25.0, 26.0)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_toplevel_crops_csd_geometry_on_the_gpu() {
        let mut p = provider();
        configure(&mut p, 800.0, 600.0);
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(3),
            x: 20,
            y: 10,
            width: 800,
            height: 600,
        });
        p.handle_wayland_event(WaylandEvent::CommitDmabuf {
            surface: key(3),
            frame: DmabufFrame {
                buffer_id: 1,
                commit_id: 1,
                width: 840,
                height: 620,
                drm_format: glyph_port::DRM_FORMAT_XRGB8888,
                modifier: 0,
                stride: 840 * 4,
                offset: 0,
                fd: std::fs::File::open("/dev/null").expect("/dev/null").into(),
                acquire_fence: None,
                premultiplied: false,
                logical_size: Some((840, 620)),
                src_crop: None,
                input_region: Some(vec![op(20, 10, 800, 600, true)]),
            },
        });
        // Nothing shown yet: no crop reported for a texture the compositor does not hold.
        assert_eq!(p.texture_src_rect(), None);
        assert!(p.take_gpu_surface().is_some());
        p.mark_gpu_presented(840, 620, false);
        assert_eq!(p.texture_src_rect(), Some([20.0, 10.0, 800.0, 600.0]));
        assert_eq!(p.external_texture().unwrap().expect_px, (800, 600));
        assert_eq!(p.dmabuf_frames_presented(), 1);
        let cmds = motion(&mut p, 1.0, 2.0);
        assert_eq!(pointer(&cmds), [("enter", 3, 21.0, 12.0)]);
    }

    #[test]
    fn overlays_carry_logical_size_and_viewport_crop() {
        let mut p = provider();
        present_shm(&mut p, shm(400, 300));
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None, Some((key(6), (10, 20)))],
        });
        // A video subsurface: a 64x64 buffer, its bottom-left quadrant shown at 160x120.
        let mut f = shm(64, 64);
        f.logical_size = Some((160, 120));
        f.src_crop = Some((0.0, 32.0, 32.0, 32.0));
        present_child(&mut p, 6, f);
        let ov = p.overlays();
        assert_eq!(ov.len(), 1);
        assert_eq!(ov[0].offset, (10.0, 20.0));
        assert_eq!(ov[0].size, (160.0, 120.0));
        assert_eq!(ov[0].size_px, (64, 64));
        assert_eq!(ov[0].src_rect, Some([0.0, 32.0, 32.0, 32.0]));

        // A buffer-less viewport change applies to the shown frame.
        p.handle_wayland_event(WaylandEvent::SurfaceState {
            surface: key(6),
            logical_size: Some((32, 32)),
            src_crop: None,
            input_region: None,
        });
        let ov = p.overlays();
        assert_eq!(ov[0].size, (32.0, 32.0));
        assert_eq!(ov[0].src_rect, None);
    }

    #[test]
    fn pointer_walks_subsurfaces_by_stacking_and_input_region() {
        let mut p = provider();
        present_shm(&mut p, shm(200, 200));
        // Below the toplevel: a full-size subsurface; above it: a 40x40 one at (50, 50) and a
        // click-through 100x100 one at (100, 100).
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![
                Some((key(5), (0, 0))),
                None,
                Some((key(6), (50, 50))),
                Some((key(7), (100, 100))),
            ],
        });
        present_child(&mut p, 5, shm(200, 200));
        present_child(&mut p, 6, shm(40, 40));
        let mut click_through = shm(100, 100);
        click_through.input_region = Some(vec![]);
        present_child(&mut p, 7, click_through);

        // On the toplevel, then onto the above subsurface (leave + enter at local coords).
        assert_eq!(
            pointer(&motion(&mut p, 10.0, 10.0)),
            [("enter", 3, 10.0, 10.0)]
        );
        assert_eq!(
            pointer(&motion(&mut p, 60.0, 70.0)),
            [("leave", 3, 0.0, 0.0), ("enter", 6, 10.0, 20.0)]
        );
        assert_eq!(
            pointer(&motion(&mut p, 61.0, 70.0)),
            [("motion", 6, 11.0, 20.0)]
        );
        // The click-through subsurface is skipped: the toplevel takes the point.
        assert_eq!(
            pointer(&motion(&mut p, 150.0, 150.0)),
            [("leave", 6, 0.0, 0.0), ("enter", 3, 150.0, 150.0)]
        );
        let (k, _, _) = p.pointer_target_at(150.0, 150.0);
        assert_eq!(k, key(3));

        // The toplevel's input region leaves its left half to the subsurface below it.
        p.handle_wayland_event(WaylandEvent::SurfaceState {
            surface: key(3),
            logical_size: Some((200, 200)),
            src_crop: None,
            input_region: Some(vec![op(100, 0, 100, 200, true)]),
        });
        assert_eq!(p.pointer_target_at(20.0, 30.0), (key(5), 20.0, 30.0));
        assert_eq!(p.pointer_target_at(150.0, 30.0), (key(3), 150.0, 30.0));
        // A button goes to the surface under it.
        p.take_commands();
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 20.0,
            y: 30.0,
            mods: Modifiers::default(),
        }));
        let cmds = p.take_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::PointerButton { surface, pressed: true, .. } if *surface == key(5)
            )),
            "{cmds:?}"
        );
        // Outside every surface: the toplevel still takes it (its window owns the slab).
        assert_eq!(p.pointer_target_at(20.0, 300.0), (key(3), 20.0, 300.0));
    }

    #[test]
    fn popup_subsurfaces_take_input_above_the_popup_and_count_as_the_popup() {
        let mut p = provider();
        present_shm(&mut p, shm(400, 300));
        p.handle_wayland_event(WaylandEvent::PopupNew {
            surface: key(8),
            parent: key(3),
            x: 50,
            y: 40,
            width: 100,
            height: 80,
            grab: true,
        });
        present_child(&mut p, 8, shm(100, 80));
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(8),
            stack: vec![None, Some((key(9), (10, 10)))],
        });
        present_child(&mut p, 9, shm(20, 20));
        assert_eq!(p.pointer_target_at(65.0, 55.0), (key(9), 5.0, 5.0));
        assert_eq!(p.pointer_target_at(100.0, 100.0), (key(8), 50.0, 60.0));
        assert_eq!(p.pointer_target_at(300.0, 200.0), (key(3), 300.0, 200.0));
        // A press on the popup's subsurface is a press on the popup: no dismissal.
        p.take_commands();
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 65.0,
            y: 55.0,
            mods: Modifiers::default(),
        }));
        let cmds = p.take_commands();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, WaylandCommand::DismissPopup { .. })),
            "{cmds:?}"
        );
        assert!(cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerButton { surface, .. } if *surface == key(9)
        )));
    }

    #[test]
    fn manager_routes_surface_state_to_the_owning_toplevel() {
        let mut m = WaylandManager::disabled();
        m.bind(key(3), SurfaceId(40));
        let route = m.route(WaylandEvent::SurfaceState {
            surface: key(3),
            logical_size: None,
            src_crop: None,
            input_region: Some(vec![]),
        });
        assert!(matches!(
            route,
            WaylandRoute::Surface(SurfaceId(40), WaylandEvent::SurfaceState { .. })
        ));
        let route = m.route(WaylandEvent::SurfaceState {
            surface: key(99),
            logical_size: None,
            src_crop: None,
            input_region: None,
        });
        assert!(matches!(route, WaylandRoute::Ignore));
        // No server: the scale command is dropped without a panic.
        m.set_output_scale(1.5);
    }

    #[test]
    fn implicit_pointer_grab_holds_subsurface_during_drag_and_removal_sends_leave() {
        let mut p = provider();
        present_shm(&mut p, shm(400, 300));
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None, Some((key(10), (50, 40)))],
        });
        present_child(&mut p, 10, shm(80, 60));
        p.take_commands();

        // Press inside subsurface key(10) at content (70, 60) -> local (20, 20).
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 70.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        let cmds = p.take_commands();
        assert!(cmds.iter().any(
            |c| matches!(c, WaylandCommand::PointerEnter { surface, .. } if *surface == key(10))
        ));

        // Drag outside subsurface onto toplevel (200, 200): MUST stay grabbed on key(10) with
        // local coords (150, 160), no PointerLeave/PointerEnter to key(3) mid-drag!
        p.handle_message(input(SurfaceInput::PointerMotion {
            x: 200.0,
            y: 200.0,
            mods: Modifiers::default(),
        }));
        let drag_cmds = p.take_commands();
        assert!(
            !drag_cmds
                .iter()
                .any(|c| matches!(c, WaylandCommand::PointerLeave { .. })),
            "drag across subsurface edge must not send Leave mid-press: {drag_cmds:?}"
        );
        assert!(
            drag_cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::PointerMotion { surface, x, y, .. }
                    if *surface == key(10) && (*x - 150.0).abs() < 1e-3 && (*y - 160.0).abs() < 1e-3
            )),
            "drag motion must stay on grabbed subsurface: {drag_cmds:?}"
        );

        // Release at (200, 200): button release goes to key(10), THEN hover transitions to key(3).
        p.handle_message(input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 200.0,
            y: 200.0,
            mods: Modifiers::default(),
        }));
        let rel_cmds = p.take_commands();
        assert!(rel_cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerButton { surface, pressed: false, .. } if *surface == key(10)
        )));
        assert!(rel_cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerLeave { surface } if *surface == key(10)
        )));
        assert!(rel_cmds.iter().any(|c| matches!(
            c,
            WaylandCommand::PointerEnter { surface, .. } if *surface == key(3)
        )));

        // Move back onto subsurface key(10), then remove it from the tree: must emit PointerLeave(key(10)).
        p.handle_message(input(SurfaceInput::PointerMotion {
            x: 70.0,
            y: 60.0,
            mods: Modifiers::default(),
        }));
        p.take_commands();
        p.handle_wayland_event(WaylandEvent::SubsurfaceTree {
            parent: key(3),
            stack: vec![None],
        });
        let rm_cmds = p.take_commands();
        assert!(
            rm_cmds.iter().any(|c| matches!(
                c,
                WaylandCommand::PointerLeave { surface } if *surface == key(10)
            )),
            "removing hovered subsurface must send PointerLeave: {rm_cmds:?}"
        );
    }

    #[test]
    fn popup_window_geometry_updates_popup_overlay_rects_and_hit_bounds() {
        let mut p = provider();
        present_shm(&mut p, shm(400, 300));
        p.handle_wayland_event(WaylandEvent::PopupNew {
            surface: key(11),
            parent: key(3),
            x: 20,
            y: 20,
            width: 100,
            height: 100,
            grab: false,
        });
        present_child(&mut p, 11, shm(160, 120));
        // Resize logical geometry of popup to 150x110 (larger than initial positioner 100x100).
        p.handle_wayland_event(WaylandEvent::WindowGeometry {
            surface: key(11),
            x: 0,
            y: 0,
            width: 150,
            height: 110,
        });
        let rects = p.popup_overlay_rects();
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].width, rects[0].height), (150.0, 110.0));
        // Point at (140, 80) is outside initial 100x100 but inside updated 150x110 geometry.
        assert_eq!(p.pointer_target_at(140.0, 80.0), (key(11), 120.0, 60.0));
    }

    #[test]
    fn wayland_manager_tracks_and_clears_client_pids() {
        let mut mgr = WaylandManager::disabled();
        let client = ClientId(7);
        assert_eq!(mgr.client_pid(client), None);

        let route = mgr.route(WaylandEvent::ClientConnected {
            client,
            pid: Some(4242),
        });
        assert!(matches!(
            route,
            WaylandRoute::ClientConnected {
                client: ClientId(7),
                pid: Some(4242)
            }
        ));
        assert_eq!(mgr.client_pid(client), Some(4242));

        let _ = mgr.route(WaylandEvent::ClientDisconnected { client });
        assert_eq!(mgr.client_pid(client), None);
    }
}
