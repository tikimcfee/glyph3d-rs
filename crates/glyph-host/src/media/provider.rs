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
    read_ctrl_msg, write_ctrl_msg, DeskMonitorSpec, GopStreamHeader, MediaGopReceiver,
    PairedControlMsg, PliRateLimiter, ERR_STALE_GOP,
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

/// Decoded hardware cursor RGBA bitmap received from a remote `g3d-desk` host (`CursorShape`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCursorShape {
    pub hash: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Maximum RGBA bytes accepted for a remote cursor bitmap (`128x128x4 = 64 KiB`).
const MAX_CURSOR_RGBA_BYTES: usize = 64 * 1024;
/// Maximum sibling monitor entries accepted from a single remote desktop host (`D15`).
const MAX_DESK_MONITORS: usize = 8;

/// Validate that a sibling monitor capability advertised via `DeskMonitors` is strictly scoped
/// to `stage.desk.*` with printable ASCII characters only (`D15`).
fn is_valid_desk_monitor_capability(cap: &str) -> bool {
    cap.starts_with("stage.desk.") && cap.len() <= 128 && cap.bytes().all(|b| b.is_ascii_graphic())
}

struct SharedMailbox {
    latest_surface: Mutex<Option<DecodedSurface>>,
    latest_meta_title: Mutex<Option<String>>,
    latest_meta_app_id: Mutex<Option<String>>,
    hello_codec: Mutex<Option<CodecId>>,
    desk_geometry: Mutex<Option<(u16, u16)>>,
    latest_cursor_shape: Mutex<Option<RemoteCursorShape>>,
    pending_monitors: Mutex<Vec<DeskMonitorSpec>>,
    last_good_gop: AtomicU32,
    closed: AtomicBool,
}

#[derive(Default)]
struct MediaCtrlQueueState {
    control: VecDeque<PairedControlMsg>,
    /// FIFO input stream (`PairedControlMsg::Input` + `PairedControlMsg::ReleaseKeys`) so
    /// `ReleaseKeys` NEVER reorders ahead of a prior queued `Key { pressed: true }`.
    input: VecDeque<PairedControlMsg>,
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
            PairedControlMsg::ReleaseKeys => {
                // Drop any unsent press events queued ahead of focus loss and append `ReleaseKeys`
                // strictly in FIFO order behind already-sent inputs (0 stuck keys!).
                q.input.retain(|m| {
                    !matches!(
                        m,
                        PairedControlMsg::Input {
                            event: SurfaceInput::Key { pressed: true, .. }
                                | SurfaceInput::PointerButton { pressed: true, .. }
                                | SurfaceInput::PointerMotion { .. }
                        } | PairedControlMsg::ReleaseKeys
                    )
                });
                q.input.push_back(PairedControlMsg::ReleaseKeys);
            }
            PairedControlMsg::Input { event } => {
                if matches!(event, SurfaceInput::PointerMotion { .. }) {
                    if let Some(PairedControlMsg::Input { event: last }) = q.input.back_mut() {
                        if matches!(last, SurfaceInput::PointerMotion { .. }) {
                            *last = event;
                            self.ready.notify_one();
                            return true;
                        }
                    }
                }
                if q.input.len() >= MEDIA_INPUT_QUEUE_CAP {
                    if let Some(pos) = q.input.iter().position(|m| {
                        matches!(
                            m,
                            PairedControlMsg::Input {
                                event: SurfaceInput::PointerMotion { .. }
                            }
                        )
                    }) {
                        q.input.remove(pos);
                    } else if let Some(pos) = q
                        .input
                        .iter()
                        .position(|m| !matches!(m, PairedControlMsg::ReleaseKeys))
                    {
                        // Never evict a queued `ReleaseKeys` under input saturation (J4b).
                        q.input.remove(pos);
                    } else {
                        q.input.pop_front();
                    }
                }
                q.input.push_back(PairedControlMsg::Input { event });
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
            if let Some(msg) = q.input.pop_front() {
                return Some(msg);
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
    remote_host: Option<String>,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    ctrl_outbound: Arc<MediaCtrlChannel>,
    data_outbound: Arc<MediaDataChannel>,
    transport_ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>>,
    shutdown: Arc<AtomicBool>,
    mailbox: Arc<SharedMailbox>,
    pending_nv12: Option<PendingNv12Frame>,
    pending_gpu: Option<(GpuSurfaceHandle, SurfaceLease)>,
    cursor_shape: Option<RemoteCursorShape>,
    in_flight_gpu_lease: Option<SurfaceLease>,
    active_gpu_lease: Option<SurfaceLease>,
    retired_gpu_leases: Vec<SurfaceLease>,
    last_visible_sent: Option<bool>,
    last_pace_hz_sent: Option<u16>,
    last_configure_serial: u64,
    last_configure_logical: (f32, f32),
    scale_factor: f32,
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
            latest_meta_app_id: Mutex::new(None),
            hello_codec: Mutex::new(None),
            desk_geometry: Mutex::new(None),
            latest_cursor_shape: Mutex::new(None),
            pending_monitors: Mutex::new(Vec::new()),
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
                            Ok(PairedControlMsg::Hello {
                                meta,
                                codec_id,
                                width,
                                height,
                                ..
                            }) => {
                                if width > 0 && height > 0 {
                                    *cr_mailbox
                                        .desk_geometry
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some((width, height));
                                }
                                let mut woke = false;
                                if !meta.title.trim().is_empty() {
                                    *cr_mailbox
                                        .latest_meta_title
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(meta.title);
                                    woke = true;
                                }
                                if !meta.app_id.trim().is_empty() {
                                    *cr_mailbox
                                        .latest_meta_app_id
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(meta.app_id);
                                    woke = true;
                                }
                                if woke {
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
                            Ok(PairedControlMsg::DeskGeometry { width, height, .. }) => {
                                if width > 0 && height > 0 {
                                    *cr_mailbox
                                        .desk_geometry
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some((width, height));
                                }
                            }
                            Ok(PairedControlMsg::DeskMonitors { monitors }) => {
                                if !monitors.is_empty() {
                                    let mut pending = cr_mailbox
                                        .pending_monitors
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    let mut added = false;
                                    for spec in monitors {
                                        if pending.len() >= MAX_DESK_MONITORS {
                                            break;
                                        }
                                        if !is_valid_desk_monitor_capability(&spec.capability) {
                                            log::warn!(
                                                "glyph-host: ignoring invalid DeskMonitors capability {:?}",
                                                spec.capability
                                            );
                                            continue;
                                        }
                                        if pending
                                            .iter()
                                            .any(|existing| existing.capability == spec.capability)
                                        {
                                            continue;
                                        }
                                        pending.push(spec);
                                        added = true;
                                    }
                                    drop(pending);
                                    if added {
                                        cr_wake();
                                    }
                                }
                            }
                            Ok(PairedControlMsg::CursorShape {
                                hash,
                                width,
                                height,
                                hotspot_x,
                                hotspot_y,
                                rgba_b64,
                            }) => {
                                if width == 0 || height == 0 {
                                    *cr_mailbox
                                        .latest_cursor_shape
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        Some(RemoteCursorShape {
                                            hash: 0,
                                            width: 0,
                                            height: 0,
                                            hotspot_x: 0,
                                            hotspot_y: 0,
                                            rgba: Vec::new(),
                                        });
                                    cr_wake();
                                } else if width <= 128 && height <= 128 {
                                    let expected = usize::from(width) * usize::from(height) * 4;
                                    if expected <= MAX_CURSOR_RGBA_BYTES {
                                        if let Ok(rgba) = super::base64_decode_bounded(
                                            &rgba_b64,
                                            MAX_CURSOR_RGBA_BYTES,
                                        ) {
                                            if rgba.len() == expected {
                                                let hx = hotspot_x
                                                    .clamp(0, (width as i16).saturating_sub(1))
                                                    as u16;
                                                let hy = hotspot_y
                                                    .clamp(0, (height as i16).saturating_sub(1))
                                                    as u16;
                                                *cr_mailbox
                                                    .latest_cursor_shape
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner()) =
                                                    Some(RemoteCursorShape {
                                                        hash,
                                                        width,
                                                        height,
                                                        hotspot_x: hx,
                                                        hotspot_y: hy,
                                                        rgba,
                                                    });
                                                cr_wake();
                                            }
                                        }
                                    }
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
            remote_host: None,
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
            cursor_shape: None,
            in_flight_gpu_lease: None,
            active_gpu_lease: None,
            retired_gpu_leases: Vec::new(),
            last_visible_sent: None,
            last_pace_hz_sent: None,
            last_configure_serial: 0,
            last_configure_logical: (0.0, 0.0),
            scale_factor: 1.0,
            max_kbps: 20_000,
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

    /// Surface application ID (`"glyph.desk"` for desktop KVM streams, `"glyph.remote-media"`
    /// for generic media streams).
    #[must_use]
    pub fn app_id(&self) -> &str {
        &self.meta.app_id
    }

    /// Record the remote fleet host name that owns this stream (used to dial sibling monitors
    /// advertised via `PairedControlMsg::DeskMonitors`).
    pub fn set_remote_host(&mut self, host: String) {
        self.remote_host = Some(host);
    }

    /// Fleet host name that owns this stream, if known.
    #[must_use]
    pub fn remote_host(&self) -> Option<&str> {
        self.remote_host.as_deref()
    }

    /// Latest hardware cursor bitmap advertised by the remote desktop host, if any.
    #[must_use]
    pub fn cursor_shape(&self) -> Option<&RemoteCursorShape> {
        self.cursor_shape.as_ref()
    }

    /// Drain sibling monitor descriptors advertised by a multi-monitor `g3d-desk` host.
    pub fn take_pending_monitors(&mut self) -> Vec<DeskMonitorSpec> {
        std::mem::take(
            &mut *self
                .mailbox
                .pending_monitors
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Update the display scale factor so `Configure` requests match true physical window pixels
    /// on HiDPI/Retina outputs, immediately re-sending `Configure` if the stream already has a
    /// known layout size (`D13`).
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return;
        }
        let clamped = scale_factor.clamp(0.5, 4.0);
        if (clamped - self.scale_factor).abs() < 1e-4 {
            return;
        }
        self.scale_factor = clamped;
        let (pw, ph) = self.physical_configure_dims();
        if !self.closed && pw > 0 && ph > 0 {
            self.send_ctrl(PairedControlMsg::Configure {
                serial: self.last_configure_serial,
                width: pw,
                height: ph,
                target_hz: self.last_pace_hz_sent.unwrap_or(60),
                max_kbps: self.max_kbps,
                scale_pct: self.scale_pct(),
            });
        }
    }

    /// Compute the aspect-preserving fitted logical sub-rectangle `(fit_w, fit_h)` and matching
    /// `expect_px` for `stage_quad.wgsl` / `stage_quad_nv12.wgsl` so any remote desktop resolution
    /// fits 100% inside the Stage window without cropping or stretching.
    fn fitted_video_rect(&self, tex_w: u32, tex_h: u32) -> Option<(f32, f32, u32, u32)> {
        if tex_w == 0 || tex_h == 0 {
            return None;
        }
        let (cw, ch) = if self.last_configure_logical.0 > 0.0 && self.last_configure_logical.1 > 0.0
        {
            self.last_configure_logical
        } else {
            let (ew, eh) = self.pixels.expect_px();
            (ew as f32, eh as f32)
        };
        if cw <= 0.0 || ch <= 0.0 {
            return None;
        }
        let vw = tex_w as f32;
        let vh = tex_h as f32;
        let scale = (cw / vw).min(ch / vh);
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let fit_w = vw * scale;
        let fit_h = vh * scale;
        let exp_w = (cw / scale).round().clamp(1.0, u32::MAX as f32) as u32;
        let exp_h = (ch / scale).round().clamp(1.0, u32::MAX as f32) as u32;
        Some((fit_w, fit_h, exp_w, exp_h))
    }

    fn map_pointer_event(&self, event: SurfaceInput) -> SurfaceInput {
        let Some((desk_w, desk_h)) = *self
            .mailbox
            .desk_geometry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        else {
            return event;
        };
        let (fit_w, fit_h) = match self.fitted_video_rect(u32::from(desk_w), u32::from(desk_h)) {
            Some((fw, fh, _, _)) => (fw, fh),
            None => return event,
        };
        let map_xy = |x: f32, y: f32| -> (f32, f32) {
            let nx = (x / fit_w).clamp(0.0, 1.0);
            let ny = (y / fit_h).clamp(0.0, 1.0);
            (nx * f32::from(desk_w), ny * f32::from(desk_h))
        };
        match event {
            SurfaceInput::PointerMotion { x, y, mods } => {
                let (mx, my) = map_xy(x, y);
                SurfaceInput::PointerMotion { x: mx, y: my, mods }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                mods,
            } => {
                let (mx, my) = map_xy(x, y);
                SurfaceInput::PointerButton {
                    button,
                    pressed,
                    x: mx,
                    y: my,
                    mods,
                }
            }
            SurfaceInput::Scroll { dx, dy, x, y, mods } => {
                let (mx, my) = map_xy(x, y);
                SurfaceInput::Scroll {
                    dx,
                    dy,
                    x: mx,
                    y: my,
                    mods,
                }
            }
            other => other,
        }
    }

    fn physical_configure_dims(&self) -> (u16, u16) {
        let (w, h) = self.pixels.expect_px();
        if w == 0 || h == 0 {
            return (0, 0);
        }
        let pw = (w as f32 * self.scale_factor).round().max(2.0) as u32;
        let ph = (h as f32 * self.scale_factor).round().max(2.0) as u32;
        (
            pw.min(u32::from(u16::MAX)) as u16,
            ph.min(u32::from(u16::MAX)) as u16,
        )
    }

    fn scale_pct(&self) -> u16 {
        (self.scale_factor * 100.0).round().clamp(50.0, 400.0) as u16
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
        if let Some(app_id) = self
            .mailbox
            .latest_meta_app_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if app_id != self.meta.app_id {
                self.meta.app_id = app_id;
                changed = true;
            }
        }
        if let Some(shape) = self
            .mailbox
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if self.cursor_shape.as_ref().map(|s| s.hash) != Some(shape.hash) {
                self.cursor_shape = Some(shape);
                changed = true;
            }
        }
        if !self
            .mailbox
            .pending_monitors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            changed = true;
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
                        range: super::nv12_color_range(color_info),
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
                self.last_configure_logical = (configure.width, configure.height);
                let (pw, ph) = self.physical_configure_dims();
                self.send_ctrl(PairedControlMsg::Configure {
                    serial: configure.serial.0,
                    width: pw,
                    height: ph,
                    target_hz: self.last_pace_hz_sent.unwrap_or(60),
                    max_kbps: self.max_kbps,
                    scale_pct: self.scale_pct(),
                });
            }
            CompositorMessage::Visibility { visible, .. } => {
                if self.last_visible_sent != Some(visible) {
                    self.last_visible_sent = Some(visible);
                    if !visible {
                        self.send_ctrl(PairedControlMsg::ReleaseKeys);
                    }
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
                let mapped = self.map_pointer_event(event);
                self.send_ctrl(PairedControlMsg::Input { event: mapped });
            }
            CompositorMessage::CloseRequested { .. } => {
                self.send_ctrl(PairedControlMsg::ReleaseKeys);
                self.send_ctrl(PairedControlMsg::Close);
                self.closed = true;
                self.unregister_emitted = true;
                if let Some(active) = self.active_gpu_lease.take() {
                    self.retired_gpu_leases.push(active);
                }
            }
            CompositorMessage::Focus { focused: false, .. } => {
                self.send_ctrl(PairedControlMsg::ReleaseKeys);
            }
            CompositorMessage::Focus { focused: true, .. } => {}
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        let mut desc = self.pixels.external_texture()?;
        if let Some((_, _, exp_w, exp_h)) = self.fitted_video_rect(desc.width, desc.height) {
            desc.expect_px = (exp_w, exp_h);
        }
        Some(desc)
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
        let (pw, ph) = self.physical_configure_dims();
        if pw > 0 && ph > 0 {
            self.send_ctrl(PairedControlMsg::Configure {
                serial: self.last_configure_serial,
                width: pw,
                height: ph,
                target_hz: hz,
                max_kbps: self.max_kbps,
                scale_pct: self.scale_pct(),
            });
        }
    }

    fn set_scale_factor(&mut self, scale: f32) {
        RemoteMediaProvider::set_scale_factor(self, scale);
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::{Modifiers, MouseButton, SurfaceInput};
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;
    use crate::media::RawBgraCodec;

    #[test]
    fn media_ctrl_channel_orders_release_keys_after_sent_inputs_and_drops_unsent_presses() {
        let ch = MediaCtrlChannel::default();
        // Queue a key release (should survive) and a key press (should be dropped on ReleaseKeys).
        ch.push(PairedControlMsg::Input {
            event: SurfaceInput::Key {
                key: "a".to_owned(),
                code: Some("KeyA".to_owned()),
                text: None,
                pressed: false,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        ch.push(PairedControlMsg::Input {
            event: SurfaceInput::Key {
                key: "b".to_owned(),
                code: Some("KeyB".to_owned()),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        ch.push(PairedControlMsg::ReleaseKeys);

        let first = ch.pop().expect("first");
        assert!(matches!(
            first,
            PairedControlMsg::Input {
                event: SurfaceInput::Key { pressed: false, .. }
            }
        ));
        let second = ch.pop().expect("second");
        assert_eq!(second, PairedControlMsg::ReleaseKeys);
    }

    #[test]
    fn remote_media_provider_aspect_fits_video_and_maps_pointer_coordinates_accurately() {
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let mut peer_ctrl_r = peer_ctrl.try_clone().expect("clone");
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(1),
            10,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "test-desk".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("provider");

        // Simulate a narrow tall Stage column (600x1000 logical) receiving a 1280x720 desktop.
        *provider
            .mailbox
            .desk_geometry
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((1280, 720));
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(1),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 600.0,
                height: 1000.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });

        let (fit_w, fit_h, exp_w, exp_h) = provider.fitted_video_rect(1280, 720).expect("fit");
        assert!((fit_w - 600.0).abs() < 0.01);
        assert!((fit_h - 337.5).abs() < 0.01);
        assert_eq!(exp_w, 1280);
        assert_eq!(exp_h, 2133);

        // Clicking center of fitted video (300, 168.75) must map to exact desktop center (640, 360).
        let mapped = provider.map_pointer_event(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 300.0,
            y: 168.75,
            mods: Modifiers::default(),
        });
        match mapped {
            SurfaceInput::PointerButton { x, y, .. } => {
                assert!((x - 640.0).abs() < 0.1, "expected x=640, got {x}");
                assert!((y - 360.0).abs() < 0.1, "expected y=360, got {y}");
            }
            other => panic!("unexpected event {other:?}"),
        }

        // Focus(false) must send ReleaseKeys over ctrl_fd.
        provider.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(1),
            focused: false,
        });
        let msg1 = read_ctrl_msg(&mut peer_ctrl_r).expect("Configure");
        assert!(matches!(msg1, PairedControlMsg::Configure { .. }));
        let msg2 = read_ctrl_msg(&mut peer_ctrl_r).expect("ReleaseKeys");
        assert_eq!(msg2, PairedControlMsg::ReleaseKeys);
    }

    #[test]
    fn remote_media_provider_queues_sibling_monitors_and_updates_app_id() {
        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let woken = Arc::new(AtomicBool::new(false));
        let woken_c = Arc::clone(&woken);

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(2),
            11,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(move || woken_c.store(true, Ordering::Release)),
        )
        .expect("provider");
        provider.set_remote_host("workstation".to_owned());

        let hello = PairedControlMsg::Hello {
            session_id: 1,
            meta: SurfaceMeta {
                title: "workstation monitor 1".to_owned(),
                app_id: "glyph.desk".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            codec_id: CodecId::Raw.to_u8(),
            color_info: crate::media::MediaColorInfo::default().to_u8(),
            width: 2560,
            height: 1440,
        };
        write_ctrl_msg(&mut peer_ctrl, &hello).expect("write hello");
        let sibling = DeskMonitorSpec {
            index: 1,
            label: "workstation monitor 2".to_owned(),
            capability: "stage.desk.mon.99.1/v1".to_owned(),
            width: 1920,
            height: 1080,
            x: 2560,
            y: 360,
        };
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::DeskMonitors {
                monitors: vec![sibling.clone()],
            },
        )
        .expect("write desk monitors");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            let _ = provider.drain_mailbox();
            got.extend(provider.take_pending_monitors());
            if !got.is_empty() && provider.app_id() == "glyph.desk" {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(woken.load(Ordering::Acquire));
        assert_eq!(provider.remote_host(), Some("workstation"));
        assert_eq!(provider.app_id(), "glyph.desk");
        assert_eq!(got, vec![sibling]);

        // CursorShape decodes RGBA and clamps hotspot cleanly; 0x0 hides cursor.
        let rgba = vec![0xffu8; 4 * 4 * 4];
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::CursorShape {
                hash: 0xdead_beef,
                width: 4,
                height: 4,
                hotspot_x: 2,
                hotspot_y: 9,
                rgba_b64: crate::media::base64_encode(&rgba),
            },
        )
        .expect("write cursor shape");
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline2 {
            let _ = provider.drain_mailbox();
            if provider.cursor_shape().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let shape = provider.cursor_shape().expect("cursor shape");
        assert_eq!(shape.hash, 0xdead_beef);
        assert_eq!((shape.width, shape.height), (4, 4));
        assert_eq!((shape.hotspot_x, shape.hotspot_y), (2, 3));
        assert_eq!(shape.rgba.len(), 64);
    }

    #[test]
    fn remote_media_provider_resends_configure_on_scale_change_and_skips_zero_pace_configure() {
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let mut peer_ctrl_r = peer_ctrl.try_clone().expect("clone");
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_millis(120)))
            .unwrap();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(3),
            12,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.virtual/v1".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("provider");

        // Before first layout Configure, expect_px is (0,0); set_target_pace_hz must NOT send
        // a bogus 2x2 Configure (m10).
        provider.set_target_pace_hz(120);
        assert!(
            read_ctrl_msg(&mut peer_ctrl_r).is_err(),
            "set_target_pace_hz before first layout must not emit a 2x2 Configure"
        );

        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(3),
            configure: WindowConfigure {
                serial: ConfigureSerial(7),
                width: 1200.0,
                height: 800.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        let msg1 = read_ctrl_msg(&mut peer_ctrl_r).expect("initial Configure");
        assert!(matches!(
            msg1,
            PairedControlMsg::Configure {
                width: 1200,
                height: 800,
                scale_pct: 100,
                ..
            }
        ));

        // Moving to a 2x Retina monitor must immediately re-send Configure with doubled physical
        // pixels and scale_pct = 200 (D13).
        provider.set_scale_factor(2.0);
        let msg2 = read_ctrl_msg(&mut peer_ctrl_r).expect("scale-change Configure");
        assert!(matches!(
            msg2,
            PairedControlMsg::Configure {
                width: 2400,
                height: 1600,
                scale_pct: 200,
                ..
            }
        ));
    }

    #[test]
    fn remote_media_provider_filters_and_caps_desk_monitors() {
        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(4),
            13,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("provider");

        // Mix malicious non-desk capabilities, duplicates, and >8 valid entries (D15).
        let mut monitors = vec![
            DeskMonitorSpec {
                index: 0,
                label: "evil".to_owned(),
                capability: "agent.exec/v1".to_owned(),
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
            },
            DeskMonitorSpec {
                index: 1,
                label: "ws".to_owned(),
                capability: "stage.desk.mon 1/v1".to_owned(),
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
            },
        ];
        for i in 1..=12u16 {
            monitors.push(DeskMonitorSpec {
                index: i,
                label: format!("mon {i}"),
                capability: format!("stage.desk.mon.1.{i}/v1"),
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
            });
        }
        // Duplicate of mon 1 must be ignored.
        monitors.push(DeskMonitorSpec {
            index: 1,
            label: "dup".to_owned(),
            capability: "stage.desk.mon.1.1/v1".to_owned(),
            width: 1920,
            height: 1080,
            x: 0,
            y: 0,
        });

        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::DeskMonitors { monitors }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = Vec::new();
        while Instant::now() < deadline {
            let _ = provider.drain_mailbox();
            got.extend(provider.take_pending_monitors());
            if !got.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got.len(), MAX_DESK_MONITORS);
        assert!(got
            .iter()
            .all(|s| s.capability.starts_with("stage.desk.") && !s.capability.contains(' ')));
    }
}
