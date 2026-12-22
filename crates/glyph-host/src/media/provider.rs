//! [`RemoteMediaProvider`]: per-GOP video surface provider backed by split `(ctrl_fd, data_fd)`
//! streams from `<bus_dir>/data.sock`, [`MediaGopReceiver`], and any [`MediaDecoder`].
//!
//! Off-thread decode:
//! - A dedicated data-plane reader thread reads `local_sock::DataFrame`s from `data_fd`, runs
//!   [`MediaGopReceiver::on_data_frame`] + [`MediaDecoder::decode`] off the UI thread, and stores
//!   the newest [`DecodedSurface`] into a **1-slot latest-wins mailbox** (immediately dropping any
//!   un-uploaded [`SurfaceLease`] that got overwritten before GPU upload, and calling `wake()`).
//! - `StageApp::drain_remote_stream_events()` drains this 1-slot mailbox **BEFORE**
//!   `upload_provider_pixels()` (preserving `M9` zero-strand ordering!).
//! - Uploaded CPU BGRA frames go through `StageCompositor::upload_pixel_frame`, 2-plane NV12
//!   frames go through `StageCompositor::upload_nv12_frame`, and zero-copy GPU handles go through
//!   `HostProvider::upload_gpu_with_errors` -> `StageCompositor::import_gpu_surface` with their
//!   [`SurfaceLease`] retired strictly via `GpuFenceRetirer` (`on_submitted_work_done`, `I12`).

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_compose::Nv12ColorRange;
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, GpuSurfaceHandle, PixelFormat, PixelFrame,
    SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_wm::SurfaceId;
use local_sock::{read_data_frame, write_data_frame};

use crate::providers::pixels::{AckMode, PixelSurface};

use super::fence::SurfaceLease;
use super::wire::{read_ctrl_msg, write_ctrl_msg, MediaGopReceiver, PairedControlMsg};
use super::{DecodedSurface, MediaDecoder};

/// Pending 2-plane NV12 CPU upload waiting for `StageCompositor::upload_nv12_frame`.
#[derive(Debug)]
pub struct PendingNv12Frame {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub range: Nv12ColorRange,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
}

struct SharedMailbox {
    latest_surface: Mutex<Option<DecodedSurface>>,
    latest_meta_title: Mutex<Option<String>>,
    closed: AtomicBool,
}

/// Remote per-GOP media provider bridging split `(ctrl_fd, data_fd)` + [`MediaDecoder`] into
/// Stage's render pipeline with 1-slot latest-wins mailbox and GPU fence retirement.
pub struct RemoteMediaProvider {
    surface_id: SurfaceId,
    label: String,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    ctrl_writer: Arc<Mutex<UnixStream>>,
    data_writer: Arc<Mutex<UnixStream>>,
    mailbox: Arc<SharedMailbox>,
    pending_nv12: Option<PendingNv12Frame>,
    pending_gpu: Option<(GpuSurfaceHandle, SurfaceLease)>,
    in_flight_gpu_lease: Option<SurfaceLease>,
    active_gpu_lease: Option<SurfaceLease>,
    retired_gpu_leases: Vec<SurfaceLease>,
    last_visible_sent: Option<bool>,
    last_pace_hz_sent: Option<u16>,
    last_configure_serial: u64,
    max_kbps: u32,
    meta_dirty: bool,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
    _data_thread: Option<thread::JoinHandle<()>>,
    _ctrl_thread: Option<thread::JoinHandle<()>>,
}

impl RemoteMediaProvider {
    /// Attach a [`RemoteMediaProvider`] to a split `(ctrl_fd, data_fd)` socket pair received from
    /// `<bus_dir>/data.sock` (via `local_sock::recv_split_pair`), spawning background decode and
    /// control-read threads that wake Stage via `wake`.
    ///
    /// # Errors
    /// Returns an error if cloning the underlying Unix sockets fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs RemoteMediaProvider from split (ctrl_fd, data_fd), decoder, surface ids, label, title, and wake callback"
    )]
    pub fn from_split_streams(
        surface_id: SurfaceId,
        texture_id: u64,
        ctrl_fd: UnixStream,
        data_fd: UnixStream,
        mut decoder: Box<dyn MediaDecoder>,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let mut ctrl_reader = ctrl_fd
            .try_clone()
            .map_err(|e| format!("clone media ctrl_fd: {e}"))?;
        let mut data_reader = data_fd
            .try_clone()
            .map_err(|e| format!("clone media data_fd: {e}"))?;
        // Bounded write timeouts ensure a stalled peer can never wedge Stage's UI thread.
        let _ = ctrl_fd.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = data_fd.set_write_timeout(Some(Duration::from_secs(2)));
        let ctrl_writer = Arc::new(Mutex::new(ctrl_fd));
        let data_writer = Arc::new(Mutex::new(data_fd));

        let mailbox = Arc::new(SharedMailbox {
            latest_surface: Mutex::new(None),
            latest_meta_title: Mutex::new(None),
            closed: AtomicBool::new(false),
        });

        let data_mailbox = Arc::clone(&mailbox);
        let data_ctrl_tx = Arc::clone(&ctrl_writer);
        let data_tx = Arc::clone(&data_writer);
        let data_wake = Arc::clone(&wake);
        let data_thread = thread::Builder::new()
            .name(format!("stage-media-dec-{}", surface_id.0))
            .spawn(move || {
                let mut receiver = MediaGopReceiver::new();
                loop {
                    let frame = match read_data_frame(&mut data_reader) {
                        Ok(f) => f,
                        Err(_) => {
                            data_mailbox.closed.store(true, Ordering::Release);
                            data_wake();
                            break;
                        }
                    };
                    let outcome = receiver.on_data_frame(frame, decoder.as_mut(), Instant::now());
                    if let Some(rst) = outcome.reset_frame {
                        if let Ok(mut w) = data_tx.lock() {
                            let _ = write_data_frame(&mut *w, &rst);
                        }
                    }
                    if let Some(pli) = outcome.pli_msg {
                        if let Ok(mut w) = data_ctrl_tx.lock() {
                            let _ = write_ctrl_msg(&mut *w, &pli);
                        }
                    }
                    if let Some(surface) = outcome.surface {
                        // 1-slot latest-wins mailbox: overwriting drops any un-uploaded lease
                        // immediately without leaking pool slots!
                        let mut slot = data_mailbox
                            .latest_surface
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        *slot = Some(surface);
                        drop(slot);
                        data_wake();
                    }
                }
            })
            .map_err(|e| format!("spawn media decode thread: {e}"))?;

        let ctrl_mailbox = Arc::clone(&mailbox);
        let ctrl_wake = Arc::clone(&wake);
        let ctrl_thread = thread::Builder::new()
            .name(format!("stage-media-ctrl-{}", surface_id.0))
            .spawn(move || loop {
                match read_ctrl_msg(&mut ctrl_reader) {
                    Ok(PairedControlMsg::Hello { meta, .. }) => {
                        if !meta.title.trim().is_empty() {
                            *ctrl_mailbox
                                .latest_meta_title
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(meta.title);
                            ctrl_wake();
                        }
                    }
                    Ok(PairedControlMsg::Close) | Err(_) => {
                        ctrl_mailbox.closed.store(true, Ordering::Release);
                        ctrl_wake();
                        break;
                    }
                    Ok(_) => {}
                }
            })
            .map_err(|e| format!("spawn media ctrl thread: {e}"))?;

        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("media {label}"));

        Ok(Self {
            surface_id,
            label,
            meta: SurfaceMeta {
                title,
                app_id: "glyph.remote-media".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            pixels: PixelSurface::new(texture_id, AckMode::NextFrame),
            ctrl_writer,
            data_writer,
            mailbox,
            pending_nv12: None,
            pending_gpu: None,
            in_flight_gpu_lease: None,
            active_gpu_lease: None,
            retired_gpu_leases: Vec::new(),
            last_visible_sent: None,
            last_pace_hz_sent: None,
            last_configure_serial: 0,
            max_kbps: 10_000,
            meta_dirty: false,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
            _data_thread: Some(data_thread),
            _ctrl_thread: Some(ctrl_thread),
        })
    }

    /// Borrow mutable access to the underlying `PixelSurface` bookkeeping.
    pub(crate) fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    /// Whether this media stream is still open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        !self.closed
    }

    /// Last visibility state forwarded over `ctrl_fd`.
    #[must_use]
    pub const fn last_visible_sent(&self) -> Option<bool> {
        self.last_visible_sent
    }

    /// Last presentation pace (Hz) forwarded over `ctrl_fd`.
    #[must_use]
    pub const fn last_pace_hz_sent(&self) -> Option<u16> {
        self.last_pace_hz_sent
    }

    /// Human-readable stream label.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    fn send_ctrl(&self, msg: &PairedControlMsg) {
        if self.closed {
            return;
        }
        if let Ok(mut w) = self.ctrl_writer.lock() {
            let _ = write_ctrl_msg(&mut *w, msg);
        }
    }

    /// Drain the off-thread 1-slot latest-wins mailbox into pending upload slots **BEFORE**
    /// `upload_provider_pixels()` (preserving `M9` zero-strand ordering).
    pub fn drain_mailbox(&mut self) -> bool {
        let mut changed = false;
        if let Some(title) = self
            .mailbox
            .latest_meta_title
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if title != self.meta.title {
                self.meta.title = title;
                self.meta_dirty = true;
                changed = true;
            }
        }
        if let Some(surface) = self
            .mailbox
            .latest_surface
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            changed = true;
            match surface {
                DecodedSurface::BgraCpu {
                    width,
                    height,
                    stride,
                    premultiplied,
                    data,
                    ..
                } => {
                    self.pending_nv12 = None;
                    self.pending_gpu = None;
                    self.pixels.push_frame(
                        PixelFrame {
                            width,
                            height,
                            stride,
                            format: PixelFormat::Bgra8,
                            premultiplied,
                            data,
                        },
                        None,
                    );
                }
                DecodedSurface::Nv12Cpu {
                    width,
                    height,
                    y_stride,
                    uv_stride,
                    color_info,
                    y_plane,
                    uv_plane,
                    ..
                } => {
                    self.pending_gpu = None;
                    self.pixels.push_gpu_frame(width, height, None);
                    self.pending_nv12 = Some(PendingNv12Frame {
                        width,
                        height,
                        y_stride,
                        uv_stride,
                        range: color_info.nv12_range(),
                        y_plane,
                        uv_plane,
                    });
                }
                DecodedSurface::GpuHandle { handle, lease, .. } => {
                    let (w, h) = handle.size_px();
                    self.pending_nv12 = None;
                    self.pixels.push_gpu_frame(w, h, None);
                    // Dropping any prior un-uploaded `pending_gpu` lease returns its unused slot immediately.
                    self.pending_gpu = Some((handle, lease));
                }
            }
        }
        if self.mailbox.closed.load(Ordering::Acquire) && !self.closed {
            self.closed = true;
            if let Some(active) = self.active_gpu_lease.take() {
                self.retired_gpu_leases.push(active);
            }
            changed = true;
        }
        changed
    }

    /// Take any pending 2-plane NV12 CPU frame for `StageCompositor::upload_nv12_frame`.
    pub fn take_nv12_frame(&mut self) -> Option<PendingNv12Frame> {
        self.pending_nv12.take()
    }

    /// Mark a CPU BGRA frame upload as presented, retiring any previously displayed GPU surface
    /// lease onto `gpu.queue.on_submitted_work_done` when switching `GpuHandle -> BgraCpu`.
    pub fn mark_cpu_presented(&mut self, frame: &PixelFrame) {
        if let Some(prev) = self.active_gpu_lease.take() {
            self.retired_gpu_leases.push(prev);
        }
        self.pixels.mark_presented(frame);
    }

    /// Mark an NV12 upload as presented (and retire any prior GPU surface lease onto the fence).
    pub fn mark_nv12_presented(&mut self, width: u32, height: u32) {
        if let Some(prev) = self.active_gpu_lease.take() {
            self.retired_gpu_leases.push(prev);
        }
        self.pixels.mark_gpu_presented(width, height, false);
    }

    /// Mark a zero-copy GPU import succeeded: promote `in_flight_gpu_lease` to `active_gpu_lease`
    /// and move any previously-displayed `active_gpu_lease` into `retired_gpu_leases` (for
    /// `queue.on_submitted_work_done` retirement!).
    pub fn mark_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        if let Some(prev) = self.active_gpu_lease.take() {
            self.retired_gpu_leases.push(prev);
        }
        self.active_gpu_lease = self.in_flight_gpu_lease.take();
        self.pixels.mark_gpu_presented(width, height, premultiplied);
    }

    /// Mark a zero-copy GPU import failed: immediately drop the never-submitted lease and cancel
    /// the pending commit.
    pub fn mark_gpu_import_failed(&mut self) {
        self.in_flight_gpu_lease = None;
        self.pixels.cancel_pending_commit();
    }

    /// Drain retired [`SurfaceLease`]s that were previously displayed on the GPU and must wait
    /// for `wgpu::Queue::on_submitted_work_done` before returning their pool slots.
    pub fn take_retired_leases(&mut self) -> Vec<SurfaceLease> {
        std::mem::take(&mut self.retired_gpu_leases)
    }

    /// Directly queue a [`DecodedSurface`] into this provider's mailbox (useful for deterministic
    /// in-process tests without requiring socket I/O).
    #[cfg(test)]
    pub fn inject_surface_for_test(&mut self, surface: DecodedSurface) {
        let mut slot = self
            .mailbox
            .latest_surface
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(surface);
    }
}

impl Drop for RemoteMediaProvider {
    fn drop(&mut self) {
        if let Ok(w) = self.ctrl_writer.lock() {
            let _ = w.shutdown(Shutdown::Both);
        }
        if let Ok(w) = self.data_writer.lock() {
            let _ = w.shutdown(Shutdown::Both);
        }
    }
}

impl SurfaceProvider for RemoteMediaProvider {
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
        if self.meta_dirty {
            self.meta_dirty = false;
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title: Some(self.meta.title.clone()),
                urgent: None,
                constraints: None,
            });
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
                self.last_configure_serial = configure.serial.0;
                let (w, h) = self.pixels.expect_px();
                self.send_ctrl(&PairedControlMsg::Configure {
                    serial: configure.serial.0,
                    width: w.min(u32::from(u16::MAX)) as u16,
                    height: h.min(u32::from(u16::MAX)) as u16,
                    target_hz: self.last_pace_hz_sent.unwrap_or(60),
                    max_kbps: self.max_kbps,
                });
            }
            CompositorMessage::Visibility { visible, .. } => {
                if self.last_visible_sent != Some(visible) {
                    self.last_visible_sent = Some(visible);
                    self.send_ctrl(&PairedControlMsg::Visibility { visible });
                    if visible {
                        self.send_ctrl(&PairedControlMsg::Pli {
                            last_good_gop: 0,
                            reason: "reveal".to_owned(),
                        });
                    }
                }
            }
            CompositorMessage::Input { event, .. } => {
                self.send_ctrl(&PairedControlMsg::Input { event });
            }
            CompositorMessage::CloseRequested { .. } => {
                self.send_ctrl(&PairedControlMsg::Close);
                self.closed = true;
                self.unregister_emitted = true;
                if let Some(active) = self.active_gpu_lease.take() {
                    self.retired_gpu_leases.push(active);
                }
            }
            CompositorMessage::Focus { .. } => {}
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        self.pixels.external_texture()
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        self.pixels.take_frame()
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        let (handle, lease) = self.pending_gpu.take()?;
        self.in_flight_gpu_lease = Some(lease);
        Some(handle)
    }

    fn set_target_pace_hz(&mut self, hz: u16) {
        if self.closed || self.last_pace_hz_sent == Some(hz) {
            return;
        }
        self.last_pace_hz_sent = Some(hz);
        let (w, h) = self.pixels.expect_px();
        if w > 0 && h > 0 {
            self.send_ctrl(&PairedControlMsg::Configure {
                serial: self.last_configure_serial,
                width: w.min(u32::from(u16::MAX)) as u16,
                height: h.min(u32::from(u16::MAX)) as u16,
                target_hz: hz,
                max_kbps: self.max_kbps,
            });
        }
    }
}
