//! Shared CPU pixel-surface state for providers whose content arrives as [`PixelFrame`]s
//! (nested Wayland `wl_shm` buffers, out-of-process SHM `FrameRing`s, remote pixel streams).
//!
//! The provider owns one [`PixelSurface`]; `HostProvider::upload_pixels` takes the latest
//! pending frame, uploads it through `StageCompositor::upload_pixel_frame`, and records the
//! presented size so [`PixelSurface::external_texture`] only describes texture state the
//! compositor actually holds.

use glyph_port::{
    full_frame_covers_surface, ColorSpace, ExternalTextureDesc, PixelBatch, PixelFrame,
    SurfaceMessage, MAX_SCALE_FP8, MIN_SCALE_FP8,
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
        self.frame_size = Some((frame.width, frame.height));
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
        self.frame_size = Some((width, height));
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
    if batch.width == 0 || batch.height == 0 {
        return Err(format!("empty batch {}x{}", batch.width, batch.height));
    }
    if batch.width > MAX_PIXEL_DIM || batch.height > MAX_PIXEL_DIM {
        return Err(format!(
            "batch {}x{} exceeds {MAX_PIXEL_DIM}px limit",
            batch.width, batch.height
        ));
    }
    if batch.scale_fp8 == 0 {
        return Err("batch scale_fp8 must be non-zero".to_owned());
    }
    if batch.color_space != ColorSpace::Srgb {
        return Err(format!(
            "unsupported batch color space {:?}",
            batch.color_space
        ));
    }
    if batch.rects.is_empty() {
        return Err("batch has zero rects".to_owned());
    }
    for (idx, rect) in batch.rects.iter().enumerate() {
        if rect.width == 0 || rect.height == 0 {
            return Err(format!(
                "batch rect[{idx}] is empty {}x{}",
                rect.width, rect.height
            ));
        }
        let end_x = u64::from(rect.x) + u64::from(rect.width);
        let end_y = u64::from(rect.y) + u64::from(rect.height);
        if end_x > u64::from(batch.width) || end_y > u64::from(batch.height) {
            return Err(format!(
                "batch rect[{idx}] ({},{} {}x{}) exceeds {}x{}",
                rect.x, rect.y, rect.width, rect.height, batch.width, batch.height
            ));
        }
        let min_stride = u64::from(rect.width) * 4;
        if u64::from(rect.stride) < min_stride {
            return Err(format!(
                "batch rect[{idx}] stride {} below width*4 = {min_stride}",
                rect.stride
            ));
        }
        let needed = u64::from(rect.stride) * u64::from(rect.height);
        if (rect.data.len() as u64) < needed {
            return Err(format!(
                "batch rect[{idx}] data {} bytes, needs {needed}",
                rect.data.len()
            ));
        }
    }
    if batch.full_frame {
        let rect_bounds: Vec<(u32, u32, u32, u32)> = batch
            .rects
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        if !full_frame_covers_surface(batch.width, batch.height, &rect_bounds) {
            return Err(format!(
                "FULL_FRAME batch rects do not cover full surface {}x{}",
                batch.width, batch.height
            ));
        }
    }
    Ok(())
}

/// Check a frame's geometry against its byte length and the provider dimension limit.
pub fn validate_frame(frame: &PixelFrame) -> Result<(), String> {
    if frame.width == 0 || frame.height == 0 {
        return Err(format!("empty frame {}x{}", frame.width, frame.height));
    }
    if frame.width > MAX_PIXEL_DIM || frame.height > MAX_PIXEL_DIM {
        return Err(format!(
            "frame {}x{} exceeds {MAX_PIXEL_DIM}px limit",
            frame.width, frame.height
        ));
    }
    let min_stride = u64::from(frame.width) * 4;
    if u64::from(frame.stride) < min_stride {
        return Err(format!(
            "stride {} below width*4 = {min_stride}",
            frame.stride
        ));
    }
    let needed = u64::from(frame.stride) * u64::from(frame.height);
    if (frame.data.len() as u64) < needed {
        return Err(format!(
            "frame data {} bytes, needs {needed}",
            frame.data.len()
        ));
    }
    Ok(())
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
}
