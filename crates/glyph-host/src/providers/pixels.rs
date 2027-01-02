//! Shared CPU pixel-surface state for providers whose content arrives as [`PixelFrame`]s
//! (nested Wayland `wl_shm` buffers, out-of-process SHM `FrameRing`s, remote pixel streams).
//!
//! The provider owns one [`PixelSurface`]; `HostProvider::upload_pixels` takes the latest
//! pending frame, uploads it through `StageCompositor::upload_pixel_frame`, and records the
//! presented size so [`PixelSurface::external_texture`] only describes texture state the
//! compositor actually holds.

use glyph_port::{
    ExternalTextureDesc, PixelBatch, PixelFrame, SurfaceMessage, SurfaceMeta, MAX_SCALE_FP8,
    MIN_SCALE_FP8,
};
use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure};

/// Largest pixel dimension a pixel provider accepts from an external producer.
pub const MAX_PIXEL_DIM: u32 = glyph_port::MAX_RING_DIM;

/// How a pixel surface acknowledges compositor configures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckMode {
    /// The next committed frame after a configure acknowledges it (producers without an
    /// explicit ack channel: nested Wayland via `glyph-wayland`, remote streams).
    NextFrame,
    /// The producer reports which configure each frame acknowledges (`FrameRing`).
    Explicit,
}

/// Latest-frame-wins pixel state plus commit bookkeeping for one surface.
#[derive(Debug)]
pub struct PixelSurface {
    texture_id: u64,
    ack_mode: AckMode,
    pending: Option<PixelFrame>,
    presented: Option<(u32, u32, bool)>,
    frame_size: Option<(u32, u32)>,
    expect_px: (u32, u32),
    pending_ack: Option<ConfigureSerial>,
    commit_serial: u64,
    content_gen: u64,
    commit_due: bool,
}

impl PixelSurface {
    #[must_use]
    pub fn new(texture_id: u64, ack_mode: AckMode) -> Self {
        Self {
            texture_id,
            ack_mode,
            pending: None,
            presented: None,
            frame_size: None,
            expect_px: (0, 0),
            pending_ack: None,
            commit_serial: 0,
            content_gen: 0,
            commit_due: false,
        }
    }

    #[must_use]
    pub fn texture_id(&self) -> u64 {
        self.texture_id
    }

    /// Size the compositor last configured, in buffer pixels (`expect_px` anchoring).
    #[must_use]
    pub fn expect_px(&self) -> (u32, u32) {
        self.expect_px
    }

    /// Record a compositor configure: updates `expect_px` and, in [`AckMode::NextFrame`],
    /// arms the acknowledgement carried by the next commit.
    pub fn configure(&mut self, configure: &WindowConfigure) {
        self.expect_px = configure_px(configure);
        if self.ack_mode == AckMode::NextFrame {
            self.pending_ack = Some(configure.serial);
        }
    }

    /// Queue a newly received frame (replacing any frame not yet uploaded) and schedule a commit.
    /// `ack` is the configure serial the producer acknowledged, used in [`AckMode::Explicit`].
    pub fn push_frame(&mut self, frame: PixelFrame, ack: Option<u64>) {
        self.push_frame_scaled(frame, 1.0, ack);
    }

    /// Like [`Self::push_frame`], deriving logical `committed_size` from `(width, height) / scale`
    /// for HiDPI backing buffers (`scale > 1.0`).
    pub fn push_frame_scaled(&mut self, frame: PixelFrame, scale: f32, ack: Option<u64>) {
        self.frame_size = Some(logical_size_from_px(frame.width, frame.height, scale));
        self.pending = Some(frame);
        self.commit_due = true;
        if self.ack_mode == AckMode::Explicit {
            if let Some(serial) = ack {
                self.pending_ack = Some(ConfigureSerial(serial));
            }
        }
    }

    /// Queue a newly received zero-copy GPU frame of `width`×`height`: like
    /// [`Self::push_frame`] it schedules a commit and arms an explicit ack, and it drops any
    /// CPU frame not yet uploaded (the GPU frame is newer). The handle itself stays with the
    /// provider (`SurfaceProvider::take_gpu_surface`).
    pub fn push_gpu_frame(&mut self, width: u32, height: u32, ack: Option<u64>) {
        self.push_gpu_frame_scaled(width, height, 1.0, ack);
    }

    /// Like [`Self::push_gpu_frame`], deriving logical `committed_size` from `(width, height) / scale`
    /// for HiDPI backing buffers (`scale > 1.0`).
    pub fn push_gpu_frame_scaled(&mut self, width: u32, height: u32, scale: f32, ack: Option<u64>) {
        self.frame_size = Some(logical_size_from_px(width, height, scale));
        self.pending = None;
        self.commit_due = true;
        if self.ack_mode == AckMode::Explicit {
            if let Some(serial) = ack {
                self.pending_ack = Some(ConfigureSerial(serial));
            }
        }
    }

    /// Record that an imported GPU surface of `width`×`height` now backs this surface's
    /// texture in the compositor (`StageCompositor::import_gpu_surface` succeeded).
    pub fn mark_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.presented = Some((width, height, premultiplied));
    }

    /// Cancel a pending commit when GPU import/upload failed so `poll_commit` does not emit a
    /// `SurfaceMessage::Commit` or prematurely consume `pending_ack`.
    pub fn cancel_pending_commit(&mut self) {
        self.commit_due = false;
    }

    /// Take the pending frame for GPU upload.
    pub fn take_frame(&mut self) -> Option<PixelFrame> {
        self.pending.take()
    }

    /// Record that `frame` now backs this surface's texture in the compositor.
    pub fn mark_presented(&mut self, frame: &PixelFrame) {
        self.presented = Some((frame.width, frame.height, frame.premultiplied));
    }

    /// Record that an uploaded [`PixelBatch`] now backs this surface's texture in the compositor
    /// and arm a commit for the current tick (so `poll_commit` emits `SurfaceMessage::Commit`
    /// strictly after upload succeeds).
    pub fn mark_batch_presented(&mut self, batch: &PixelBatch) {
        self.presented = Some((batch.width, batch.height, batch.premultiplied));
        let scale_fp8 = batch.scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
        let scale = f64::from(scale_fp8) / 256.0;
        let logical_w = (f64::from(batch.width) / scale).round().max(1.0) as u32;
        let logical_h = (f64::from(batch.height) / scale).round().max(1.0) as u32;
        self.frame_size = Some((logical_w, logical_h));
        if let Some(serial) = batch.ack_configure {
            self.pending_ack = Some(match self.pending_ack {
                Some(cur) => ConfigureSerial(cur.0.max(serial)),
                None => ConfigureSerial(serial),
            });
        }
        self.commit_due = true;
    }

    /// Texture descriptor once at least one frame has been uploaded.
    #[must_use]
    pub fn external_texture(&self) -> Option<ExternalTextureDesc> {
        let (width, height, premultiplied) = self.presented?;
        let expect_px = if self.expect_px.0 == 0 || self.expect_px.1 == 0 {
            (width, height)
        } else {
            self.expect_px
        };
        Some(ExternalTextureDesc {
            texture_id: self.texture_id,
            width,
            height,
            expect_px,
            premultiplied,
        })
    }

    /// Emit a `Commit` when a frame arrived since the last poll.
    pub fn poll_commit(&mut self, surface: SurfaceId) -> Option<SurfaceMessage> {
        if !self.commit_due {
            return None;
        }
        self.commit_due = false;
        let (w, h) = self.frame_size.unwrap_or(self.expect_px);
        self.commit_serial += 1;
        self.content_gen += 1;
        Some(SurfaceMessage::Commit {
            surface,
            serial: self.commit_serial,
            ack_configure: self.pending_ack.take(),
            committed_size: (w as f32, h as f32),
            content_gen: self.content_gen,
        })
    }
}

/// Shared Register / UpdateMeta / Commit / Unregister lifecycle state machine for pixel-backed
/// [`glyph_port::SurfaceProvider`]s (`ExternalRing`, `RemoteStream`, `Wayland`, `RemoteMedia`).
#[derive(Debug, Default)]
pub struct SurfaceLifecycle {
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
    title_dirty: bool,
    app_id_dirty: bool,
    pending_urgent: Option<bool>,
    constraints_dirty: bool,
}

impl SurfaceLifecycle {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
            title_dirty: false,
            app_id_dirty: false,
            pending_urgent: None,
            constraints_dirty: false,
        }
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn mark_title_dirty(&mut self) {
        self.title_dirty = true;
    }

    pub fn mark_app_id_dirty(&mut self) {
        self.app_id_dirty = true;
    }

    pub fn mark_urgent(&mut self, urgent: bool) {
        self.pending_urgent = Some(urgent);
    }

    pub fn mark_constraints_dirty(&mut self) {
        self.constraints_dirty = true;
    }

    /// Mark the surface as already registered with the window manager (used when replacing a
    /// provider in-place on an existing [`SurfaceId`] without emitting a duplicate `Register`).
    pub fn mark_already_registered(&mut self) {
        self.registered_emitted = true;
    }

    /// Mark the surface closed by its external/remote producer so the next
    /// [`Self::poll_lifecycle`] emits [`SurfaceMessage::Unregister`] once.
    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Mark the surface closed due to a compositor-initiated `CloseRequested`, suppressing a
    /// redundant [`SurfaceMessage::Unregister`].
    pub fn mark_closed_by_compositor(&mut self) {
        self.closed = true;
        self.unregister_emitted = true;
    }

    /// Run the shared 4-step `Register` -> `UpdateMeta` -> `Commit` -> `Unregister` sequence.
    pub fn poll_lifecycle(
        &mut self,
        surface_id: SurfaceId,
        meta: &SurfaceMeta,
        pixels: &mut PixelSurface,
    ) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: surface_id,
                meta: meta.clone(),
            });
        }
        let title_dirty = std::mem::take(&mut self.title_dirty);
        let app_id_dirty = std::mem::take(&mut self.app_id_dirty);
        let urgent = self.pending_urgent.take();
        let constraints_dirty = std::mem::take(&mut self.constraints_dirty);
        if title_dirty || app_id_dirty || urgent.is_some() || constraints_dirty {
            out.push(SurfaceMessage::UpdateMeta {
                surface: surface_id,
                title: title_dirty.then(|| meta.title.clone()),
                app_id: app_id_dirty.then(|| meta.app_id.clone()),
                urgent,
                constraints: constraints_dirty.then_some(meta.constraints),
            });
        }
        if let Some(commit) = pixels.poll_commit(surface_id) {
            out.push(commit);
        }
        if self.closed && !self.unregister_emitted {
            self.unregister_emitted = true;
            out.push(SurfaceMessage::Unregister {
                surface: surface_id,
            });
        }
        out
    }
}

fn logical_size_from_px(width: u32, height: u32, scale: f32) -> (u32, u32) {
    let s = if scale.is_finite() && scale > 0.0 {
        f64::from(scale.clamp(0.25, 16.0))
    } else {
        1.0
    };
    if (s - 1.0).abs() <= 1e-4 {
        return (width, height);
    }
    let lw = (f64::from(width) / s)
        .round()
        .clamp(1.0, f64::from(MAX_PIXEL_DIM)) as u32;
    let lh = (f64::from(height) / s)
        .round()
        .clamp(1.0, f64::from(MAX_PIXEL_DIM)) as u32;
    (lw, lh)
}

/// Round a configure's logical size to whole buffer pixels (at least 1×1).
#[must_use]
pub fn configure_px(configure: &WindowConfigure) -> (u32, u32) {
    let px = |v: f32| -> u32 {
        if v.is_finite() {
            (v.round().max(1.0) as u32).min(MAX_PIXEL_DIM)
        } else {
            1
        }
    };
    (px(configure.width), px(configure.height))
}

/// Check a batch's geometry, color space, scale, and every rect's bounds/stride/data length.
pub fn validate_batch(batch: &PixelBatch) -> Result<(), String> {
    batch.validate(MAX_PIXEL_DIM)
}

/// Check a frame's geometry against its byte length and the provider dimension limit.
pub fn validate_frame(frame: &PixelFrame) -> Result<(), String> {
    frame.validate(MAX_PIXEL_DIM)
}

#[cfg(test)]
mod tests {
    use glyph_port::PixelFormat;
    use glyph_wm::WindowStateFlags;

    use super::*;

    fn frame(w: u32, h: u32) -> PixelFrame {
        PixelFrame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra8,
            premultiplied: true,
            data: vec![0; (w * h * 4) as usize],
        }
    }

    fn configure(serial: u64, w: f32, h: f32) -> WindowConfigure {
        WindowConfigure {
            serial: ConfigureSerial(serial),
            width: w,
            height: h,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        }
    }

    #[test]
    fn next_frame_ack_and_presented_texture() {
        let mut px = PixelSurface::new(7, AckMode::NextFrame);
        assert!(px.external_texture().is_none());
        assert!(px.poll_commit(SurfaceId(1)).is_none());

        px.configure(&configure(3, 639.6, 480.2));
        assert_eq!(px.expect_px(), (640, 480));
        px.push_frame(frame(320, 200), None);
        // Not yet uploaded: no texture descriptor.
        assert!(px.external_texture().is_none());
        let commit = px.poll_commit(SurfaceId(1)).expect("commit after frame");
        assert!(matches!(
            commit,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(3)),
                committed_size: (320.0, 200.0),
                ..
            }
        ));
        assert!(px.poll_commit(SurfaceId(1)).is_none());

        let f = px.take_frame().expect("pending frame");
        assert!(px.take_frame().is_none());
        px.mark_presented(&f);
        let desc = px.external_texture().expect("descriptor after upload");
        assert_eq!(desc.texture_id, 7);
        assert_eq!((desc.width, desc.height), (320, 200));
        assert_eq!(desc.expect_px, (640, 480));
        assert!(desc.premultiplied);
    }

    #[test]
    fn explicit_ack_only_from_producer() {
        let mut px = PixelSurface::new(1, AckMode::Explicit);
        px.configure(&configure(5, 100.0, 100.0));
        px.push_frame(frame(10, 10), None);
        assert!(matches!(
            px.poll_commit(SurfaceId(2)),
            Some(SurfaceMessage::Commit {
                ack_configure: None,
                ..
            })
        ));
        px.push_frame(frame(100, 100), Some(5));
        assert!(matches!(
            px.poll_commit(SurfaceId(2)),
            Some(SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(5)),
                ..
            })
        ));
    }

    #[test]
    fn validate_frame_rejects_bad_geometry() {
        assert!(validate_frame(&frame(4, 4)).is_ok());
        assert!(validate_frame(&frame(0, 4)).is_err());
        let mut short = frame(4, 4);
        short.data.truncate(10);
        assert!(validate_frame(&short).is_err());
        let mut narrow = frame(4, 4);
        narrow.stride = 8;
        assert!(validate_frame(&narrow).is_err());
        let mut huge = frame(1, 1);
        huge.width = MAX_PIXEL_DIM + 1;
        assert!(validate_frame(&huge).is_err());
    }

    #[test]
    fn surface_lifecycle_poll_order_coalesces_meta_and_respects_close_origin() {
        let mut lc = SurfaceLifecycle::new();
        let mut px = PixelSurface::new(9, AckMode::NextFrame);
        let mut meta = SurfaceMeta {
            title: "init".to_owned(),
            app_id: "glyph.remote-media".to_owned(),
            ..SurfaceMeta::default()
        };

        // First poll emits Register once.
        let msgs = lc.poll_lifecycle(SurfaceId(3), &meta, &mut px);
        assert_eq!(msgs.len(), 1);
        assert!(matches!(msgs[0], SurfaceMessage::Register { .. }));
        assert!(lc.poll_lifecycle(SurfaceId(3), &meta, &mut px).is_empty());

        // Coalesced UpdateMeta (title + app_id + urgent) + Commit in canonical order.
        meta.title = "desk".to_owned();
        meta.app_id = "glyph.desk".to_owned();
        lc.mark_title_dirty();
        lc.mark_app_id_dirty();
        lc.mark_urgent(true);
        px.push_frame(frame(4, 4), None);
        let msgs = lc.poll_lifecycle(SurfaceId(3), &meta, &mut px);
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0],
            SurfaceMessage::UpdateMeta {
                surface: SurfaceId(3),
                title: Some("desk".to_owned()),
                app_id: Some("glyph.desk".to_owned()),
                urgent: Some(true),
                constraints: None,
            }
        );
        assert!(matches!(msgs[1], SurfaceMessage::Commit { .. }));

        // Peer close emits Unregister exactly once.
        lc.mark_closed();
        let close_msgs = lc.poll_lifecycle(SurfaceId(3), &meta, &mut px);
        assert_eq!(
            close_msgs,
            vec![SurfaceMessage::Unregister {
                surface: SurfaceId(3)
            }]
        );
        assert!(lc.poll_lifecycle(SurfaceId(3), &meta, &mut px).is_empty());

        // Compositor-initiated close suppresses Unregister.
        let mut lc2 = SurfaceLifecycle::new();
        let _ = lc2.poll_lifecycle(SurfaceId(4), &meta, &mut px);
        lc2.mark_closed_by_compositor();
        assert!(lc2.is_closed());
        assert!(lc2.poll_lifecycle(SurfaceId(4), &meta, &mut px).is_empty());
    }
}
