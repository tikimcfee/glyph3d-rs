//! Out-of-process SHM `FrameRing` surfaces: [`FrameRingManager`] hosts
//! `glyph_port::SurfacePortServer`; each connected producer is an [`ExternalRingProvider`].
//!
//! The port server numbers its producers with its own [`SurfaceId`]s; the manager maps each
//! to a host-allocated [`SurfaceId`] so the two id spaces never collide in `WmState`.
//! Replies to a producer collect in the provider's outbox and are flushed through
//! [`FrameRingManager::send`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_compose::SurfaceOverlay;
use glyph_port::{
    validate_src_crop, CompositorMessage, ContentKind, ExternalSurfaceEvent, GpuSurfaceHandle,
    PaneCursor, PixelFrame, SurfaceMessage, SurfaceMeta, SurfacePortResponse, SurfacePortServer,
    SurfaceProvider,
};
use glyph_wm::{Rect2D, SurfaceId, WindowConfigure};

use super::overlays::{OverlayGpuUpload, OverlaySet};
use super::pixels::{validate_frame, AckMode, PixelSurface, SurfaceLifecycle, MAX_PIXEL_DIM};

/// The SurfacePort socket of the Stage running `group`, inside the user's private `0o700` runtime
/// directory (`<runtime dir>/<APP_NAME>-<group>-surface.sock`, see
/// `glyph_port::frame_ring::private_runtime_dir`). One Stage runs per group, so the name is
/// reused and its lock file with it.
///
/// Fails explicitly if the private runtime directory cannot be verified or created rather than
/// falling back to a shared world-writable `/tmp` path (which `SurfacePortServer::bind` refuses).
pub fn default_surface_socket_path(group: &str) -> Result<PathBuf, String> {
    let file = format!("{}-{group}-surface.sock", crate::APP_NAME);
    glyph_port::frame_ring::private_runtime_dir().map(|dir| dir.join(file))
}

/// The SurfacePort socket to host:
/// - `Some("none")` (case-insensitive) disables SurfacePort (`Ok(None)`),
/// - `Some(path)` binds that explicit path,
/// - `None` binds the default per-group path under the user's private `0o700` runtime directory.
pub fn resolve_surface_socket(
    explicit: Option<&Path>,
    group: &str,
) -> Result<Option<PathBuf>, String> {
    match explicit {
        Some(path)
            if path
                .to_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("none")) =>
        {
            Ok(None)
        }
        Some(path) => Ok(Some(path.to_path_buf())),
        None => default_surface_socket_path(group).map(Some),
    }
}

/// Where one [`ExternalSurfaceEvent`] goes, resolved by [`FrameRingManager::route`].
#[derive(Debug)]
pub enum RingRoute {
    /// A producer connected: create a provider for port surface `port` and open a window.
    New {
        port: SurfaceId,
        meta: SurfaceMeta,
        client_clipboard_chords: bool,
    },
    /// A frame or metadata update for a hosted surface.
    Surface(SurfaceId, ExternalSurfaceEvent),
    /// The producer requested entering (`true`) or leaving (`false`) Stage fullscreen.
    FullscreenRequest(SurfaceId, bool),
    /// The producer disconnected.
    Closed(SurfaceId),
    Ignore,
}

/// Hosts the SurfacePort socket and maps port surfaces to host surfaces.
pub struct FrameRingManager {
    server: Option<SurfacePortServer>,
    path: PathBuf,
    port_to_host: HashMap<SurfaceId, SurfaceId>,
}

impl FrameRingManager {
    /// Bind the SurfacePort server at `path`.
    pub fn bind(path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let server = SurfacePortServer::bind(&path, wake)?;
        log::info!(
            "glyph-host: SurfacePort (FrameRing) listening on {}",
            path.display()
        );
        Ok(Self {
            server: Some(server),
            path,
            port_to_host: HashMap::new(),
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn drain_events(&self) -> Vec<ExternalSurfaceEvent> {
        self.server
            .as_ref()
            .map(SurfacePortServer::drain_events)
            .unwrap_or_default()
    }

    /// Send one reply to the producer of port surface `port`.
    pub fn send(&self, port: SurfaceId, msg: SurfacePortResponse) {
        if let Some(server) = &self.server {
            server.send(port, msg);
        }
    }

    /// Forcefully close one producer's connection on the SurfacePort server.
    pub fn disconnect(&self, port: SurfaceId) {
        if let Some(server) = &self.server {
            server.disconnect(port);
        }
    }

    pub fn bind_surface(&mut self, port: SurfaceId, host: SurfaceId) {
        self.port_to_host.insert(port, host);
    }

    pub fn forget(&mut self, host: SurfaceId) {
        self.port_to_host.retain(|_, h| *h != host);
    }

    pub fn route(&mut self, ev: ExternalSurfaceEvent) -> RingRoute {
        match ev {
            ExternalSurfaceEvent::Connected {
                surface,
                meta,
                client_clipboard_chords,
            } => {
                if self.port_to_host.contains_key(&surface) {
                    log::warn!(
                        "glyph-host: SurfacePort reconnect for live port {surface:?} ignored"
                    );
                    RingRoute::Ignore
                } else {
                    RingRoute::New {
                        port: surface,
                        meta,
                        client_clipboard_chords,
                    }
                }
            }
            ExternalSurfaceEvent::Disconnected { surface } => {
                match self.port_to_host.remove(&surface) {
                    Some(host) => RingRoute::Closed(host),
                    None => RingRoute::Ignore,
                }
            }
            ExternalSurfaceEvent::FullscreenRequested {
                surface,
                fullscreen,
            } => match self.port_to_host.get(&surface) {
                Some(&host) => RingRoute::FullscreenRequest(host, fullscreen),
                None => RingRoute::Ignore,
            },
            ExternalSurfaceEvent::Frame { surface, .. }
            | ExternalSurfaceEvent::GpuFrame { surface, .. }
            | ExternalSurfaceEvent::MetaUpdated { surface, .. }
            | ExternalSurfaceEvent::CursorChanged { surface, .. }
            | ExternalSurfaceEvent::ClipboardSet { surface, .. }
            | ExternalSurfaceEvent::ImeAreaSet { surface, .. }
            | ExternalSurfaceEvent::OverlayUpserted { surface, .. }
            | ExternalSurfaceEvent::OverlayRemoved { surface, .. } => {
                match self.port_to_host.get(&surface) {
                    Some(&host) => RingRoute::Surface(host, ev),
                    None => RingRoute::Ignore,
                }
            }
        }
    }
}

impl Drop for FrameRingManager {
    fn drop(&mut self) {
        // Delegate socket unlinking exclusively to `SurfacePortServer::drop`, which verifies
        // the bound `(dev, ino)` inode before removing the path.
        self.server = None;
    }
}

fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.25, 16.0)
    } else {
        1.0
    }
}

fn gpu_handle_iosurface_id(handle: &GpuSurfaceHandle) -> Option<u32> {
    match handle {
        GpuSurfaceHandle::IoSurface { iosurface_id, .. } => Some(*iosurface_id),
        #[cfg(target_os = "linux")]
        GpuSurfaceHandle::DmaBuf { .. } => None,
    }
}

/// In-flight main-pane GPU handle metadata between `take_gpu_surface` and
/// `mark_gpu_presented` / `mark_gpu_import_failed`.
type InFlightGpuFrame = (Option<u32>, u64, f32, Option<[u32; 4]>);

/// Latest main-pane GPU frame not yet taken for import:
/// `(handle, serial, scale_factor, src_crop)`.
struct PendingGpuFrame {
    handle: GpuSurfaceHandle,
    serial: u64,
    scale: f32,
    src_crop: Option<[u32; 4]>,
}

/// One out-of-process producer's surface, uploaded from its SHM ring frames or imported
/// zero-copy from its GPU frames (latest of either kind wins).
///
/// GPU frame release contract: every accepted `ExternalSurfaceEvent::GpuFrame` carrying a macOS
/// `IOSurface` ID is answered with [`SurfacePortResponse::GpuFrameReleased`] once:
/// - Immediately via `outbox` if superseded before GPU import or if GPU import failed.
/// - Deferred via [`Self::take_retired_gpu`] (forwarded by `StageApp` strictly AFTER
///   `gpu.queue.on_submitted_work_done`) once a displayed `IOSurface` is replaced or closed, so
///   the producer never overwrites a surface Stage's Metal GPU is still sampling.
pub struct ExternalRingProvider {
    surface_id: SurfaceId,
    port_surface: SurfaceId,
    meta: SurfaceMeta,
    client_clipboard_chords: bool,
    pixels: PixelSurface,
    /// Hosting output's display DPI scale factor (`1.0`, `2.0`, etc.).
    output_scale: f32,
    /// Backing scale factor of the currently presented texture.
    shown_scale: f32,
    /// Backing scale factor and serial of the pending CPU `PixelFrame`, if any.
    pending_cpu: Option<(f32, u64)>,
    /// The latest main-pane GPU frame not yet taken for import.
    pending_gpu: Option<PendingGpuFrame>,
    /// Main-pane GPU handle handed to `StageCompositor::import_gpu_surface`, awaiting
    /// present/failure: `(iosurface_id, serial, scale_factor, src_crop)`.
    gpu_in_flight: Option<InFlightGpuFrame>,
    /// Currently displayed `IOSurface` `(iosurface_id, serial)` backing `texture_id` in Stage.
    gpu_displayed: Option<(u32, u64)>,
    /// Source crop of the currently displayed GPU texture (`None` for full texture / SHM).
    shown_src_crop: Option<[u32; 4]>,
    /// Serial of the latest frame presented on screen (SHM or GPU) and last serial notified via
    /// `SurfacePortResponse::FramePresented`.
    last_presented_serial: Option<u64>,
    last_notified_presented_serial: Option<u64>,
    /// Previously displayed `(port_surface, iosurface_id, serial)` awaiting GPU fence completion
    /// (both main-pane and overlay GPU surfaces).
    retired_gpu: Vec<(SurfaceId, u32, u64)>,
    cursor: Option<PaneCursor>,
    cursor_dirty: bool,
    pending_clipboard: Option<(String, bool)>,
    ime_area: Option<[f32; 4]>,
    ime_area_dirty: bool,
    overlays: OverlaySet,
    overlay_visual_dirty: bool,
    last_configure: Option<WindowConfigure>,
    last_visible: Option<bool>,
    outbox: Vec<SurfacePortResponse>,
    lifecycle: SurfaceLifecycle,
}

impl ExternalRingProvider {
    #[must_use]
    pub fn new(
        surface_id: SurfaceId,
        port_surface: SurfaceId,
        texture_id: u64,
        mut meta: SurfaceMeta,
    ) -> Self {
        meta.kind = ContentKind::ExternalTexture;
        // JSON `1e39` parses to infinity, which the layout state file would save as `null` and
        // then refuse to load.
        if !meta.initial_depth.is_finite() {
            meta.initial_depth = 0.0;
        }
        if meta.title.trim().is_empty() {
            meta.title = format!("surface-port-{}", port_surface.0);
        }
        if meta.app_id.trim().is_empty() {
            meta.app_id = "glyph.surface-port".to_owned();
        }
        Self {
            surface_id,
            port_surface,
            meta,
            client_clipboard_chords: false,
            pixels: PixelSurface::new(texture_id, AckMode::Explicit),
            output_scale: 1.0,
            shown_scale: 1.0,
            pending_cpu: None,
            pending_gpu: None,
            gpu_in_flight: None,
            gpu_displayed: None,
            shown_src_crop: None,
            last_presented_serial: None,
            last_notified_presented_serial: None,
            retired_gpu: Vec::new(),
            cursor: None,
            cursor_dirty: false,
            pending_clipboard: None,
            ime_area: None,
            ime_area_dirty: false,
            overlays: OverlaySet::new(),
            overlay_visual_dirty: false,
            last_configure: None,
            last_visible: None,
            outbox: Vec::new(),
            lifecycle: SurfaceLifecycle::new(),
        }
    }

    /// Opt this pane into receiving raw paste chords (`Cmd+V`/`Ctrl+V`) directly instead of
    /// Stage intercepting them into `SurfaceInput::Paste`.
    #[must_use]
    pub fn with_client_clipboard_chords(mut self, enabled: bool) -> Self {
        self.client_clipboard_chords = enabled;
        self
    }

    #[must_use]
    pub const fn client_clipboard_chords(&self) -> bool {
        self.client_clipboard_chords
    }

    /// Seed the initial output DPI scale factor before the first `Configure` is emitted.
    #[must_use]
    pub fn with_initial_scale(mut self, scale: f32) -> Self {
        self.output_scale = sanitize_scale(scale);
        self
    }

    #[must_use]
    pub fn pane_cursor(&self) -> Option<&PaneCursor> {
        self.cursor.as_ref()
    }

    pub fn take_cursor_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.cursor_dirty, false)
    }

    pub fn take_pending_clipboard(&mut self) -> Option<(String, bool)> {
        self.pending_clipboard.take()
    }

    #[must_use]
    pub const fn ime_area(&self) -> Option<[f32; 4]> {
        self.ime_area
    }

    pub fn take_ime_area_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.ime_area_dirty, false)
    }

    pub fn take_overlay_visual_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.overlay_visual_dirty, false)
    }

    /// Return the latest presented frame serial once per newly presented frame (for emitting
    /// `SurfacePortResponse::FramePresented` from the post-present loop).
    pub fn take_presented_serial(&mut self) -> Option<u64> {
        let serial = self.last_presented_serial?;
        if self.last_notified_presented_serial == Some(serial) {
            return None;
        }
        self.last_notified_presented_serial = Some(serial);
        Some(serial)
    }

    #[must_use]
    pub fn overlays(&self) -> Vec<SurfaceOverlay> {
        self.overlays.overlays()
    }

    #[must_use]
    pub fn popup_overlay_rects(&self) -> Vec<Rect2D> {
        self.overlays.popup_overlay_rects()
    }

    pub fn dismiss_grab_popups(&mut self) -> bool {
        if self.lifecycle.is_closed() || !self.overlays.has_grab() {
            return false;
        }
        self.outbox.push(SurfacePortResponse::DismissOverlays);
        true
    }

    pub(crate) fn take_overlay_gpu_uploads(
        &mut self,
        alloc_tex_id: &mut dyn FnMut() -> u64,
    ) -> Vec<OverlayGpuUpload> {
        let (uploads, immediate) = self.overlays.take_gpu_uploads(alloc_tex_id);
        for (ios, serial) in immediate {
            self.release_gpu_immediate(Some(ios), serial);
        }
        uploads
    }

    pub(crate) fn mark_overlay_gpu_presented(
        &mut self,
        overlay_id: u32,
        width: u32,
        height: u32,
        premultiplied: bool,
    ) {
        if let Some((old_ios, old_serial)) =
            self.overlays
                .mark_gpu_presented(overlay_id, width, height, premultiplied)
        {
            self.retired_gpu
                .push((self.port_surface, old_ios, old_serial));
        }
    }

    pub(crate) fn mark_overlay_gpu_import_failed(&mut self, overlay_id: u32, message: String) {
        if let Some((ios, serial)) = self.overlays.mark_gpu_import_failed(overlay_id) {
            self.release_gpu_immediate(Some(ios), serial);
        }
        self.outbox.push(SurfacePortResponse::Error { message });
    }

    pub fn stale_overlay_texture_ids(&mut self) -> Vec<u64> {
        self.overlays.take_stale_texture_ids()
    }

    pub fn drain_all_overlay_texture_ids(&mut self) -> Vec<u64> {
        self.overlays.drain_all_texture_ids()
    }

    /// Re-emit the most recent `Configure` (e.g. when a `SetFullscreen` request was a no-op or
    /// declined) so the producer is never left waiting for a configure response.
    pub fn resend_last_configure(&mut self) {
        if self.lifecycle.is_closed() {
            return;
        }
        if let Some(configure) = self.last_configure {
            self.outbox.push(SurfacePortResponse::Configure {
                configure,
                scale_factor: Some(self.output_scale),
            });
        }
    }

    #[must_use]
    pub fn port_surface(&self) -> SurfaceId {
        self.port_surface
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    /// Replies queued for the producer since the last call.
    pub fn take_responses(&mut self) -> Vec<SurfacePortResponse> {
        std::mem::take(&mut self.outbox)
    }

    /// Previously displayed GPU frames `(port_surface, iosurface_id, serial)` awaiting GPU
    /// submission completion (`gpu.queue.on_submitted_work_done`) before emitting
    /// [`SurfacePortResponse::GpuFrameReleased`].
    pub fn take_retired_gpu(&mut self) -> Vec<(SurfaceId, u32, u64)> {
        std::mem::take(&mut self.retired_gpu)
    }

    fn release_gpu_immediate(&mut self, iosurface_id: Option<u32>, serial: u64) {
        if let Some(id) = iosurface_id {
            self.outbox.push(SurfacePortResponse::GpuFrameReleased {
                iosurface_id: id,
                serial,
            });
        }
    }

    fn retire_displayed_gpu(&mut self) {
        if let Some((old_id, old_serial)) = self.gpu_displayed.take() {
            self.retired_gpu
                .push((self.port_surface, old_id, old_serial));
        }
    }

    pub fn mark_closed(&mut self) {
        self.lifecycle.mark_closed();
        self.pending_gpu = None;
        self.gpu_in_flight = None;
        self.retire_displayed_gpu();
        let (_, ov_retired) = self.overlays.close_all();
        for (ios, serial) in ov_retired {
            self.retired_gpu.push((self.port_surface, ios, serial));
        }
    }

    /// Record that a CPU SHM `PixelFrame` was uploaded and now backs the texture (retiring any
    /// previously displayed zero-copy GPU surface through the GPU fence).
    pub fn mark_cpu_presented(&mut self, frame: &PixelFrame) {
        if let Some((scale, serial)) = self.pending_cpu.take() {
            self.shown_scale = scale;
            self.last_presented_serial = Some(serial);
        } else {
            self.shown_scale = 1.0;
        }
        self.shown_src_crop = None;
        self.pixels.mark_presented(frame);
        self.retire_displayed_gpu();
    }

    /// Record that the GPU frame last taken with `take_gpu_surface` was imported
    /// (`StageCompositor::import_gpu_surface` returned `Ok`) and now backs the texture, so
    /// `external_texture()` describes it and any previously displayed GPU surface is retired
    /// through the GPU fence.
    pub fn mark_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        if let Some((iosurface_id, serial, scale, src_crop)) = self.gpu_in_flight.take() {
            self.shown_scale = scale;
            self.shown_src_crop = src_crop;
            self.last_presented_serial = Some(serial);
            self.retire_displayed_gpu();
            if let Some(id) = iosurface_id {
                self.gpu_displayed = Some((id, serial));
            }
        }
        self.pixels.mark_gpu_presented(width, height, premultiplied);
    }

    /// Notify the producer that importing its GPU frame failed cleanly, cancel the pending commit,
    /// and release the failed GPU surface immediately so the producer's pool does not leak.
    pub fn mark_gpu_import_failed(&mut self, message: String) {
        self.pixels.cancel_pending_commit();
        if let Some((iosurface_id, serial, _, _)) = self.gpu_in_flight.take() {
            self.release_gpu_immediate(iosurface_id, serial);
        }
        self.outbox.push(SurfacePortResponse::Error { message });
    }

    /// Apply a routed `Frame`, `GpuFrame`, metadata, cursor, clipboard, IME, or overlay event.
    pub fn handle_ring_event(&mut self, ev: ExternalSurfaceEvent) {
        match ev {
            ExternalSurfaceEvent::Frame {
                frame,
                serial,
                ack_configure,
                scale_factor,
                ..
            } => match validate_frame(&frame) {
                Ok(()) => {
                    // A CPU frame is newer than any GPU frame not yet imported; release the
                    // superseded untaken GPU handle immediately.
                    if let Some(old) = self.pending_gpu.take() {
                        self.release_gpu_immediate(
                            gpu_handle_iosurface_id(&old.handle),
                            old.serial,
                        );
                    }
                    let scale = scale_factor.map_or(1.0, sanitize_scale);
                    self.pending_cpu = Some((scale, serial));
                    self.pixels.push_frame_scaled(frame, scale, ack_configure);
                }
                Err(err) => log::warn!(
                    "glyph-host: SurfacePort {:?} sent an unusable frame: {err}",
                    self.port_surface
                ),
            },
            ExternalSurfaceEvent::GpuFrame {
                handle,
                serial,
                ack_configure,
                scale_factor,
                src_crop,
                overlay,
                ..
            } => {
                let (w, h) = handle.size_px();
                let crop_ok = src_crop
                    .map_or(Ok(()), |crop| validate_src_crop(crop, w, h))
                    .is_ok();
                if w == 0 || h == 0 || w > MAX_PIXEL_DIM || h > MAX_PIXEL_DIM || !crop_ok {
                    log::warn!(
                        "glyph-host: SurfacePort {:?} sent an unusable {w}x{h} GPU frame (crop={src_crop:?})",
                        self.port_surface
                    );
                    self.release_gpu_immediate(gpu_handle_iosurface_id(&handle), serial);
                } else if let Some(ov_id) = overlay {
                    if let Some((old_ios, old_serial)) = self
                        .overlays
                        .push_gpu_frame(ov_id, handle, serial, src_crop)
                    {
                        self.release_gpu_immediate(Some(old_ios), old_serial);
                    }
                    self.overlay_visual_dirty = true;
                } else {
                    let scale = scale_factor.map_or(1.0, sanitize_scale);
                    self.pending_cpu = None;
                    let (cw, ch) = src_crop.map_or((w, h), |[_, _, cw, ch]| (cw, ch));
                    self.pixels
                        .push_gpu_frame_scaled(cw, ch, scale, ack_configure);
                    if let Some(old) = self.pending_gpu.replace(PendingGpuFrame {
                        handle,
                        serial,
                        scale,
                        src_crop,
                    }) {
                        self.release_gpu_immediate(
                            gpu_handle_iosurface_id(&old.handle),
                            old.serial,
                        );
                    }
                }
            }
            ExternalSurfaceEvent::MetaUpdated { title, urgent, .. } => {
                if let Some(t) = title {
                    self.meta.title = t;
                    self.lifecycle.mark_title_dirty();
                }
                if let Some(u) = urgent {
                    self.lifecycle.mark_urgent(u);
                }
            }
            ExternalSurfaceEvent::CursorChanged { cursor, .. } => {
                if self.cursor.as_ref() != Some(&cursor) {
                    self.cursor = Some(cursor);
                    self.cursor_dirty = true;
                }
            }
            ExternalSurfaceEvent::ClipboardSet { text, primary, .. } => {
                self.pending_clipboard = Some((text, primary));
            }
            ExternalSurfaceEvent::ImeAreaSet { rect, .. } => {
                if self.ime_area != Some(rect) {
                    self.ime_area = Some(rect);
                    self.ime_area_dirty = true;
                }
            }
            ExternalSurfaceEvent::OverlayUpserted { overlay, .. } => {
                if self.overlays.upsert(overlay) {
                    self.overlay_visual_dirty = true;
                }
            }
            ExternalSurfaceEvent::OverlayRemoved { id, .. } => {
                let (existed, immediate, retired) = self.overlays.remove(id);
                for (ios, serial) in immediate {
                    self.release_gpu_immediate(Some(ios), serial);
                }
                if let Some((ios, serial)) = retired {
                    self.retired_gpu.push((self.port_surface, ios, serial));
                }
                if existed {
                    self.overlay_visual_dirty = true;
                }
            }
            ExternalSurfaceEvent::Disconnected { .. } => self.mark_closed(),
            ExternalSurfaceEvent::Connected { .. }
            | ExternalSurfaceEvent::FullscreenRequested { .. } => {}
        }
    }
}

impl SurfaceProvider for ExternalRingProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
        self.lifecycle
            .poll_lifecycle(self.surface_id, &self.meta, &mut self.pixels)
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        if self.lifecycle.is_closed() {
            return;
        }
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.last_configure = Some(configure);
                self.pixels.configure(&configure);
                self.outbox.push(SurfacePortResponse::Configure {
                    configure,
                    scale_factor: Some(self.output_scale),
                });
            }
            CompositorMessage::Focus { focused, .. } => {
                if !focused {
                    let _ = self.dismiss_grab_popups();
                }
                self.outbox.push(SurfacePortResponse::Focus { focused });
            }
            CompositorMessage::Input { event, .. } => {
                self.outbox.push(SurfacePortResponse::Input { event });
            }
            CompositorMessage::CloseRequested { .. } => {
                if let Some(old) = self.pending_gpu.take() {
                    self.release_gpu_immediate(gpu_handle_iosurface_id(&old.handle), old.serial);
                }
                if let Some((old_id, old_serial, _, _)) = self.gpu_in_flight.take() {
                    self.release_gpu_immediate(old_id, old_serial);
                }
                self.retire_displayed_gpu();
                let (ov_imm, ov_ret) = self.overlays.close_all();
                for (ios, serial) in ov_imm {
                    self.release_gpu_immediate(Some(ios), serial);
                }
                for (ios, serial) in ov_ret {
                    self.retired_gpu.push((self.port_surface, ios, serial));
                }
                self.outbox.push(SurfacePortResponse::CloseRequested);
                self.lifecycle.mark_closed_by_compositor();
            }
            CompositorMessage::Visibility { visible, .. } => {
                if !visible {
                    let _ = self.dismiss_grab_popups();
                }
                if self.last_visible != Some(visible) {
                    self.last_visible = Some(visible);
                    self.outbox
                        .push(SurfacePortResponse::Visibility { visible });
                }
            }
        }
    }

    /// Scale `expect_px` by `self.shown_scale` (matching `WaylandSurfaceProvider` and
    /// `RemoteStreamProvider`) so 2x Retina frames fill 100% of their logical pane instead of
    /// cropping to the top-left quadrant in `stage_quad.wgsl`. Before any configure arrives,
    /// fall back to `shown_src_crop`'s dimensions when present.
    fn external_texture(&self) -> Option<glyph_port::ExternalTextureDesc> {
        let mut desc = self.pixels.external_texture()?;
        let c = self.pixels.expect_px();
        if c.0 == 0 || c.1 == 0 {
            if let Some([_, _, cw, ch]) = self.shown_src_crop {
                desc.expect_px = (cw.max(1), ch.max(1));
            }
            return Some(desc);
        }
        if (self.shown_scale - 1.0).abs() <= 1e-4 {
            return Some(desc);
        }
        let s = f64::from(self.shown_scale);
        let px = |l: u32| (f64::from(l) * s).round().clamp(1.0, f64::from(u32::MAX)) as u32;
        desc.expect_px = (px(c.0), px(c.1));
        Some(desc)
    }

    fn texture_src_rect(&self) -> Option<[f32; 4]> {
        self.shown_src_crop.map(|r| r.map(|v| v as f32))
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        self.pixels.take_frame()
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        let pending = self.pending_gpu.take()?;
        let handle = pending.handle;
        let serial = pending.serial;
        let scale = pending.scale;
        let src_crop = pending.src_crop;
        let iosurface_id = gpu_handle_iosurface_id(&handle);
        if let Some((prev_id, prev_serial, _, _)) =
            self.gpu_in_flight
                .replace((iosurface_id, serial, scale, src_crop))
        {
            // Taken earlier but never reported presented or failed: never sampled on screen.
            self.release_gpu_immediate(prev_id, prev_serial);
        }
        Some(handle)
    }

    fn set_scale_factor(&mut self, scale: f32) {
        let next = sanitize_scale(scale);
        if (next - self.output_scale).abs() <= 1e-4 {
            return;
        }
        self.output_scale = next;
        if let Some(configure) = self.last_configure {
            if !self.lifecycle.is_closed() {
                self.outbox.push(SurfacePortResponse::Configure {
                    configure,
                    scale_factor: Some(self.output_scale),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::{Modifiers, PixelFormat, SurfaceInput};
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    impl FrameRingManager {
        pub(crate) fn surface_count(&self) -> usize {
            self.port_to_host.len()
        }
    }

    fn ring_frame(w: u32, h: u32) -> PixelFrame {
        PixelFrame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            data: vec![7; (w * h * 4) as usize],
        }
    }

    fn provider() -> ExternalRingProvider {
        ExternalRingProvider::new(
            SurfaceId(50),
            SurfaceId(1),
            77,
            SurfaceMeta {
                title: "plasma".to_owned(),
                ..SurfaceMeta::default()
            },
        )
    }

    #[test]
    fn an_overflowing_initial_depth_does_not_reach_the_layout_state() {
        let mut json = serde_json::to_value(SurfaceMeta::default()).unwrap();
        json["initial_depth"] = serde_json::json!(1e39);
        let meta: SurfaceMeta = serde_json::from_value(json).unwrap();
        assert!(meta.initial_depth.is_infinite());
        let p = ExternalRingProvider::new(SurfaceId(50), SurfaceId(1), 77, meta);
        assert_eq!(p.meta().initial_depth, 0.0);
    }

    #[test]
    fn default_socket_path_is_per_group_under_private_runtime_dir() {
        let p = default_surface_socket_path("try").expect("default surface socket path");
        assert!(p
            .to_string_lossy()
            .ends_with("glyph-stage-try-surface.sock"));
        assert_eq!(
            resolve_surface_socket(None, "try").expect("resolve default"),
            Some(p)
        );
        assert_eq!(
            resolve_surface_socket(Some(Path::new("/tmp/x.sock")), "try")
                .expect("resolve explicit"),
            Some(PathBuf::from("/tmp/x.sock"))
        );
        assert_eq!(
            resolve_surface_socket(Some(Path::new("none")), "try").expect("resolve none"),
            None
        );
        assert_eq!(
            resolve_surface_socket(Some(Path::new(" NONE ")), "try").expect("resolve NONE"),
            None
        );
    }

    #[test]
    fn frames_upload_with_producer_acks() {
        let mut p = provider();
        assert!(matches!(p.poll(0.0)[0], SurfaceMessage::Register { .. }));
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(50),
            configure: WindowConfigure {
                serial: ConfigureSerial(4),
                width: 640.0,
                height: 360.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(640, 360),
            serial: 1,
            ack_configure: Some(4),
            scale_factor: None,
        });
        let msgs = p.poll(0.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(4)),
                ..
            }
        )));
        let f = p.take_pixel_frame().expect("frame");
        p.pixels_mut().mark_presented(&f);
        let desc = p.external_texture().expect("desc");
        assert_eq!(
            (desc.texture_id, desc.width, desc.expect_px),
            (77, 640, (640, 360))
        );

        // A malformed frame is dropped, not queued.
        let mut bad = ring_frame(4, 4);
        bad.data.truncate(3);
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: bad,
            serial: 2,
            ack_configure: None,
            scale_factor: None,
        });
        assert!(p.take_pixel_frame().is_none());
    }

    fn gpu_event(id: u32, w: u32, h: u32, ack: Option<u64>) -> ExternalSurfaceEvent {
        gpu_event_scaled(id, w, h, ack, None)
    }

    fn gpu_event_scaled(
        id: u32,
        w: u32,
        h: u32,
        ack: Option<u64>,
        scale_factor: Option<f32>,
    ) -> ExternalSurfaceEvent {
        ExternalSurfaceEvent::GpuFrame {
            surface: SurfaceId(1),
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: id,
                width: w,
                height: h,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
            serial: u64::from(id),
            ack_configure: ack,
            scale_factor,
            src_crop: None,
            overlay: None,
        }
    }

    #[test]
    fn gpu_frames_commit_hand_over_their_handle_and_present() {
        let mut p = provider();
        assert!(matches!(p.poll(0.0)[0], SurfaceMessage::Register { .. }));
        assert!(p.take_gpu_surface().is_none());
        assert!(p.external_texture().is_none());

        // A pending CPU frame is superseded by a newer GPU frame.
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(8, 8),
            serial: 1,
            ack_configure: None,
            scale_factor: None,
        });
        p.handle_ring_event(gpu_event(21, 320, 200, Some(6)));
        let msgs = p.poll(0.0);
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                SurfaceMessage::Commit {
                    ack_configure: Some(ConfigureSerial(6)),
                    committed_size,
                    ..
                } if *committed_size == (320.0, 200.0)
            )),
            "{msgs:?}"
        );
        assert!(p.take_pixel_frame().is_none(), "CPU frame superseded");
        let handle = p.take_gpu_surface().expect("GPU handle handed over");
        assert!(matches!(
            handle,
            GpuSurfaceHandle::IoSurface {
                iosurface_id: 21,
                ..
            }
        ));
        assert!(p.take_gpu_surface().is_none(), "taken once");
        // Nothing is described until the import is reported.
        assert!(p.external_texture().is_none());
        p.mark_gpu_presented(320, 200, true);
        let desc = p.external_texture().expect("desc after import");
        assert_eq!(
            (desc.texture_id, desc.width, desc.height, desc.premultiplied),
            (77, 320, 200, true)
        );

        // Latest wins between two untaken GPU frames (the superseded one releases immediately);
        // a CPU frame then supersedes a newer untaken GPU frame (also releasing immediately).
        p.handle_ring_event(gpu_event(22, 64, 64, None));
        p.handle_ring_event(gpu_event(23, 64, 64, None));
        assert_eq!(
            p.take_responses(),
            vec![SurfacePortResponse::GpuFrameReleased {
                iosurface_id: 22,
                serial: 22,
            }]
        );
        assert!(matches!(
            p.take_gpu_surface(),
            Some(GpuSurfaceHandle::IoSurface {
                iosurface_id: 23,
                ..
            })
        ));
        // Presenting 23 retires previously displayed 21 via GPU fence (never immediate outbox).
        p.mark_gpu_presented(64, 64, true);
        assert_eq!(p.take_retired_gpu(), vec![(SurfaceId(1), 21, 21)]);
        assert!(p.take_responses().is_empty());

        p.handle_ring_event(gpu_event(24, 64, 64, None));
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(8, 8),
            serial: 2,
            ack_configure: None,
            scale_factor: None,
        });
        assert_eq!(
            p.take_responses(),
            vec![SurfacePortResponse::GpuFrameReleased {
                iosurface_id: 24,
                serial: 24,
            }]
        );
        assert!(p.take_gpu_surface().is_none(), "CPU frame supersedes");
        let cpu = p.take_pixel_frame().expect("CPU frame");
        p.mark_cpu_presented(&cpu);
        assert_eq!(
            p.take_retired_gpu(),
            vec![(SurfaceId(1), 23, 23)],
            "CPU upload replacing displayed GPU surface retires it via GPU fence"
        );

        // An unusable GPU frame is dropped without a commit and releases immediately.
        let _ = p.poll(0.0);
        p.handle_ring_event(gpu_event(25, 0, 64, None));
        p.handle_ring_event(gpu_event(26, MAX_PIXEL_DIM + 1, 64, None));
        assert!(p.take_gpu_surface().is_none());
        assert_eq!(
            p.take_responses(),
            vec![
                SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: 25,
                    serial: 25,
                },
                SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: 26,
                    serial: 26,
                },
            ]
        );
        assert!(!p
            .poll(0.0)
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));

        // GPU import failure releases the in-flight surface immediately alongside Error.
        p.handle_ring_event(gpu_event(27, 64, 64, Some(9)));
        assert!(p.take_gpu_surface().is_some());
        p.mark_gpu_import_failed("lookup failed".to_owned());
        assert_eq!(
            p.take_responses(),
            vec![
                SurfacePortResponse::GpuFrameReleased {
                    iosurface_id: 27,
                    serial: 27,
                },
                SurfacePortResponse::Error {
                    message: "lookup failed".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn hidpi_scale_factor_scales_expect_px_commits_logical_size_and_forwards_visibility() {
        let mut p = provider().with_initial_scale(2.0);
        let _ = p.poll(0.0);
        let cfg = WindowConfigure {
            serial: ConfigureSerial(3),
            width: 800.0,
            height: 600.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        };
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(50),
            configure: cfg,
        });
        assert_eq!(
            p.take_responses(),
            vec![SurfacePortResponse::Configure {
                configure: cfg,
                scale_factor: Some(2.0),
            }]
        );

        // 2x Retina backing frame (1600x1200) commits logical (800, 600) and scales expect_px to (1600, 1200).
        p.handle_ring_event(gpu_event_scaled(30, 1600, 1200, Some(3), Some(2.0)));
        assert!(p.take_gpu_surface().is_some());
        p.mark_gpu_presented(1600, 1200, true);
        let msgs = p.poll(0.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(3)),
                committed_size,
                ..
            } if *committed_size == (800.0, 600.0)
        )));
        let desc = p.external_texture().expect("2x texture desc");
        assert_eq!((desc.width, desc.height), (1600, 1200));
        assert_eq!(
            desc.expect_px,
            (1600, 1200),
            "2x expect_px must scale so stage_quad.wgsl does not crop to top-left quadrant"
        );

        // Moving to a 1x monitor re-emits Configure with scale_factor: Some(1.0); repeating 1.0 is a no-op.
        p.set_scale_factor(1.0);
        p.set_scale_factor(1.0);
        assert_eq!(
            p.take_responses(),
            vec![SurfacePortResponse::Configure {
                configure: cfg,
                scale_factor: Some(1.0),
            }]
        );

        // Visibility changes deduplicate cleanly.
        p.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(50),
            visible: false,
        });
        p.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(50),
            visible: false,
        });
        p.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(50),
            visible: true,
        });
        assert_eq!(
            p.take_responses(),
            vec![
                SurfacePortResponse::Visibility { visible: false },
                SurfacePortResponse::Visibility { visible: true },
            ]
        );
    }

    struct PrivateTestDir(PathBuf);

    impl PrivateTestDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let path = PathBuf::from(format!("/tmp/ghfr-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("mkdir");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn manager_routes_gpu_frames_to_bound_surfaces_only() {
        let dir = PrivateTestDir::new("gpu");
        let sock = dir.join("s.sock");
        let mut m = FrameRingManager::bind(sock, Arc::new(|| {})).expect("bind");
        assert!(matches!(
            m.route(gpu_event(1, 8, 8, None)),
            RingRoute::Ignore
        ));
        m.bind_surface(SurfaceId(1), SurfaceId(50));
        match m.route(gpu_event(2, 8, 8, None)) {
            RingRoute::Surface(host, ExternalSurfaceEvent::GpuFrame { .. }) => {
                assert_eq!(host, SurfaceId(50));
            }
            other => panic!("expected GpuFrame route, got {other:?}"),
        }
    }

    #[test]
    fn compositor_messages_forward_to_producer() {
        let mut p = provider();
        let configure = WindowConfigure {
            serial: ConfigureSerial(9),
            width: 100.0,
            height: 50.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        };
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(50),
            configure,
        });
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(50),
            focused: true,
        });
        let key = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: Some("a".to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(50),
            event: key.clone(),
        });
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(50),
        });
        assert_eq!(
            p.take_responses(),
            vec![
                SurfacePortResponse::Configure {
                    configure,
                    scale_factor: Some(1.0),
                },
                SurfacePortResponse::Focus { focused: true },
                SurfacePortResponse::Input { event: key },
                SurfacePortResponse::CloseRequested,
            ]
        );
        // Closed by the compositor: no Unregister echo, nothing more forwarded.
        assert!(!p
            .poll(0.0)
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. })));
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(50),
            focused: false,
        });
        assert!(p.take_responses().is_empty());
    }

    #[test]
    fn manager_maps_port_ids_and_cleans_socket_on_drop() {
        let dir = PrivateTestDir::new("map");
        let path = dir.join("s.sock");
        let mut m = FrameRingManager::bind(path.clone(), Arc::new(|| {})).expect("bind");
        assert_eq!(m.socket_path(), path.as_path());
        assert!(matches!(
            m.route(ExternalSurfaceEvent::Connected {
                surface: SurfaceId(1),
                meta: SurfaceMeta::default(),
                client_clipboard_chords: false,
            }),
            RingRoute::New {
                port: SurfaceId(1),
                ..
            }
        ));
        m.bind_surface(SurfaceId(1), SurfaceId(50));
        assert!(matches!(
            m.route(ExternalSurfaceEvent::MetaUpdated {
                surface: SurfaceId(1),
                title: Some("x".to_owned()),
                urgent: None,
            }),
            RingRoute::Surface(SurfaceId(50), _)
        ));
        assert!(matches!(
            m.route(ExternalSurfaceEvent::Disconnected {
                surface: SurfaceId(1),
            }),
            RingRoute::Closed(SurfaceId(50))
        ));
        assert_eq!(m.surface_count(), 0);

        // Dropping the manager drops `SurfacePortServer`, which removes its bound socket inode.
        drop(m);
        assert!(!path.exists());
    }

    #[test]
    fn manager_drop_does_not_unlink_replaced_socket_path() {
        let dir = PrivateTestDir::new("ino");
        let path = dir.join("s.sock");
        let m = FrameRingManager::bind(path.clone(), Arc::new(|| {})).expect("bind");
        // Replace the path with a different file/inode before dropping `m`.
        std::fs::remove_file(&path).expect("rm");
        std::fs::write(&path, b"other-owner").expect("write replacement");
        drop(m);
        assert_eq!(
            std::fs::read(&path).expect("replacement must remain intact"),
            b"other-owner"
        );
    }
}
