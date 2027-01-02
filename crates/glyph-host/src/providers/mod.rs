//! Surface providers bridging external content sources into `glyph-port`.

pub mod agent_chat;
pub mod frame_ring;
pub mod overlays;
pub mod pixels;
pub mod remote;
pub mod repo_scene;
pub mod terminal;
pub mod wayland;

pub use agent_chat::{AgentChatProvider, ChatCursorHint};
pub use frame_ring::{ExternalRingProvider, FrameRingManager};
pub use pixels::PixelSurface;
pub use remote::RemoteStreamProvider;
pub use repo_scene::Scene3DProvider;
pub use terminal::TerminalProvider;
pub use wayland::{WaylandManager, WaylandSurfaceProvider};

use glyph_compose::{StageCompositor, SurfaceOverlay};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{GpuSurfaceHandle, PixelFrame, SurfaceProvider};
use glyph_wm::Rect2D;
use wayland::ChildContent;

use crate::media::{GpuFenceToken, RemoteMediaProvider};

/// Concrete host provider slot managed by [`crate::app::StageApp`].
pub enum HostProvider {
    Terminal(Box<TerminalProvider>),
    AgentChat(Box<AgentChatProvider>),
    Scene3D(Box<Scene3DProvider>),
    Wayland(Box<WaylandSurfaceProvider>),
    ExternalRing(Box<ExternalRingProvider>),
    RemoteStream(Box<RemoteStreamProvider>),
    RemoteMedia(Box<RemoteMediaProvider>),
}

/// Per-kind provider counts (`ListPorts`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderCounts {
    pub terminal: usize,
    #[serde(default)]
    pub agent_chat: usize,
    pub scene3d: usize,
    pub wayland: usize,
    pub external_ring: usize,
    pub remote_stream: usize,
    #[serde(default)]
    pub remote_media: usize,
}

impl ProviderCounts {
    pub fn count<'a>(providers: impl IntoIterator<Item = &'a HostProvider>) -> Self {
        let mut c = Self::default();
        for p in providers {
            match p {
                HostProvider::Terminal(_) => c.terminal += 1,
                HostProvider::AgentChat(_) => c.agent_chat += 1,
                HostProvider::Scene3D(_) => c.scene3d += 1,
                HostProvider::Wayland(_) => c.wayland += 1,
                HostProvider::ExternalRing(_) => c.external_ring += 1,
                HostProvider::RemoteStream(_) => c.remote_stream += 1,
                HostProvider::RemoteMedia(_) => c.remote_media += 1,
            }
        }
        c
    }
}

/// Crate-private CPU/GPU upload & presentation acknowledgement contract shared by pixel-backed
/// [`HostProvider`]s, keeping `wgpu`/`StageCompositor` strictly out of `glyph-port`.
trait PixelUploader {
    fn texture_id(&mut self) -> u64;
    fn take_cpu_frame(&mut self) -> Option<PixelFrame>;
    fn on_cpu_presented(&mut self, frame: &PixelFrame);
    fn on_cpu_failed(&mut self);
    fn take_gpu_handle(&mut self) -> Option<GpuSurfaceHandle>;
    fn on_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool);
    fn on_gpu_failed(&mut self, error: String);
}

impl PixelUploader for WaylandSurfaceProvider {
    fn texture_id(&mut self) -> u64 {
        self.pixels().texture_id()
    }
    fn take_cpu_frame(&mut self) -> Option<PixelFrame> {
        SurfaceProvider::take_pixel_frame(self)
    }
    fn on_cpu_presented(&mut self, frame: &PixelFrame) {
        self.mark_shm_presented(frame);
    }
    fn on_cpu_failed(&mut self) {
        self.pixels_mut().cancel_pending_commit();
    }
    fn take_gpu_handle(&mut self) -> Option<GpuSurfaceHandle> {
        SurfaceProvider::take_gpu_surface(self)
    }
    fn on_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.mark_gpu_presented(width, height, premultiplied);
    }
    fn on_gpu_failed(&mut self, _error: String) {
        self.mark_gpu_import_failed();
    }
}

impl PixelUploader for ExternalRingProvider {
    fn texture_id(&mut self) -> u64 {
        self.pixels_mut().texture_id()
    }
    fn take_cpu_frame(&mut self) -> Option<PixelFrame> {
        SurfaceProvider::take_pixel_frame(self)
    }
    fn on_cpu_presented(&mut self, frame: &PixelFrame) {
        self.mark_cpu_presented(frame);
    }
    fn on_cpu_failed(&mut self) {
        self.pixels_mut().cancel_pending_commit();
    }
    fn take_gpu_handle(&mut self) -> Option<GpuSurfaceHandle> {
        SurfaceProvider::take_gpu_surface(self)
    }
    fn on_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.mark_gpu_presented(width, height, premultiplied);
    }
    fn on_gpu_failed(&mut self, error: String) {
        self.mark_gpu_import_failed(error);
    }
}

impl PixelUploader for RemoteStreamProvider {
    fn texture_id(&mut self) -> u64 {
        self.pixels_mut().texture_id()
    }
    fn take_cpu_frame(&mut self) -> Option<PixelFrame> {
        SurfaceProvider::take_pixel_frame(self)
    }
    fn on_cpu_presented(&mut self, frame: &PixelFrame) {
        self.pixels_mut().mark_presented(frame);
    }
    fn on_cpu_failed(&mut self) {
        self.pixels_mut().cancel_pending_commit();
    }
    fn take_gpu_handle(&mut self) -> Option<GpuSurfaceHandle> {
        SurfaceProvider::take_gpu_surface(self)
    }
    fn on_gpu_presented(&mut self, _width: u32, _height: u32, _premultiplied: bool) {}
    fn on_gpu_failed(&mut self, _error: String) {}
}

impl PixelUploader for RemoteMediaProvider {
    fn texture_id(&mut self) -> u64 {
        self.pixels_mut().texture_id()
    }
    fn take_cpu_frame(&mut self) -> Option<PixelFrame> {
        SurfaceProvider::take_pixel_frame(self)
    }
    fn on_cpu_presented(&mut self, frame: &PixelFrame) {
        self.mark_cpu_presented(frame);
    }
    fn on_cpu_failed(&mut self) {
        self.pixels_mut().cancel_pending_commit();
    }
    fn take_gpu_handle(&mut self) -> Option<GpuSurfaceHandle> {
        SurfaceProvider::take_gpu_surface(self)
    }
    fn on_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.mark_gpu_presented(width, height, premultiplied);
    }
    fn on_gpu_failed(&mut self, _error: String) {
        self.mark_gpu_import_failed();
    }
}

impl HostProvider {
    #[must_use]
    pub fn as_provider(&self) -> &dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_ref(),
            Self::AgentChat(c) => c.as_ref(),
            Self::Scene3D(s) => s.as_ref(),
            Self::Wayland(w) => w.as_ref(),
            Self::ExternalRing(r) => r.as_ref(),
            Self::RemoteStream(r) => r.as_ref(),
            Self::RemoteMedia(m) => m.as_ref(),
        }
    }

    pub fn as_provider_mut(&mut self) -> &mut dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_mut(),
            Self::AgentChat(c) => c.as_mut(),
            Self::Scene3D(s) => s.as_mut(),
            Self::Wayland(w) => w.as_mut(),
            Self::ExternalRing(r) => r.as_mut(),
            Self::RemoteStream(r) => r.as_mut(),
            Self::RemoteMedia(m) => m.as_mut(),
        }
    }

    fn as_pixel_uploader_mut(&mut self) -> Option<&mut dyn PixelUploader> {
        match self {
            Self::Wayland(w) => Some(w.as_mut()),
            Self::ExternalRing(r) => Some(r.as_mut()),
            Self::RemoteStream(r) => Some(r.as_mut()),
            Self::RemoteMedia(m) => Some(m.as_mut()),
            Self::Terminal(_) | Self::AgentChat(_) | Self::Scene3D(_) => None,
        }
    }

    /// The CPU pixel state of a pixel-uploading provider.
    pub fn pixel_surface_mut(&mut self) -> Option<&mut PixelSurface> {
        match self {
            Self::Wayland(w) => Some(w.pixels_mut()),
            Self::ExternalRing(r) => Some(r.pixels_mut()),
            Self::RemoteStream(r) => Some(r.pixels_mut()),
            Self::RemoteMedia(m) => Some(m.pixels_mut()),
            Self::Terminal(_) | Self::AgentChat(_) | Self::Scene3D(_) => None,
        }
    }

    /// Upload this provider's pending [`PixelFrame`] through `upload(texture_id, frame)`,
    /// recording it as presented when the upload succeeds. Returns `true` on upload.
    pub fn upload_pixels_with(&mut self, upload: &mut dyn FnMut(u64, &PixelFrame) -> bool) -> bool {
        let Some(uploader) = self.as_pixel_uploader_mut() else {
            return false;
        };
        let Some(frame) = uploader.take_cpu_frame() else {
            return false;
        };
        let texture_id = uploader.texture_id();
        if upload(texture_id, &frame) {
            uploader.on_cpu_presented(&frame);
            true
        } else {
            uploader.on_cpu_failed();
            log::debug!(
                "glyph-host: upload of {}x{} frame to texture {texture_id} refused",
                frame.width,
                frame.height
            );
            false
        }
    }

    /// Import any pending zero-copy GPU surface handle (Linux DMA-BUF or macOS IOSurface) via
    /// `import(texture_id, handle)`. Returns `true` when an import succeeded; appends any import
    /// failure description to `gpu_errors` when `Some`.
    pub fn upload_gpu_with_errors(
        &mut self,
        import: &mut dyn FnMut(u64, GpuSurfaceHandle) -> Result<(), String>,
        gpu_errors: Option<&mut Vec<String>>,
    ) -> bool {
        let Some(uploader) = self.as_pixel_uploader_mut() else {
            return false;
        };
        let Some(handle) = uploader.take_gpu_handle() else {
            return false;
        };
        let (width, height) = handle.size_px();
        let premultiplied = handle.premultiplied();
        let texture_id = uploader.texture_id();
        match import(texture_id, handle) {
            Ok(()) => {
                uploader.on_gpu_presented(width, height, premultiplied);
                true
            }
            Err(err) => {
                tracing::warn!(
                    width,
                    height,
                    texture_id,
                    error = %err,
                    "glyph-host: zero-copy GPU import failed"
                );
                if let Some(errs) = gpu_errors {
                    errs.push(format!(
                        "DMA-BUF import failed ({width}x{height}, tex={texture_id}): {err}"
                    ));
                }
                uploader.on_gpu_failed(err);
                false
            }
        }
    }

    /// Import any pending zero-copy GPU surface or upload any pending CPU pixel frame/batches/NV12
    /// planes into `StageCompositor`, collecting any GPU import errors for Stage diagnostics.
    ///
    /// Also handles multi-layer `RemoteStream` batches (allocating overlay texture IDs through
    /// `alloc_tex_id` in strict FIFO batch order).
    pub fn upload_pixels_with_errors(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        alloc_tex_id: &mut dyn FnMut() -> u64,
        gpu_errors: &mut Vec<String>,
    ) -> (bool, bool) {
        let imported = self.upload_gpu_with_errors(
            &mut |id, handle| compositor.import_gpu_surface(gpu, id, handle),
            Some(gpu_errors),
        );
        let nv12_uploaded = if let Self::RemoteMedia(m) = self {
            if let Some(nv12) = m.take_nv12_frame() {
                let tex_id = m.pixels_mut().texture_id();
                if compositor.upload_nv12_frame(
                    gpu,
                    tex_id,
                    nv12.width,
                    nv12.height,
                    &nv12.y_plane,
                    nv12.y_stride,
                    &nv12.uv_plane,
                    nv12.uv_stride,
                    nv12.range,
                ) {
                    m.mark_nv12_presented(nv12.width, nv12.height);
                    true
                } else {
                    m.pixels_mut().cancel_pending_commit();
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        let (batches_main, batches_overlay) = match self {
            Self::RemoteStream(r) => r.upload_batches_with_alloc(alloc_tex_id, &mut |id, batch| {
                compositor.upload_pixel_batch(gpu, id, batch)
            }),
            _ => (false, false),
        };
        let uploaded =
            self.upload_pixels_with(&mut |id, frame| compositor.upload_pixel_frame(gpu, id, frame));
        (
            imported || nv12_uploaded || batches_main || uploaded,
            batches_overlay,
        )
    }

    /// Synchronize child surfaces / overlays (`Wayland` subsurfaces & popups, `ExternalRing` GPU
    /// overlays, and `RemoteStream` stale overlay texture cleanup) with `StageCompositor`.
    pub fn sync_child_surfaces_with_errors(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        alloc_tex_id: &mut dyn FnMut() -> u64,
        gpu_errors: &mut Vec<String>,
    ) -> bool {
        match self {
            Self::Wayland(w) => {
                let mut changed = false;
                for stale_id in w.stale_child_texture_ids() {
                    compositor.unregister_texture(stale_id);
                    changed = true;
                }
                for upload in w.take_child_uploads(alloc_tex_id) {
                    match upload.content {
                        ChildContent::Pixels(frame) => {
                            if compositor.upload_pixel_frame(gpu, upload.texture_id, &frame) {
                                w.mark_child_presented(
                                    upload.surface_key,
                                    frame.width,
                                    frame.height,
                                    frame.premultiplied,
                                );
                                changed = true;
                            }
                        }
                        ChildContent::Gpu(handle) => {
                            let (width, height) = handle.size_px();
                            let premul = handle.premultiplied();
                            match compositor.import_gpu_surface(gpu, upload.texture_id, handle) {
                                Ok(()) => {
                                    w.mark_child_presented(
                                        upload.surface_key,
                                        width,
                                        height,
                                        premul,
                                    );
                                    changed = true;
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        surface_key = ?upload.surface_key,
                                        width,
                                        height,
                                        texture_id = upload.texture_id,
                                        error = %err,
                                        "glyph-host: child surface DMA-BUF import failed"
                                    );
                                    gpu_errors.push(format!(
                                        "child DMA-BUF import failed ({width}x{height}, tex={}): {err}",
                                        upload.texture_id
                                    ));
                                    w.mark_child_import_failed(upload.surface_key);
                                }
                            }
                        }
                    }
                }
                changed
            }
            Self::ExternalRing(r) => {
                let mut changed = false;
                for stale_id in r.stale_overlay_texture_ids() {
                    compositor.unregister_texture(stale_id);
                    changed = true;
                }
                for upload in r.take_overlay_gpu_uploads(alloc_tex_id) {
                    let (width, height) = upload.handle.size_px();
                    let premul = upload.handle.premultiplied();
                    match compositor.import_gpu_surface(gpu, upload.texture_id, upload.handle) {
                        Ok(()) => {
                            r.mark_overlay_gpu_presented(upload.overlay_id, width, height, premul);
                            changed = true;
                        }
                        Err(err) => {
                            tracing::warn!(
                                overlay_id = upload.overlay_id,
                                width,
                                height,
                                texture_id = upload.texture_id,
                                error = %err,
                                "glyph-host: SurfacePort overlay GPU import failed"
                            );
                            gpu_errors.push(format!(
                                "overlay GPU import failed (overlay={}, {width}x{height}, tex={}): {err}",
                                upload.overlay_id, upload.texture_id
                            ));
                            r.mark_overlay_gpu_import_failed(upload.overlay_id, err);
                        }
                    }
                }
                changed
            }
            Self::RemoteStream(r) => {
                let mut changed = false;
                for stale_id in r.stale_overlay_texture_ids() {
                    compositor.unregister_texture(stale_id);
                    changed = true;
                }
                changed
            }
            _ => false,
        }
    }

    /// Child textured overlays (`wl_subsurface`, `xdg_popup`, `SurfacePort` and `remote` v2
    /// overlays) belonging to this surface.
    #[must_use]
    pub fn overlays(&self) -> Vec<SurfaceOverlay> {
        match self {
            Self::Wayland(w) => w.overlays(),
            Self::ExternalRing(r) => r.overlays(),
            Self::RemoteStream(r) => r.overlays(),
            _ => Vec::new(),
        }
    }

    /// Unclipped popup overlay rectangles in parent content-local coordinates (topmost last).
    #[must_use]
    pub fn popup_overlay_rects(&self) -> Vec<Rect2D> {
        match self {
            Self::Wayland(w) => w.popup_overlay_rects(),
            Self::ExternalRing(r) => r.popup_overlay_rects(),
            Self::RemoteStream(r) => r.popup_overlay_rects(),
            _ => Vec::new(),
        }
    }

    /// Dismiss any active grabbing popups/overlays on this provider.
    pub fn dismiss_grab_popups(&mut self) -> bool {
        match self {
            Self::Wayland(w) => w.dismiss_grab_popups(),
            Self::ExternalRing(r) => r.dismiss_grab_popups(),
            Self::RemoteStream(r) => r.dismiss_grab_popups(),
            _ => false,
        }
    }

    /// Total zero-copy DMA-BUF frames presented by this provider (Wayland diagnostics).
    #[must_use]
    pub fn dmabuf_frames_presented(&self) -> u64 {
        match self {
            Self::Wayland(w) => w.dmabuf_frames_presented(),
            _ => 0,
        }
    }

    /// Total CPU/SHM frames presented by this provider (Wayland diagnostics).
    #[must_use]
    pub fn shm_frames_presented(&self) -> u64 {
        match self {
            Self::Wayland(w) => w.shm_frames_presented(),
            _ => 0,
        }
    }

    /// Send queued commands to the nested Wayland server or SurfacePort producer.
    pub fn flush_outbox(&mut self, wayland: &WaylandManager, ring: Option<&FrameRingManager>) {
        match self {
            Self::Wayland(w) => {
                for cmd in w.take_commands() {
                    wayland.send(cmd);
                }
            }
            Self::ExternalRing(r) => {
                let port = r.port_surface();
                let responses = r.take_responses();
                if let Some(ring) = ring {
                    for msg in responses {
                        ring.send(port, msg);
                    }
                }
            }
            Self::Terminal(_)
            | Self::AgentChat(_)
            | Self::Scene3D(_)
            | Self::RemoteStream(_)
            | Self::RemoteMedia(_) => {}
        }
    }

    /// Render any offscreen GPU scene targets and register updated views with `compositor`.
    /// Returns `true` if a new offscreen frame was rendered.
    pub fn render_offscreen(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        elapsed_secs: f32,
    ) -> bool {
        match self {
            Self::Scene3D(s) => s.render_if_needed(gpu, compositor, elapsed_secs),
            _ => false,
        }
    }

    /// Drain retired GPU fence tokens (Wayland DMA-BUFs awaiting `BufferDone` and hardware media
    /// [`crate::media::SurfaceLease`] slots) that were sampled on the GPU and must wait for
    /// `gpu.queue.on_submitted_work_done` before release.
    pub fn take_retired_gpu_tokens(&mut self) -> Vec<GpuFenceToken> {
        match self {
            Self::Wayland(w) => w
                .take_retired_buffers()
                .into_iter()
                .map(
                    |(surface, buffer_id, commit_id)| GpuFenceToken::WaylandBuffer {
                        surface,
                        buffer_id,
                        commit_id,
                    },
                )
                .collect(),
            Self::ExternalRing(r) => r
                .take_retired_gpu()
                .into_iter()
                .map(
                    |(port, iosurface_id, serial)| GpuFenceToken::SurfacePortGpu {
                        port,
                        iosurface_id,
                        serial,
                    },
                )
                .collect(),
            Self::RemoteMedia(m) => m
                .take_retired_leases()
                .into_iter()
                .map(GpuFenceToken::Lease)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Unregister any GPU texture owned by this provider from `compositor`.
    pub fn unregister_gpu(&mut self, compositor: &mut StageCompositor) {
        if let Self::Scene3D(s) = self {
            s.unregister_texture(compositor);
        } else if let Self::Wayland(w) = self {
            compositor.unregister_texture(w.pixels().texture_id());
            for child_id in w.drain_all_child_texture_ids() {
                compositor.unregister_texture(child_id);
            }
        } else if let Self::ExternalRing(r) = self {
            compositor.unregister_texture(r.pixels_mut().texture_id());
            for ov_id in r.drain_all_overlay_texture_ids() {
                compositor.unregister_texture(ov_id);
            }
        } else if let Self::RemoteStream(r) = self {
            compositor.unregister_texture(r.pixels_mut().texture_id());
            for ov_id in r.drain_all_overlay_texture_ids() {
                compositor.unregister_texture(ov_id);
            }
        } else if let Some(px) = self.pixel_surface_mut() {
            compositor.unregister_texture(px.texture_id());
        }
    }

    /// Cell metrics if this provider is a terminal grid surface.
    #[must_use]
    pub fn cell_size(&self) -> Option<(f32, f32)> {
        match self {
            Self::Terminal(t) => Some(t.cell_size()),
            _ => None,
        }
    }

    /// Effective content font size in logical pixels for zoomable providers (`None` for pixel/3D
    /// surfaces whose internal content scale is client- or camera-owned).
    #[must_use]
    pub fn font_px(&self) -> Option<f32> {
        match self {
            Self::Terminal(t) => Some(t.effective_font_px()),
            Self::AgentChat(c) => Some(c.effective_font_px()),
            _ => None,
        }
    }

    /// Explicit per-pane font size override (`None` when following global default or unsupported).
    #[must_use]
    pub fn font_px_override(&self) -> Option<f32> {
        match self {
            Self::Terminal(t) => t.font_size_override(),
            Self::AgentChat(c) => c.font_px_override(),
            _ => None,
        }
    }

    /// Apply (or clear with `None`) a per-pane font size override on zoomable providers.
    /// Returns `true` when the provider's content sizing changed.
    pub fn set_font_px_override(&mut self, override_px: Option<f32>) -> bool {
        match self {
            Self::Terminal(t) => t.set_font_size_override(override_px),
            Self::AgentChat(c) => c.set_font_px_override(override_px),
            _ => false,
        }
    }

    /// Native `glyph-ui` draw list for UI-backed window slabs (`WindowContent::Ui`).
    #[must_use]
    pub fn ui_draw_list(&self) -> Option<std::sync::Arc<glyph_ui::UiDrawList>> {
        match self {
            Self::AgentChat(c) => c.ui_draw_list(),
            Self::RemoteMedia(m) => m.disconnected_ui_draw_list(),
            _ => None,
        }
    }

    /// Whether this provider is actively animating and requires another frame tick.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::Scene3D(s) => s.is_animating(),
            Self::AgentChat(c) => c.is_animating(),
            _ => false,
        }
    }

    /// Whether Stage's host `Paste` keybind should read the host clipboard and forward
    /// `SurfaceInput::Paste` to this provider (`Terminal`, `AgentChat`, and `ExternalRing` unless
    /// the producer opted into `client_clipboard_chords`). Nested `Wayland` and `RemoteStream`
    /// receive host clipboard updates on focus gain and handle paste chords natively.
    #[must_use]
    pub const fn accepts_host_paste(&self) -> bool {
        match self {
            Self::Terminal(_) | Self::AgentChat(_) => true,
            Self::ExternalRing(r) => !r.client_clipboard_chords(),
            Self::Wayland(_) | Self::RemoteStream(_) | Self::RemoteMedia(_) | Self::Scene3D(_) => {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use glyph_port::{CompositorMessage, ExternalSurfaceEvent, PixelFormat, SurfaceMeta};
    use glyph_wayland::{ClientId, ShmFormat, ShmFrame, SurfaceKey, WaylandEvent};
    use glyph_wm::SurfaceId;

    use super::*;

    #[test]
    fn upload_pixels_marks_presented_only_on_success() {
        let key = SurfaceKey {
            client: ClientId(2),
            object_id: 9,
        };
        let mut slot = HostProvider::Wayland(Box::new(WaylandSurfaceProvider::new(
            SurfaceId(5),
            key,
            55,
            "mpv".to_owned(),
            String::new(),
            Instant::now(),
        )));
        let mut uploads = Vec::new();
        // Nothing pending: no upload attempted.
        assert!(!slot.upload_pixels_with(&mut |id, f| {
            uploads.push((id, f.width));
            true
        }));
        assert!(uploads.is_empty());

        let commit = |slot: &mut HostProvider| {
            if let HostProvider::Wayland(w) = slot {
                w.handle_wayland_event(WaylandEvent::CommitShm {
                    surface: key,
                    frame: ShmFrame {
                        damage: Vec::new(),
                        width: 4,
                        height: 2,
                        stride: 16,
                        format: ShmFormat::Xrgb8888,
                        data: vec![0; 32],
                        logical_size: None,
                        src_crop: None,
                        input_region: None,
                    },
                });
            }
        };
        commit(&mut slot);
        // A refused upload leaves no texture descriptor.
        assert!(!slot.upload_pixels_with(&mut |_, _| false));
        assert!(slot.as_provider().external_texture().is_none());

        commit(&mut slot);
        assert!(slot.upload_pixels_with(&mut |id, f| {
            uploads.push((id, f.width));
            true
        }));
        assert_eq!(uploads, vec![(55, 4)]);
        let desc = slot.as_provider().external_texture().expect("presented");
        assert_eq!((desc.width, desc.height, desc.premultiplied), (4, 2, false));
    }

    #[test]
    fn external_ring_upload_and_counts() {
        let mut ring =
            ExternalRingProvider::new(SurfaceId(6), SurfaceId(1), 66, SurfaceMeta::default());
        ring.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: PixelFrame {
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::Rgba8,
                premultiplied: false,
                data: vec![0; 16],
            },
            serial: 1,
            ack_configure: None,
            scale_factor: None,
        });
        let mut slot = HostProvider::ExternalRing(Box::new(ring));
        let mut seen = None;
        assert!(slot.upload_pixels_with(&mut |id, _| {
            seen = Some(id);
            true
        }));
        assert_eq!(seen, Some(66));
        assert!(slot.cell_size().is_none());

        // Wayland outbox flushes through a disabled manager without panicking.
        let mut wl = HostProvider::Wayland(Box::new(WaylandSurfaceProvider::new(
            SurfaceId(7),
            SurfaceKey {
                client: ClientId(1),
                object_id: 1,
            },
            77,
            String::new(),
            String::new(),
            Instant::now(),
        )));
        wl.as_provider_mut()
            .handle_message(CompositorMessage::Focus {
                surface: SurfaceId(7),
                focused: true,
            });
        wl.flush_outbox(&WaylandManager::disabled(), None);
        if let HostProvider::Wayland(w) = &mut wl {
            assert!(w.take_commands().is_empty());
        }

        let counts = ProviderCounts::count([&slot, &wl]);
        assert_eq!(counts.external_ring, 1);
        assert_eq!(counts.wayland, 1);
        assert_eq!(counts.terminal, 0);
    }
}
