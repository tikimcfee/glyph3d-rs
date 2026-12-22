//! [`RemoteMediaProvider`]: per-GOP video surface provider backed by split `(ctrl_fd, data_fd)`
//! streams from `<bus_dir>/data.sock`, [`MediaGopReceiver`], and any [`MediaDecoder`].
//!
//! Off-thread dial, decode, and control writes:
//! - Connecting over `<bus_dir>/data.sock` (`connect_split_background`) runs strictly off the UI
//!   thread so Stage never stalls waiting on remote QUIC handshakes (`I5`).
//! - Outbound `ctrl_fd` and `data_fd` writes run on dedicated writer threads fed by bounded
//!   non-blocking channels so Stage's UI thread and `Drop` never block on a stalled peer, and any
//!   write timeout immediately closes the connection instead of leaving torn `[len][json]` frames.
//! - The data-plane reader thread reads `local_sock::DataFrame`s from `data_fd`, negotiates the
//!   [`MediaDecoder`] dynamically from `Hello.codec_id` / `GopStreamHeader.codec_id` when in
//!   auto-select mode (`I3`), runs [`MediaGopReceiver::on_data_frame`] + [`MediaDecoder::decode`]
//!   off the UI thread, and stores the newest [`DecodedSurface`] into a **1-slot latest-wins
//!   mailbox** (immediately dropping any un-uploaded [`SurfaceLease`] that got overwritten before
//!   GPU upload, and calling `wake()`).
//! - `StageApp::drain_remote_stream_events()` drains this 1-slot mailbox **BEFORE**
//!   `upload_provider_pixels()` (preserving `M9` zero-strand ordering!).
//! - Uploaded CPU BGRA frames go through `StageCompositor::upload_pixel_frame`, 2-plane NV12
//!   frames go through `StageCompositor::upload_nv12_frame`, and zero-copy GPU handles go through
//!   `HostProvider::upload_gpu_with_errors` -> `StageCompositor::import_gpu_surface` with their
//!   [`SurfaceLease`] retired strictly via `GpuFenceRetirer` (`on_submitted_work_done`, `I12`).

use std::collections::VecDeque;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_compose::Nv12ColorRange;
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, GpuSurfaceHandle, PixelFormat, PixelFrame,
    SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_wm::SurfaceId;
use local_sock::{read_data_frame, write_data_frame, DataFrame, RESET_INBOUND};

use crate::providers::pixels::{AckMode, PixelSurface};

use super::fence::SurfaceLease;
use super::wire::{
    read_ctrl_msg, write_ctrl_msg, GopStreamHeader, MediaGopReceiver, PairedControlMsg,
    PliRateLimiter, ERR_STALE_GOP,
};
use super::{create_media_decoder, CodecId, DecodedSurface, MediaDecoder};

/// Bounded write timeout on the dedicated background `ctrl_fd` / `data_fd` writer threads.
const MEDIA_SOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum queued outbound control messages on `ctrl_fd`.
const MEDIA_CTRL_QUEUE_CAP: usize = 256;
/// Maximum queued outbound `SurfaceInput` events on `ctrl_fd`.
const MEDIA_INPUT_QUEUE_CAP: usize = 256;
/// Maximum queued outbound `data_fd` frames (`StreamReset` replies).
const MEDIA_DATA_OUT_CAP: usize = 64;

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
    hello_codec: Mutex<Option<CodecId>>,
    last_good_gop: AtomicU32,
    closed: AtomicBool,
}

#[derive(Default)]
struct MediaCtrlQueueState {
    control: VecDeque<PairedControlMsg>,
    input: VecDeque<SurfaceInput>,
    close_requested: bool,
    closed: bool,
}

/// Bounded non-blocking outbound channel for `ctrl_fd` (`PairedControlMsg`), drained exclusively
/// by one dedicated writer thread so Stage's UI thread never blocks on socket I/O.
#[derive(Default)]
struct MediaCtrlChannel {
    state: Mutex<MediaCtrlQueueState>,
    ready: Condvar,
}

impl MediaCtrlChannel {
    fn push(&self, msg: PairedControlMsg) -> bool {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed || q.close_requested {
            return false;
        }
        match msg {
            PairedControlMsg::Close => {
                q.close_requested = true;
            }
            PairedControlMsg::Input { event } => {
                if matches!(event, SurfaceInput::PointerMotion { .. }) {
                    if let Some(last) = q.input.back_mut() {
                        if matches!(last, SurfaceInput::PointerMotion { .. }) {
                            *last = event;
                            self.ready.notify_one();
                            return true;
                        }
                    }
                }
                if q.input.len() >= MEDIA_INPUT_QUEUE_CAP {
                    if let Some(pos) = q
                        .input
                        .iter()
                        .position(|ev| matches!(ev, SurfaceInput::PointerMotion { .. }))
                    {
                        q.input.remove(pos);
                    } else {
                        q.input.pop_front();
                    }
                }
                q.input.push_back(event);
            }
            other => {
                // Coalesce latest-wins control frames when saturated so control never grows
                // unboundedly under a stalled peer.
                if q.control.len() >= MEDIA_CTRL_QUEUE_CAP {
                    let evicted = match &other {
                        PairedControlMsg::Configure { .. } => q
                            .control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Configure { .. })),
                        PairedControlMsg::Visibility { .. } => q
                            .control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Visibility { .. })),
                        PairedControlMsg::Pli { .. } => q
                            .control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Pli { .. })),
                        _ => None,
                    };
                    if let Some(pos) = evicted {
                        q.control.remove(pos);
                    } else {
                        q.control.pop_front();
                    }
                }
                q.control.push_back(other);
            }
        }
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<PairedControlMsg> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(msg) = q.control.pop_front() {
                return Some(msg);
            }
            if let Some(event) = q.input.pop_front() {
                return Some(PairedControlMsg::Input { event });
            }
            if q.close_requested {
                q.close_requested = false;
                q.closed = true;
                return Some(PairedControlMsg::Close);
            }
            if q.closed {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[derive(Default)]
struct MediaDataQueueState {
    frames: VecDeque<DataFrame>,
    closed: bool,
}

/// Bounded non-blocking outbound channel for `data_fd` (`StreamReset` replies).
#[derive(Default)]
struct MediaDataChannel {
    state: Mutex<MediaDataQueueState>,
    ready: Condvar,
}

impl MediaDataChannel {
    fn push(&self, frame: DataFrame) -> bool {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return false;
        }
        if q.frames.len() >= MEDIA_DATA_OUT_CAP {
            q.frames.pop_front();
        }
        q.frames.push_back(frame);
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<DataFrame> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = q.frames.pop_front() {
                return Some(frame);
            }
            if q.closed {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn shutdown_transport_ctl(ctl: &Mutex<Option<(UnixStream, UnixStream)>>) {
    if let Ok(guard) = ctl.lock() {
        if let Some((ctrl, data)) = guard.as_ref() {
            let _ = ctrl.shutdown(Shutdown::Both);
            let _ = data.shutdown(Shutdown::Both);
        }
    }
}

/// Remote per-GOP media provider bridging split `(ctrl_fd, data_fd)` + [`MediaDecoder`] into
/// Stage's render pipeline with 1-slot latest-wins mailbox and GPU fence retirement.
pub struct RemoteMediaProvider {
    surface_id: SurfaceId,
    label: String,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    ctrl_outbound: Arc<MediaCtrlChannel>,
    data_outbound: Arc<MediaDataChannel>,
    transport_ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>>,
    shutdown: Arc<AtomicBool>,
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
    reveal_pli_limiter: PliRateLimiter,
    meta_dirty: bool,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
    _session_thread: Option<thread::JoinHandle<()>>,
}

impl RemoteMediaProvider {
    /// Attach a [`RemoteMediaProvider`] to a split `(ctrl_fd, data_fd)` socket pair with an
    /// explicit [`MediaDecoder`], spawning background reader and writer threads that wake Stage
    /// via `wake`.
    ///
    /// # Errors
    /// Returns an error if spawning the session thread fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs RemoteMediaProvider from split (ctrl_fd, data_fd), decoder, surface ids, label, title, and wake callback"
    )]
    pub fn from_split_streams(
        surface_id: SurfaceId,
        texture_id: u64,
        ctrl_fd: UnixStream,
        data_fd: UnixStream,
        decoder: Box<dyn MediaDecoder>,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::spawn_session(
            surface_id,
            texture_id,
            label,
            title,
            wake,
            Some(decoder),
            move || Ok((ctrl_fd, data_fd)),
        )
    }

    /// Attach a [`RemoteMediaProvider`] to a split `(ctrl_fd, data_fd)` socket pair with dynamic
    /// codec selection driven by `Hello.codec_id` / `GopStreamHeader.codec_id` (`I3`).
    ///
    /// # Errors
    /// Returns an error if spawning the session thread fails.
    pub fn from_split_streams_auto(
        surface_id: SurfaceId,
        texture_id: u64,
        ctrl_fd: UnixStream,
        data_fd: UnixStream,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::spawn_session(
            surface_id,
            texture_id,
            label,
            title,
            wake,
            None,
            move || Ok((ctrl_fd, data_fd)),
        )
    }

    /// Dial a split `(ctrl_fd, data_fd)` pair via `opener` strictly off Stage's UI thread (`I5`)
    /// and dynamically select the [`MediaDecoder`] from the stream's `Hello.codec_id` /
    /// `GopStreamHeader.codec_id` (`I3`).
    ///
    /// # Errors
    /// Returns an error if spawning the background session thread fails.
    pub fn connect_split_background<F>(
        surface_id: SurfaceId,
        texture_id: u64,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        Self::spawn_session(surface_id, texture_id, label, title, wake, None, opener)
    }

    fn spawn_session<F>(
        surface_id: SurfaceId,
        texture_id: u64,
        label: String,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
        fixed_decoder: Option<Box<dyn MediaDecoder>>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let ctrl_outbound = Arc::new(MediaCtrlChannel::default());
        let data_outbound = Arc::new(MediaDataChannel::default());
        let transport_ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>> =
            Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let mailbox = Arc::new(SharedMailbox {
            latest_surface: Mutex::new(None),
            latest_meta_title: Mutex::new(None),
            hello_codec: Mutex::new(None),
            last_good_gop: AtomicU32::new(0),
            closed: AtomicBool::new(false),
        });

        let bg_ctrl_out = Arc::clone(&ctrl_outbound);
        let bg_data_out = Arc::clone(&data_outbound);
        let bg_ctl = Arc::clone(&transport_ctl);
        let bg_shutdown = Arc::clone(&shutdown);
        let bg_mailbox = Arc::clone(&mailbox);
        let bg_wake = Arc::clone(&wake);
        let bg_label = label.clone();
        let sid_num = surface_id.0;

        let session_thread = thread::Builder::new()
            .name(format!("stage-media-dec-{sid_num}"))
            .spawn(move || {
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::warn!("glyph-host: remote media {bg_label} dial failed: {err}");
                        bg_mailbox.closed.store(true, Ordering::Release);
                        bg_ctrl_out.close();
                        bg_data_out.close();
                        bg_wake();
                        return;
                    }
                };
                if bg_shutdown.load(Ordering::Acquire) {
                    let _ = ctrl_fd.shutdown(Shutdown::Both);
                    let _ = data_fd.shutdown(Shutdown::Both);
                    return;
                }
                let (mut ctrl_reader, mut ctrl_writer, ctrl_ctl) = match (
                    ctrl_fd.try_clone(),
                    ctrl_fd.try_clone(),
                    ctrl_fd.try_clone(),
                ) {
                    (Ok(r), Ok(w), Ok(c)) => (r, w, c),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        log::warn!("glyph-host: clone media ctrl_fd for {bg_label}: {e}");
                        bg_mailbox.closed.store(true, Ordering::Release);
                        bg_ctrl_out.close();
                        bg_data_out.close();
                        bg_wake();
                        return;
                    }
                };
                let (mut data_reader, mut data_writer, data_ctl) = match (
                    data_fd.try_clone(),
                    data_fd.try_clone(),
                    data_fd.try_clone(),
                ) {
                    (Ok(r), Ok(w), Ok(c)) => (r, w, c),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        log::warn!("glyph-host: clone media data_fd for {bg_label}: {e}");
                        bg_mailbox.closed.store(true, Ordering::Release);
                        bg_ctrl_out.close();
                        bg_data_out.close();
                        bg_wake();
                        return;
                    }
                };
                let _ = ctrl_reader.set_read_timeout(None);
                let _ = data_reader.set_read_timeout(None);
                let _ = ctrl_writer.set_write_timeout(Some(MEDIA_SOCK_WRITE_TIMEOUT));
                let _ = data_writer.set_write_timeout(Some(MEDIA_SOCK_WRITE_TIMEOUT));

                {
                    let mut guard = bg_ctl.lock().unwrap_or_else(|e| e.into_inner());
                    if bg_shutdown.load(Ordering::Acquire) {
                        let _ = ctrl_ctl.shutdown(Shutdown::Both);
                        let _ = data_ctl.shutdown(Shutdown::Both);
                        return;
                    }
                    *guard = Some((ctrl_ctl, data_ctl));
                }

                // Dedicated ctrl_fd writer thread: sole writer to `ctrl_fd`; any write error or
                // timeout immediately closes the stream so `[len][json]` framing is never torn.
                let cw_out = Arc::clone(&bg_ctrl_out);
                let cw_data_out = Arc::clone(&bg_data_out);
                let cw_ctl = Arc::clone(&bg_ctl);
                let cw_shutdown = Arc::clone(&bg_shutdown);
                let cw_mailbox = Arc::clone(&bg_mailbox);
                let cw_wake = Arc::clone(&bg_wake);
                let ctrl_w_join = thread::Builder::new()
                    .name(format!("stage-media-cw-{sid_num}"))
                    .spawn(move || {
                        while let Some(msg) = cw_out.pop() {
                            if cw_shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            let is_close = matches!(msg, PairedControlMsg::Close);
                            if let Err(err) = write_ctrl_msg(&mut ctrl_writer, &msg) {
                                if !is_close && !cw_shutdown.load(Ordering::Acquire) {
                                    log::warn!("glyph-host: media ctrl_fd write failed: {err}");
                                    cw_mailbox.closed.store(true, Ordering::Release);
                                    cw_out.close();
                                    cw_data_out.close();
                                    shutdown_transport_ctl(&cw_ctl);
                                    cw_wake();
                                }
                                break;
                            }
                            if is_close {
                                let _ = ctrl_writer.shutdown(Shutdown::Write);
                                break;
                            }
                        }
                    })
                    .ok();

                // Dedicated data_fd writer thread (StreamReset replies).
                let dw_out = Arc::clone(&bg_data_out);
                let dw_shutdown = Arc::clone(&bg_shutdown);
                let data_w_join = thread::Builder::new()
                    .name(format!("stage-media-dw-{sid_num}"))
                    .spawn(move || {
                        while let Some(frame) = dw_out.pop() {
                            if dw_shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            if write_data_frame(&mut data_writer, &frame).is_err() {
                                break;
                            }
                        }
                    })
                    .ok();

                // Dedicated ctrl_fd reader thread (`Hello` title + codec validation, `Close`).
                let auto_select = fixed_decoder.is_none();
                let cr_mailbox = Arc::clone(&bg_mailbox);
                let cr_ctrl_out = Arc::clone(&bg_ctrl_out);
                let cr_data_out = Arc::clone(&bg_data_out);
                let cr_ctl = Arc::clone(&bg_ctl);
                let cr_wake = Arc::clone(&bg_wake);
                let cr_label = bg_label.clone();
                let ctrl_r_join = thread::Builder::new()
                    .name(format!("stage-media-ctrl-{sid_num}"))
                    .spawn(move || loop {
                        match read_ctrl_msg(&mut ctrl_reader) {
                            Ok(PairedControlMsg::Hello { meta, codec_id, .. }) => {
                                if !meta.title.trim().is_empty() {
                                    *cr_mailbox
                                        .latest_meta_title
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(meta.title);
                                    cr_wake();
                                }
                                if auto_select {
                                    let cid = CodecId::from_u8(codec_id);
                                    if let Err(err) = create_media_decoder(cid) {
                                        log::warn!(
                                            "glyph-host: remote media {cr_label} unsupported Hello codec {cid:?}: {err}"
                                        );
                                        let _ = cr_ctrl_out.push(PairedControlMsg::Close);
                                        cr_mailbox.closed.store(true, Ordering::Release);
                                        cr_ctrl_out.close();
                                        cr_data_out.close();
                                        shutdown_transport_ctl(&cr_ctl);
                                        cr_wake();
                                        break;
                                    }
                                    *cr_mailbox
                                        .hello_codec
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(cid);
                                }
                            }
                            Ok(PairedControlMsg::Close) | Err(_) => {
                                cr_mailbox.closed.store(true, Ordering::Release);
                                cr_ctrl_out.close();
                                cr_data_out.close();
                                shutdown_transport_ctl(&cr_ctl);
                                cr_wake();
                                break;
                            }
                            Ok(_) => {}
                        }
                    })
                    .ok();

                // Data-plane reader & off-UI-thread decoder loop.
                let mut decoder = fixed_decoder;
                let mut receiver = MediaGopReceiver::new();
                loop {
                    let frame = match read_data_frame(&mut data_reader) {
                        Ok(f) => f,
                        Err(_) => {
                            bg_mailbox.closed.store(true, Ordering::Release);
                            bg_wake();
                            break;
                        }
                    };

                    // Dynamically select/switch decoder from the stream's `GopStreamHeader.codec_id`
                    // when in auto-select mode (`I3`), closing cleanly on unsupported codecs
                    // instead of looping on keyframe requests forever.
                    if auto_select {
                        if let DataFrame::StreamNew(ref bytes) = frame {
                            if let Ok(hdr) = GopStreamHeader::from_bytes(bytes) {
                                let need_new = decoder
                                    .as_ref()
                                    .is_none_or(|d| d.codec_id() != hdr.codec_id);
                                if need_new {
                                    match create_media_decoder(hdr.codec_id) {
                                        Ok(new_dec) => {
                                            decoder = Some(new_dec);
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "glyph-host: remote media {bg_label} unsupported stream codec {:?}: {err}",
                                                hdr.codec_id
                                            );
                                            let _ = bg_data_out.push(DataFrame::StreamReset {
                                                stream_id: RESET_INBOUND,
                                                error_code: ERR_STALE_GOP,
                                            });
                                            bg_mailbox.closed.store(true, Ordering::Release);
                                            bg_wake();
                                            break;
                                        }
                                    }
                                }
                            }
                        } else if decoder.is_none() {
                            let hinted = *bg_mailbox
                                .hello_codec
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(cid) = hinted {
                                if let Ok(new_dec) = create_media_decoder(cid) {
                                    decoder = Some(new_dec);
                                }
                            }
                        }
                    }

                    let Some(dec) = decoder.as_deref_mut() else {
                        // Before the first valid StreamNew or Hello codec arrives, only telemetry
                        // updates SRTT; wait cleanly for a StreamNew carrying the codec header.
                        if let DataFrame::PathTelemetry(t) = frame {
                            // Keep receiver SRTT current without instantiating a bogus decoder.
                            let _ = t;
                        }
                        continue;
                    };

                    let outcome = receiver.on_data_frame(frame, dec, Instant::now());
                    bg_mailbox
                        .last_good_gop
                        .store(receiver.last_good_gop(), Ordering::Release);
                    if let Some(rst) = outcome.reset_frame {
                        let _ = bg_data_out.push(rst);
                    }
                    if let Some(pli) = outcome.pli_msg {
                        let _ = bg_ctrl_out.push(pli);
                    }
                    if let Some(surface) = outcome.surface {
                        // 1-slot latest-wins mailbox: overwriting drops any un-uploaded lease
                        // immediately without leaking pool slots!
                        let mut slot = bg_mailbox
                            .latest_surface
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        *slot = Some(surface);
                        drop(slot);
                        bg_wake();
                    }
                }

                bg_ctrl_out.close();
                bg_data_out.close();
                shutdown_transport_ctl(&bg_ctl);
                if let Some(j) = ctrl_w_join {
                    let _ = j.join();
                }
                if let Some(j) = data_w_join {
                    let _ = j.join();
                }
                if let Some(j) = ctrl_r_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("spawn media decode thread: {e}"))?;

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
            ctrl_outbound,
            data_outbound,
            transport_ctl,
            shutdown,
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
            reveal_pli_limiter: PliRateLimiter::new(),
            meta_dirty: false,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
            _session_thread: Some(session_thread),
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

    fn send_ctrl(&self, msg: PairedControlMsg) {
        if self.closed {
            return;
        }
        let _ = self.ctrl_outbound.push(msg);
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
        self.shutdown.store(true, Ordering::Release);
        self.ctrl_outbound.close();
        self.data_outbound.close();
        // `transport_ctl` is NEVER held across blocking I/O, so Drop returns immediately even
        // when a remote peer stopped reading `ctrl_fd`.
        shutdown_transport_ctl(&self.transport_ctl);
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
                self.send_ctrl(PairedControlMsg::Configure {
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
                    self.send_ctrl(PairedControlMsg::Visibility { visible });
                    if visible
                        && self
                            .reveal_pli_limiter
                            .try_acquire(Instant::now(), Duration::ZERO)
                    {
                        let last_good_gop = self.mailbox.last_good_gop.load(Ordering::Acquire);
                        self.send_ctrl(PairedControlMsg::Pli {
                            last_good_gop,
                            reason: "reveal".to_owned(),
                        });
                    }
                }
            }
            CompositorMessage::Input { event, .. } => {
                self.send_ctrl(PairedControlMsg::Input { event });
            }
            CompositorMessage::CloseRequested { .. } => {
                self.send_ctrl(PairedControlMsg::Close);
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
            self.send_ctrl(PairedControlMsg::Configure {
                serial: self.last_configure_serial,
                width: w.min(u32::from(u16::MAX)) as u16,
                height: h.min(u32::from(u16::MAX)) as u16,
                target_hz: hz,
                max_kbps: self.max_kbps,
            });
        }
    }
}
