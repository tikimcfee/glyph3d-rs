//! [`RemoteMediaProvider`]: per-GOP video surface provider backed by split `(ctrl_fd, data_fd)`
//! streams from `<bus_dir>/data.sock`, [`MediaGopReceiver`], and any [`MediaDecoder`].
//!
//! Off-thread dial, decode, and control writes:
//! - Connecting over `<bus_dir>/data.sock` (`connect_split_background`) runs strictly off the UI
//!   thread so Stage never stalls waiting on remote QUIC handshakes (`I5`).
//! - Outbound `ctrl_fd` and `data_fd` writes run on dedicated writer threads fed by bounded
//!   non-blocking channels so Stage's UI thread and `Drop` never block on a stalled peer, and any
//!   write timeout immediately closes the connection instead of leaving torn `[len][json]` frames.
//! - The data-plane reader thread reads `agent_dp_wire::DataFrame`s from `data_fd`, negotiates the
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
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{read_data_frame, write_data_frame, DataFrame, ResetDirection};
use glyph_compose::Nv12ColorRange;
use glyph_media::transport::{
    poll_fd_or_wake, poll_fd_or_wake_timeout, spawn_ctrl_writer, BoundedQueue, CtrlQueuePolicy,
    CtrlWriterConfig, PriorityCtrlQueue, SplitStreamCtl,
};
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, GpuSurfaceHandle, MouseButton,
    PixelFormat, PixelFrame, SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_ui::{truncate_with_ellipsis, ThemeTokens, UiDrawList};
use glyph_wm::SurfaceId;
use local_sock::pipe::SelfPipe;

use crate::input::RemoteModifiers;
use crate::providers::pixels::{AckMode, PixelSurface, SurfaceLifecycle};

use super::disconnected_ui::{
    build_disconnected_media_card, DisconnectedMediaModel, MEDIA_CLOSE_HIT_ID,
    MEDIA_RECONNECT_HIT_ID,
};
use super::fence::SurfaceLease;
use super::wire::{
    read_ctrl_msg, DeskMonitorSpec, GopStreamHeader, MediaGopReceiver, PairedControlMsg,
    ERR_STALE_GOP, MAX_CTRL_MSG_BYTES,
};
use super::{create_media_decoder, CodecId, DecodedSurface, MediaDecoder};

/// Bounded write timeout on the dedicated background `ctrl_fd` / `data_fd` writer threads.
const MEDIA_SOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Bounded drain window on `ctrl_fd` after `data_fd` closes (or `ctrl_fd` writes fail) so a
/// structured `PairedControlMsg::Close { reason }` traveling across an independent QUIC stream
/// still arrives without hanging teardown on a silent peer.
const MEDIA_CTRL_POST_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap on non-`Close` control frames drained after `ctl.is_closed()` so a chatty peer cannot keep
/// the detached session thread alive indefinitely while a disconnected card stays open.
const MAX_POST_CLOSE_CTRL_FRAMES: usize = 8;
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
/// Maximum displayed character length for a sanitized remote-host close reason.
const MAX_HOST_CLOSE_REASON_CHARS: usize = 240;

/// Host-side action requested by interacting with a disconnected [`RemoteMediaProvider`] card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteMediaAction {
    Reconnect,
    Close,
}

/// Layout and session parameters carried across an in-place reconnect on the same `SurfaceId`.
#[derive(Clone, Debug)]
pub(crate) struct RemoteMediaCarryover {
    pub(crate) title: String,
    pub(crate) configure_serial: u64,
    pub(crate) logical_size: (f32, f32),
    pub(crate) scale_factor: f32,
    pub(crate) pace_hz: Option<u16>,
    pub(crate) visible: Option<bool>,
    pub(crate) focused: bool,
    pub(crate) max_kbps: u32,
}

fn is_disallowed_reason_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn sanitize_host_close_reason(reason: Option<String>) -> String {
    let Some(raw) = reason else {
        return "the remote host ended the session".to_owned();
    };
    let cleaned: String = raw
        .chars()
        .map(|c| if is_disallowed_reason_char(c) { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "the remote host ended the session".to_owned();
    }
    let truncated = truncate_with_ellipsis(&collapsed, MAX_HOST_CLOSE_REASON_CHARS);
    format!("remote host: {truncated}")
}

/// Validate that a sibling monitor capability advertised via `DeskMonitors` is strictly scoped
/// to `stage.desk.*` with printable ASCII characters only (`D15`).
fn is_valid_desk_monitor_capability(cap: &str) -> bool {
    cap.starts_with("stage.desk.") && cap.len() <= 128 && cap.bytes().all(|b| b.is_ascii_graphic())
}

/// Validate that a per-session RT audio capability advertised via `AudioEndpoint` is strictly
/// scoped to `stage.app.<id>.rt/v1` or `stage.desk.rt/v1` with printable ASCII characters only.
fn is_valid_audio_endpoint_capability(cap: &str) -> bool {
    let valid_scope = cap == crate::media::CAP_DESK_RT
        || (cap.starts_with(crate::media::CAP_APP_PREFIX) && cap.ends_with(".rt/v1"));
    valid_scope && cap.len() <= 128 && cap.bytes().all(|b| b.is_ascii_graphic())
}

struct SharedMailbox {
    latest_surface: Mutex<Option<DecodedSurface>>,
    latest_meta_title: Mutex<Option<String>>,
    latest_meta_app_id: Mutex<Option<String>>,
    hello_codec: Mutex<Option<CodecId>>,
    desk_geometry: Mutex<Option<(u16, u16)>>,
    latest_cursor_shape: Mutex<Option<RemoteCursorShape>>,
    pending_monitors: Mutex<Vec<DeskMonitorSpec>>,
    audio_endpoint: Mutex<Option<String>>,
    last_good_gop: AtomicU32,
    reveal_pending: AtomicBool,
    /// Why the stream ended, recorded once by whichever thread saw it end first.
    close_reason: Mutex<Option<String>>,
    /// Flipped to `true` when the remote host's structured `Close` reason supersedes an earlier
    /// socket-EOF aftermath reason.
    host_reason_updated: AtomicBool,
    closed: AtomicBool,
}

impl SharedMailbox {
    /// Mark the stream closed. The first `reason` wins: later ones are its aftermath.
    fn close(&self, reason: impl Into<String>) {
        self.close_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| reason.into());
        self.closed.store(true, Ordering::Release);
    }

    /// The host said goodbye (with an optional structured error reason). This beats a reason
    /// already there: the host shuts both sockets as it goes, and the data reader can notice that
    /// first.
    fn close_by_host(&self, reason: Option<String>) {
        *self.close_reason.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(sanitize_host_close_reason(reason));
        self.host_reason_updated.store(true, Ordering::Release);
        self.closed.store(true, Ordering::Release);
    }
}

struct MediaCtrlPolicy;

/// Whether the remote is left wrong for good when this input message is lost.
fn must_arrive(msg: &PairedControlMsg) -> bool {
    matches!(
        msg,
        PairedControlMsg::ReleaseKeys
            | PairedControlMsg::PointerMode { .. }
            | PairedControlMsg::Input {
                event: SurfaceInput::Key { pressed: false, .. }
                    | SurfaceInput::PointerButton { pressed: false, .. }
            }
    )
}

impl CtrlQueuePolicy<PairedControlMsg> for MediaCtrlPolicy {
    fn is_close(msg: &PairedControlMsg) -> bool {
        matches!(msg, PairedControlMsg::Close { .. })
    }

    fn close_msg() -> PairedControlMsg {
        PairedControlMsg::close()
    }

    fn encode_json(msg: &PairedControlMsg) -> serde_json::Result<Vec<u8>> {
        msg.to_json_vec()
    }

    fn enqueue(
        control: &mut VecDeque<PairedControlMsg>,
        input: &mut VecDeque<PairedControlMsg>,
        msg: PairedControlMsg,
    ) {
        match msg {
            PairedControlMsg::ReleaseKeys => {
                // Drop any unsent press events queued ahead of focus loss and append `ReleaseKeys`
                // strictly in FIFO order behind already-sent inputs (0 stuck keys!).
                input.retain(|m| {
                    !matches!(
                        m,
                        PairedControlMsg::Input {
                            event: SurfaceInput::Key { pressed: true, .. }
                                | SurfaceInput::PointerButton { pressed: true, .. }
                                | SurfaceInput::PointerMotion { .. }
                        } | PairedControlMsg::PointerDelta { .. }
                            | PairedControlMsg::ReleaseKeys
                    )
                });
                input.push_back(PairedControlMsg::ReleaseKeys);
            }
            msg @ (PairedControlMsg::Input { .. }
            | PairedControlMsg::PointerMode { .. }
            | PairedControlMsg::PointerDelta { .. }) => {
                match (input.back_mut(), &msg) {
                    (
                        Some(PairedControlMsg::Input {
                            event: last @ SurfaceInput::PointerMotion { .. },
                        }),
                        PairedControlMsg::Input {
                            event: event @ SurfaceInput::PointerMotion { .. },
                        },
                    ) => {
                        *last = event.clone();
                        return;
                    }
                    // Movements add up: one dropped would turn a game's camera less.
                    (
                        Some(PairedControlMsg::PointerDelta {
                            dx: sum_x,
                            dy: sum_y,
                        }),
                        PairedControlMsg::PointerDelta { dx, dy },
                    ) => {
                        *sum_x += dx;
                        *sum_y += dy;
                        return;
                    }
                    _ => {}
                }
                if input.len() >= MEDIA_INPUT_QUEUE_CAP {
                    make_room(input);
                }
                input.push_back(msg);
            }
            other => {
                // Coalesce latest-wins control frames when saturated so control never grows
                // unboundedly under a stalled peer.
                if control.len() >= MEDIA_CTRL_QUEUE_CAP {
                    let evicted = match &other {
                        PairedControlMsg::Configure { .. } => control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Configure { .. })),
                        PairedControlMsg::Visibility { .. } => control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Visibility { .. })),
                        PairedControlMsg::Pli { .. } => control
                            .iter()
                            .position(|m| matches!(m, PairedControlMsg::Pli { .. })),
                        _ => None,
                    };
                    if let Some(pos) = evicted {
                        control.remove(pos);
                    } else {
                        control.pop_front();
                    }
                }
                control.push_back(other);
            }
        }
    }
}

/// Drop what the remote misses least from a full input queue: a move to a point, since a later
/// one replaces it; else a movement, added to the next so the sum still arrives (past what was
/// between them, which a link stalled for this long has made late anyway); else a press.
/// Never what [`must_arrive`]: presses bound how many of those there can be.
fn make_room(input: &mut VecDeque<PairedControlMsg>) {
    let is_motion = |m: &PairedControlMsg| {
        matches!(
            m,
            PairedControlMsg::Input {
                event: SurfaceInput::PointerMotion { .. }
            }
        )
    };
    if let Some(pos) = input.iter().position(is_motion) {
        input.remove(pos);
        return;
    }
    let mut deltas = input
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m, PairedControlMsg::PointerDelta { .. }))
        .map(|(i, _)| i);
    if let (Some(first), Some(next)) = (deltas.next(), deltas.next()) {
        if let Some(PairedControlMsg::PointerDelta { dx, dy }) = input.remove(first) {
            if let Some(PairedControlMsg::PointerDelta {
                dx: sum_x,
                dy: sum_y,
            }) = input.get_mut(next - 1)
            {
                *sum_x += dx;
                *sum_y += dy;
            }
        }
        return;
    }
    let press = |m: &PairedControlMsg| {
        !must_arrive(m) && !matches!(m, PairedControlMsg::PointerDelta { .. })
    };
    if let Some(pos) = input.iter().position(press) {
        input.remove(pos);
    }
}

type MediaCtrlChannel = PriorityCtrlQueue<PairedControlMsg, MediaCtrlPolicy>;
type MediaDataChannel = BoundedQueue<DataFrame>;

/// Default maximum video bitrate ceiling (`20 Mbps`) requested from remote media hosts in
/// `PairedControlMsg::Configure { max_kbps }`.
pub const DEFAULT_MEDIA_MAX_KBPS: u32 = 20_000;

/// Remote per-GOP media provider bridging split `(ctrl_fd, data_fd)` + [`MediaDecoder`] into
/// Stage's render pipeline with 1-slot latest-wins mailbox and GPU fence retirement.
pub struct RemoteMediaProvider {
    surface_id: SurfaceId,
    label: String,
    remote_host: Option<String>,
    reconnect_target: Option<(String, String)>,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    ctrl_outbound: Arc<MediaCtrlChannel>,
    data_outbound: Arc<MediaDataChannel>,
    ctl: Arc<SplitStreamCtl>,
    wake_pipe: Arc<SelfPipe>,
    ctrl_wake_pipe: Arc<SelfPipe>,
    mailbox: Arc<SharedMailbox>,
    pending_nv12: Option<PendingNv12Frame>,
    pending_gpu: Option<(GpuSurfaceHandle, SurfaceLease)>,
    cursor_shape: Option<RemoteCursorShape>,
    pane_cursor: Option<glyph_port::PaneCursor>,
    cursor_shape_dirty: bool,
    audio_endpoint: Option<String>,
    in_flight_gpu_lease: Option<SurfaceLease>,
    active_gpu_lease: Option<SurfaceLease>,
    retired_gpu_leases: Vec<SurfaceLease>,
    last_visible_sent: Option<bool>,
    last_focused: bool,
    modifiers: RemoteModifiers,
    pointer_relative: bool,
    last_pace_hz_sent: Option<u16>,
    last_configure_serial: u64,
    last_configure_logical: (f32, f32),
    scale_factor: f32,
    max_kbps: u32,
    lifecycle: SurfaceLifecycle,
    /// Set when the stream ended on its own, until [`Self::take_close_reason`] reports it.
    close_reason: Option<String>,
    /// Persistent failure reason displayed in-place on the disconnected pane card until the user
    /// reconnects or explicitly closes the pane.
    disconnected_reason: Option<String>,
    needs_gpu_unregister: bool,
    disconnected_ui: Option<Arc<UiDrawList>>,
    disconnected_ui_dirty: bool,
    disconnected_ui_size: (u32, u32),
    disconnected_ui_theme: Option<ThemeTokens>,
    hovered_hit: Option<&'static str>,
    pending_action: Option<RemoteMediaAction>,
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
        let ctrl_outbound = Arc::new(MediaCtrlChannel::new());
        let data_outbound = Arc::new(MediaDataChannel::new(MEDIA_DATA_OUT_CAP));
        let ctl = SplitStreamCtl::new();
        let wake_pipe =
            Arc::new(SelfPipe::new().map_err(|e| format!("create media reveal wake pipe: {e}"))?);
        let ctrl_wake_pipe =
            Arc::new(SelfPipe::new().map_err(|e| format!("create media ctrl wake pipe: {e}"))?);
        let mailbox = Arc::new(SharedMailbox {
            latest_surface: Mutex::new(None),
            latest_meta_title: Mutex::new(None),
            latest_meta_app_id: Mutex::new(None),
            hello_codec: Mutex::new(None),
            desk_geometry: Mutex::new(None),
            latest_cursor_shape: Mutex::new(None),
            pending_monitors: Mutex::new(Vec::new()),
            audio_endpoint: Mutex::new(None),
            last_good_gop: AtomicU32::new(0),
            reveal_pending: AtomicBool::new(false),
            close_reason: Mutex::new(None),
            host_reason_updated: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });

        let bg_ctrl_out = Arc::clone(&ctrl_outbound);
        let bg_data_out = Arc::clone(&data_outbound);
        let bg_ctl = Arc::clone(&ctl);
        let bg_wake_pipe = Arc::clone(&wake_pipe);
        let bg_ctrl_wake_pipe = Arc::clone(&ctrl_wake_pipe);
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
                        bg_mailbox.close(format!("dial failed: {err}"));
                        bg_ctl.mark_closed();
                        bg_ctrl_out.close();
                        bg_data_out.close();
                        bg_wake();
                        return;
                    }
                };
                if bg_ctl.is_shutdown() {
                    let _ = ctrl_fd.shutdown(Shutdown::Both);
                    let _ = data_fd.shutdown(Shutdown::Both);
                    return;
                }
                let (mut ctrl_reader, ctrl_writer, ctrl_ctl) = match (
                    ctrl_fd.try_clone(),
                    ctrl_fd.try_clone(),
                    ctrl_fd.try_clone(),
                ) {
                    (Ok(r), Ok(w), Ok(c)) => (r, w, c),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        log::warn!("glyph-host: clone media ctrl_fd for {bg_label}: {e}");
                        bg_mailbox.close(format!("clone ctrl_fd: {e}"));
                        bg_ctl.mark_closed();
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
                        bg_mailbox.close(format!("clone data_fd: {e}"));
                        bg_ctl.mark_closed();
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

                if !bg_ctl.install_pair(ctrl_ctl, data_ctl) {
                    return;
                }

                // Dedicated ctrl_fd writer thread: sole writer to `ctrl_fd`; any write error or
                // timeout immediately closes the stream so `[len][json]` framing is never torn.
                let cw_data_out = Arc::clone(&bg_data_out);
                let cw_mailbox = Arc::clone(&bg_mailbox);
                let cw_wake_pipe = Arc::clone(&bg_wake_pipe);
                let cw_ctrl_wake_pipe = Arc::clone(&bg_ctrl_wake_pipe);
                let ctrl_w_join = spawn_ctrl_writer(
                    CtrlWriterConfig {
                        thread_name: format!("stage-media-cw-{sid_num}"),
                        log_tag: "glyph-host: media",
                        max_msg_bytes: MAX_CTRL_MSG_BYTES,
                    },
                    ctrl_writer,
                    Arc::clone(&bg_ctrl_out),
                    Arc::clone(&bg_ctl),
                    move || {
                        cw_mailbox.close("control channel write failed");
                        cw_data_out.close();
                        cw_wake_pipe.signal();
                        cw_ctrl_wake_pipe.signal();
                    },
                    Arc::clone(&bg_wake),
                );

                // Dedicated data_fd writer thread (StreamReset replies).
                let dw_out = Arc::clone(&bg_data_out);
                let dw_ctl = Arc::clone(&bg_ctl);
                let data_w_join = thread::Builder::new()
                    .name(format!("stage-media-dw-{sid_num}"))
                    .spawn(move || {
                        while let Some(frame) = dw_out.pop() {
                            if dw_ctl.is_shutdown() {
                                break;
                            }
                            if write_data_frame(&mut data_writer, &frame).is_err() {
                                break;
                            }
                        }
                    })
                    .ok();

                // Dedicated ctrl_fd reader thread (`Hello` title + codec validation, `Close`).
                // Live sessions wait without an artificial read timeout; once `ctl.is_closed()`
                // flips (e.g. `data_fd` EOF or `ctrl_fd` write error), the reader enters a
                // bounded drain window (`MEDIA_CTRL_POST_CLOSE_DRAIN_TIMEOUT` /
                // `MAX_POST_CLOSE_CTRL_FRAMES`) so an in-flight `PairedControlMsg::Close { reason }`
                // arriving on the independent control stream still upgrades the disconnected card
                // without hanging teardown on a silent or chatty peer.
                let auto_select = fixed_decoder.is_none();
                let cr_mailbox = Arc::clone(&bg_mailbox);
                let cr_ctrl_out = Arc::clone(&bg_ctrl_out);
                let cr_data_out = Arc::clone(&bg_data_out);
                let cr_ctl = Arc::clone(&bg_ctl);
                let cr_wake_pipe = Arc::clone(&bg_wake_pipe);
                let cr_ctrl_wake_pipe = Arc::clone(&bg_ctrl_wake_pipe);
                let cr_wake = Arc::clone(&bg_wake);
                let cr_label = bg_label.clone();
                let ctrl_r_join = thread::Builder::new()
                    .name(format!("stage-media-ctrl-{sid_num}"))
                    .spawn(move || {
                        let mut post_close_deadline: Option<Instant> = None;
                        let mut post_close_frames: usize = 0;
                        loop {
                            if cr_ctl.is_shutdown() {
                                break;
                            }
                            let poll_timeout = if cr_ctl.is_closed() {
                                let deadline = *post_close_deadline.get_or_insert_with(|| {
                                    Instant::now() + MEDIA_CTRL_POST_CLOSE_DRAIN_TIMEOUT
                                });
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero()
                                    || post_close_frames >= MAX_POST_CLOSE_CTRL_FRAMES
                                {
                                    break;
                                }
                                let _ = ctrl_reader.set_read_timeout(Some(remaining));
                                Some(remaining)
                            } else {
                                None
                            };
                            let ready = match poll_fd_or_wake_timeout(
                                ctrl_reader.as_raw_fd(),
                                cr_ctrl_wake_pipe.read_fd(),
                                poll_timeout,
                            ) {
                                Ok(r) => r,
                                Err(e) => {
                                    cr_mailbox.close(format!("poll media control channel: {e}"));
                                    cr_ctrl_out.close();
                                    cr_data_out.close();
                                    cr_ctl.mark_closed_and_shutdown();
                                    cr_wake_pipe.signal();
                                    cr_wake();
                                    break;
                                }
                            };
                            if ready.wake_ready {
                                cr_ctrl_wake_pipe.drain();
                                if cr_ctl.is_shutdown() {
                                    break;
                                }
                            }
                            if !ready.data_ready {
                                if cr_ctl.is_closed()
                                    && post_close_deadline.is_some_and(|d| Instant::now() >= d)
                                {
                                    break;
                                }
                                continue;
                            }
                            if cr_ctl.is_closed() {
                                let deadline = *post_close_deadline.get_or_insert_with(|| {
                                    Instant::now() + MEDIA_CTRL_POST_CLOSE_DRAIN_TIMEOUT
                                });
                                let remaining = deadline.saturating_duration_since(Instant::now());
                                if remaining.is_zero()
                                    || post_close_frames >= MAX_POST_CLOSE_CTRL_FRAMES
                                {
                                    break;
                                }
                                let _ = ctrl_reader.set_read_timeout(Some(remaining));
                            }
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
                                        let _ = cr_ctrl_out.push(PairedControlMsg::close_with_reason(
                                            Some(format!("unsupported codec {cid:?}: {err}")),
                                        ));
                                        cr_mailbox.close(format!("unsupported codec {cid:?}: {err}"));
                                        cr_ctrl_out.close();
                                        cr_data_out.close();
                                        cr_ctl.mark_closed_and_shutdown();
                                        cr_wake_pipe.signal();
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
                            Ok(PairedControlMsg::AudioEndpoint { capability }) => {
                                if is_valid_audio_endpoint_capability(&capability) {
                                    *cr_mailbox
                                        .audio_endpoint
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) = Some(capability);
                                    cr_wake();
                                } else {
                                    log::warn!(
                                        "glyph-host: ignoring invalid AudioEndpoint capability {capability:?}"
                                    );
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
                            Ok(PairedControlMsg::Close { reason }) => {
                                cr_mailbox.close_by_host(reason);
                                cr_ctrl_out.close();
                                cr_data_out.close();
                                cr_ctl.mark_closed_and_shutdown();
                                cr_wake_pipe.signal();
                                cr_wake();
                                break;
                            }
                            Err(e) => {
                                cr_mailbox.close(format!("control channel lost: {e}"));
                                cr_ctrl_out.close();
                                cr_data_out.close();
                                cr_ctl.mark_closed_and_shutdown();
                                cr_wake_pipe.signal();
                                cr_wake();
                                break;
                            }
                            Ok(_) => {}
                        }
                            if cr_ctl.is_closed() {
                                post_close_frames += 1;
                                if post_close_frames >= MAX_POST_CLOSE_CTRL_FRAMES {
                                    break;
                                }
                            }
                        }
                    })
                    .ok();

                // Data-plane reader & off-UI-thread decoder loop (event-driven `poll(2)` on
                // `[data_reader, wake_pipe]` so reveal recovery runs `MediaGopReceiver::on_reveal`
                // immediately with real SRTT and flushes stale decoder GOP refs — fixing A-B9!).
                let mut decoder = fixed_decoder;
                let mut receiver = MediaGopReceiver::new();
                loop {
                    if bg_ctl.is_shutdown() || bg_ctl.is_closed() {
                        break;
                    }
                    if bg_mailbox.reveal_pending.swap(false, Ordering::AcqRel) {
                        let pli = match decoder.as_deref_mut() {
                            Some(dec) => receiver.on_reveal(dec, Instant::now()),
                            None => receiver.on_reveal_no_decoder(Instant::now()),
                        };
                        if let Some(pli) = pli {
                            let _ = bg_ctrl_out.push(pli);
                        }
                    }

                    let ready = match poll_fd_or_wake(data_reader.as_raw_fd(), bg_wake_pipe.read_fd()) {
                        Ok(r) => r,
                        Err(e) => {
                            bg_mailbox.close(format!("poll media data channel: {e}"));
                            bg_ctl.mark_closed();
                            bg_wake();
                            break;
                        }
                    };
                    if ready.wake_ready {
                        bg_wake_pipe.drain();
                        if bg_ctl.is_shutdown() || bg_ctl.is_closed() {
                            break;
                        }
                        if bg_mailbox.reveal_pending.swap(false, Ordering::AcqRel) {
                            let pli = match decoder.as_deref_mut() {
                                Some(dec) => receiver.on_reveal(dec, Instant::now()),
                                None => receiver.on_reveal_no_decoder(Instant::now()),
                            };
                            if let Some(pli) = pli {
                                let _ = bg_ctrl_out.push(pli);
                            }
                        }
                    }
                    if !ready.data_ready {
                        continue;
                    }

                    let frame = match read_data_frame(&mut data_reader) {
                        Ok(f) => f,
                        Err(e) => {
                            bg_mailbox.close(format!("data channel lost: {e}"));
                            bg_ctl.mark_closed();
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
                                                direction: ResetDirection::Inbound,
                                                error_code: ERR_STALE_GOP,
                                            });
                                            bg_mailbox.close(format!(
                                                "unsupported stream codec {:?}: {err}",
                                                hdr.codec_id
                                            ));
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
                        // Before the first valid StreamNew or Hello codec arrives, keep receiver
                        // SRTT current from PathTelemetry without instantiating a bogus decoder.
                        if let DataFrame::PathTelemetry(t) = frame {
                            receiver.on_telemetry(t);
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

                bg_ctl.mark_closed();
                bg_ctrl_out.close();
                bg_data_out.close();
                bg_ctrl_wake_pipe.signal();
                if let Some(j) = ctrl_r_join {
                    let _ = j.join();
                }
                bg_ctl.shutdown_both();
                if let Some(j) = ctrl_w_join {
                    let _ = j.join();
                }
                if let Some(j) = data_w_join {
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
            reconnect_target: None,
            meta: SurfaceMeta {
                title,
                app_id: "glyph.remote-media".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            pixels: PixelSurface::new(texture_id, AckMode::NextFrame),
            ctrl_outbound,
            data_outbound,
            ctl,
            wake_pipe,
            ctrl_wake_pipe,
            mailbox,
            pending_nv12: None,
            pending_gpu: None,
            cursor_shape: None,
            pane_cursor: None,
            cursor_shape_dirty: false,
            audio_endpoint: None,
            in_flight_gpu_lease: None,
            active_gpu_lease: None,
            retired_gpu_leases: Vec::new(),
            last_visible_sent: None,
            last_focused: false,
            modifiers: RemoteModifiers::default(),
            pointer_relative: false,
            last_pace_hz_sent: None,
            last_configure_serial: 0,
            last_configure_logical: (0.0, 0.0),
            scale_factor: 1.0,
            max_kbps: DEFAULT_MEDIA_MAX_KBPS,
            lifecycle: SurfaceLifecycle::new(),
            close_reason: None,
            disconnected_reason: None,
            needs_gpu_unregister: false,
            disconnected_ui: None,
            disconnected_ui_dirty: false,
            disconnected_ui_size: (0, 0),
            disconnected_ui_theme: None,
            hovered_hit: None,
            pending_action: None,
            _session_thread: Some(session_thread),
        })
    }

    /// Borrow mutable access to the underlying `PixelSurface` bookkeeping.
    pub(crate) fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    /// Whether this media stream is still actively connected and open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        !self.lifecycle.is_closed() && self.disconnected_reason.is_none()
    }

    /// Whether this pane has entered the in-place disconnected state (retaining its window slot
    /// and showing the failure reason + Reconnect/Close controls).
    #[must_use]
    pub const fn is_disconnected(&self) -> bool {
        !self.lifecycle.is_closed() && self.disconnected_reason.is_some()
    }

    /// Persistent disconnect reason currently shown on the in-place disconnected card, if any.
    #[must_use]
    pub fn disconnected_reason(&self) -> Option<&str> {
        self.disconnected_reason.as_deref()
    }

    /// Record the `(host, capability)` pair used for in-place reconnection when this stream ends
    /// unexpectedly. Omit for ephemeral capabilities (such as sibling monitors `stage.desk.mon.*`).
    pub fn set_reconnect_target(&mut self, host: String, capability: String) {
        self.reconnect_target = Some((host, capability));
        if self.disconnected_reason.is_some() {
            self.disconnected_ui_dirty = true;
        }
    }

    /// Reconnection `(host, capability)` target, if this stream supports in-place reconnect.
    #[must_use]
    pub fn reconnect_target(&self) -> Option<(&str, &str)> {
        self.reconnect_target
            .as_ref()
            .map(|(host, cap)| (host.as_str(), cap.as_str()))
    }

    /// Whether the disconnected card should offer a `Reconnect` action.
    #[must_use]
    pub const fn can_reconnect(&self) -> bool {
        self.reconnect_target.is_some()
    }

    /// Mark this replacement provider as already registered on its existing `SurfaceId`.
    pub fn mark_already_registered(&mut self) {
        self.lifecycle.mark_already_registered();
    }

    /// Snapshot layout/session state to carry across an in-place reconnect on the same `SurfaceId`.
    #[must_use]
    pub(crate) fn carryover(&self) -> RemoteMediaCarryover {
        RemoteMediaCarryover {
            title: self.meta.title.clone(),
            configure_serial: self.last_configure_serial,
            logical_size: self.last_configure_logical,
            scale_factor: self.scale_factor,
            pace_hz: self.last_pace_hz_sent,
            visible: self.last_visible_sent,
            focused: self.last_focused,
            max_kbps: self.max_kbps,
        }
    }

    /// Consume the one-shot flag requesting GPU texture unregistration and remote-cursor reset
    /// after entering the disconnected state.
    pub fn take_needs_gpu_unregister(&mut self) -> bool {
        std::mem::replace(&mut self.needs_gpu_unregister, false)
    }

    /// Consume any pending host-side action triggered from the disconnected card.
    pub fn take_pending_action(&mut self) -> Option<RemoteMediaAction> {
        self.pending_action.take()
    }

    /// Whether the disconnected UI card needs rebuilding/redrawing on the next frame.
    #[must_use]
    pub const fn is_ui_dirty(&self) -> bool {
        self.disconnected_ui_dirty
    }

    /// Update the disconnected card's displayed reason in-place (for example when a reconnect
    /// attempt cannot start before dialing).
    pub fn set_disconnected_error(&mut self, reason: String) {
        self.disconnected_reason = Some(reason);
        self.disconnected_ui_dirty = true;
    }

    fn disconnected_logical_size(&self) -> (f32, f32) {
        if self.last_configure_logical.0 > 0.0 && self.last_configure_logical.1 > 0.0 {
            self.last_configure_logical
        } else {
            let (ew, eh) = self.pixels.expect_px();
            (ew as f32, eh as f32)
        }
    }

    /// Rebuild the cached disconnected-stream card [`UiDrawList`] whenever the pane is
    /// disconnected and its size, hover state, reason, or Stage theme changed.
    pub fn sync_disconnected_ui(&mut self, theme: &ThemeTokens) {
        let Some(reason) = self.disconnected_reason.as_deref() else {
            self.disconnected_ui = None;
            self.disconnected_ui_dirty = false;
            return;
        };
        let (lw, lh) = self.disconnected_logical_size();
        let size_key = (lw.round().max(0.0) as u32, lh.round().max(0.0) as u32);
        let needs_rebuild = self.disconnected_ui.is_none()
            || self.disconnected_ui_dirty
            || self.disconnected_ui_size != size_key
            || self.disconnected_ui_theme.as_ref() != Some(theme);
        if !needs_rebuild {
            return;
        }
        let dl = build_disconnected_media_card(
            &DisconnectedMediaModel {
                title: &self.meta.title,
                label: &self.label,
                reason,
                can_reconnect: self.can_reconnect(),
                hovered_hit: self.hovered_hit,
            },
            (lw, lh),
            theme,
        );
        self.disconnected_ui = Some(Arc::new(dl));
        self.disconnected_ui_size = size_key;
        self.disconnected_ui_theme = Some(theme.clone());
        self.disconnected_ui_dirty = false;
    }

    /// Native `glyph-ui` draw list rendered in-place while disconnected (`None` while streaming).
    #[must_use]
    pub fn disconnected_ui_draw_list(&self) -> Option<Arc<UiDrawList>> {
        if !self.is_disconnected() {
            return None;
        }
        self.disconnected_ui.as_ref().map(Arc::clone)
    }

    fn hit_test_disconnected(&self, x: f32, y: f32) -> Option<&'static str> {
        match self
            .disconnected_ui
            .as_deref()
            .and_then(|dl| dl.hit_test(x, y))
        {
            Some(MEDIA_RECONNECT_HIT_ID) => Some(MEDIA_RECONNECT_HIT_ID),
            Some(MEDIA_CLOSE_HIT_ID) => Some(MEDIA_CLOSE_HIT_ID),
            _ => None,
        }
    }

    /// Whether surface-local `(x, y)` hovers a clickable control on the disconnected card.
    #[must_use]
    pub fn cursor_hint_at(&self, x: f32, y: f32) -> bool {
        self.is_disconnected() && self.hit_test_disconnected(x, y).is_some()
    }

    fn handle_disconnected_input(&mut self, event: SurfaceInput) {
        match event {
            SurfaceInput::PointerMotion { x, y, .. } => {
                let hit = self.hit_test_disconnected(x, y);
                if hit != self.hovered_hit {
                    self.hovered_hit = hit;
                    self.disconnected_ui_dirty = true;
                }
            }
            SurfaceInput::PointerLeave => {
                if self.hovered_hit.take().is_some() {
                    self.disconnected_ui_dirty = true;
                }
            }
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x,
                y,
                ..
            } => match self.hit_test_disconnected(x, y) {
                Some(MEDIA_RECONNECT_HIT_ID) if self.can_reconnect() => {
                    self.pending_action = Some(RemoteMediaAction::Reconnect);
                }
                Some(MEDIA_CLOSE_HIT_ID) => {
                    self.pending_action = Some(RemoteMediaAction::Close);
                }
                _ => {}
            },
            SurfaceInput::Key {
                key,
                code,
                pressed: true,
                repeat: false,
                mods,
                ..
            } => {
                let no_mods = !mods.ctrl && !mods.alt && !mods.super_key && !mods.shift;
                if no_mods && self.can_reconnect() {
                    let is_enter =
                        key == "Enter" || matches!(code.as_deref(), Some("Enter" | "NumpadEnter"));
                    let is_r = key.eq_ignore_ascii_case("r") || code.as_deref() == Some("KeyR");
                    if is_enter || is_r {
                        self.pending_action = Some(RemoteMediaAction::Reconnect);
                    }
                }
            }
            _ => {}
        }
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

    /// Dedicated per-session RT audio capability advertised by the host via
    /// [`PairedControlMsg::AudioEndpoint`] (e.g. `stage.app.<id>.rt/v1`), if any.
    #[must_use]
    pub fn audio_endpoint(&self) -> Option<&str> {
        self.audio_endpoint.as_deref()
    }

    /// Latest hardware cursor bitmap advertised by the remote desktop host, if any.
    #[must_use]
    pub fn cursor_shape(&self) -> Option<&RemoteCursorShape> {
        self.cursor_shape.as_ref()
    }

    /// Unified [`glyph_port::PaneCursor`] view of [`Self::cursor_shape`].
    #[must_use]
    pub fn pane_cursor(&self) -> Option<&glyph_port::PaneCursor> {
        self.pane_cursor.as_ref()
    }

    /// Consume and return whether a distinct remote cursor shape arrived during [`Self::drain_mailbox`].
    pub fn take_cursor_shape_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.cursor_shape_dirty, false)
    }

    /// Why the stream ended, once, when it ended without Stage closing the pane.
    pub fn take_close_reason(&mut self) -> Option<String> {
        self.close_reason.take()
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
        if self.is_open() && pw > 0 && ph > 0 {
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

    /// Current video bitrate ceiling (`kbps`) advertised to the remote host in
    /// `PairedControlMsg::Configure { max_kbps }`.
    #[must_use]
    pub const fn max_kbps(&self) -> u32 {
        self.max_kbps
    }

    /// Update the requested maximum video bitrate ceiling (`kbps`) and re-send
    /// `PairedControlMsg::Configure` **only** when the value actually changed and the stream
    /// already has a known layout size (`pw > 0 && ph > 0`, `m10`).
    ///
    /// Returns `true` iff `self.max_kbps` changed.
    pub fn set_max_kbps(&mut self, max_kbps: u32) -> bool {
        let clamped = max_kbps.max(1);
        if clamped == self.max_kbps {
            return false;
        }
        self.max_kbps = clamped;
        let (pw, ph) = self.physical_configure_dims();
        if self.is_open() && pw > 0 && ph > 0 {
            self.send_ctrl(PairedControlMsg::Configure {
                serial: self.last_configure_serial,
                width: pw,
                height: ph,
                target_hz: self.last_pace_hz_sent.unwrap_or(60),
                max_kbps: self.max_kbps,
                scale_pct: self.scale_pct(),
            });
        }
        true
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
        if !self.is_open() {
            return;
        }
        let _ = self.ctrl_outbound.push(msg);
    }

    /// Tell the host to release every key and button it holds for this stream.
    pub fn release_keys(&mut self) {
        self.modifiers.released_all();
        self.send_ctrl(PairedControlMsg::ReleaseKeys);
    }

    /// Whether the remote pointer moves by [`Self::move_pointer_by`] rather than to a point.
    #[must_use]
    pub const fn pointer_relative(&self) -> bool {
        self.pointer_relative
    }

    /// Switch between moving the remote pointer by amounts and moving it to points.
    pub fn set_pointer_relative(&mut self, relative: bool) {
        if self.pointer_relative != relative {
            self.pointer_relative = relative;
            self.send_ctrl(PairedControlMsg::PointerMode { relative });
        }
    }

    /// Move the remote pointer, while [`Self::pointer_relative`].
    pub fn move_pointer_by(&mut self, dx: f32, dy: f32) {
        if self.pointer_relative {
            self.send_ctrl(PairedControlMsg::PointerDelta { dx, dy });
        }
    }

    /// Whether the remote hides its pointer, as a game does while the mouse turns the camera.
    #[must_use]
    pub fn cursor_hidden(&self) -> bool {
        self.cursor_shape
            .as_ref()
            .is_some_and(|c| c.width == 0 || c.height == 0)
    }

    fn record_close_reason(&mut self, reason: String, force: bool) -> bool {
        let shown = self.mailbox.last_good_gop.load(Ordering::Acquire) > 0;
        let formatted = if shown {
            reason
        } else {
            format!("{reason} (before the first frame)")
        };
        if force || self.disconnected_reason.as_deref() != Some(formatted.as_str()) {
            self.close_reason = Some(formatted.clone());
            self.disconnected_reason = Some(formatted);
            self.disconnected_ui_dirty = true;
            return true;
        }
        false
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
                self.lifecycle.mark_title_dirty();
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
                self.lifecycle.mark_app_id_dirty();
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
                self.pane_cursor = Some(if shape.width == 0 || shape.height == 0 {
                    glyph_port::PaneCursor::Hidden
                } else {
                    glyph_port::PaneCursor::Image(glyph_port::CursorImage {
                        width: shape.width,
                        height: shape.height,
                        hotspot: (shape.hotspot_x, shape.hotspot_y),
                        rgba: shape.rgba.clone(),
                    })
                });
                self.cursor_shape = Some(shape);
                self.cursor_shape_dirty = true;
                changed = true;
            }
        }
        if let Some(ep) = self
            .mailbox
            .audio_endpoint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if self.audio_endpoint.as_deref() != Some(ep.as_str()) {
                self.audio_endpoint = Some(ep);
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
        if self.mailbox.closed.load(Ordering::Acquire) && self.is_open() {
            self.mailbox
                .host_reason_updated
                .store(false, Ordering::Release);
            let reason = self
                .mailbox
                .close_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_else(|| "no reason recorded".to_owned());
            changed |= self.record_close_reason(reason, true);
            self.modifiers.released_all();
            self.pointer_relative = false;
            self.pending_nv12 = None;
            self.pending_gpu = None;
            let _ = self.pixels.take_frame();
            self.pixels.cancel_pending_commit();
            if self.cursor_shape.take().is_some() {
                self.pane_cursor = None;
                self.cursor_shape_dirty = true;
            }
            let _ = self.audio_endpoint.take();
            if let Some(active) = self.active_gpu_lease.take() {
                self.retired_gpu_leases.push(active);
            }
            self.needs_gpu_unregister = true;
        } else if self.is_disconnected()
            && self
                .mailbox
                .host_reason_updated
                .swap(false, Ordering::AcqRel)
        {
            let reason = self
                .mailbox
                .close_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(reason) = reason {
                changed |= self.record_close_reason(reason, false);
            }
        }
        changed
    }

    /// Take any pending 2-plane NV12 CPU frame for `StageCompositor::upload_nv12_frame`.
    pub fn take_nv12_frame(&mut self) -> Option<PendingNv12Frame> {
        if !self.is_open() {
            self.pending_nv12 = None;
            return None;
        }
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

    /// Directly queue a `Hello`-derived `app_id` update into this provider's mailbox (for
    /// deterministic zero-socket tests of `UpdateMeta.app_id` propagation).
    #[cfg(test)]
    pub fn inject_meta_app_id_for_test(&self, app_id: String) {
        let mut slot = self
            .mailbox
            .latest_meta_app_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(app_id);
    }

    /// Directly queue a [`RemoteCursorShape`] into this provider's mailbox (for deterministic
    /// zero-socket tests of immediate cursor-shape refresh on the hovered output).
    #[cfg(test)]
    pub fn inject_cursor_shape_for_test(&self, shape: RemoteCursorShape) {
        let mut slot = self
            .mailbox
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(shape);
    }
}

impl Drop for RemoteMediaProvider {
    fn drop(&mut self) {
        self.ctrl_outbound.close();
        self.data_outbound.close();
        // `SplitStreamCtl` mutex is NEVER held across blocking I/O, so Drop returns immediately
        // even when a remote peer stopped reading `ctrl_fd`.
        self.ctl.request_shutdown();
        self.wake_pipe.signal();
        self.ctrl_wake_pipe.signal();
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
        self.lifecycle
            .poll_lifecycle(self.surface_id, &self.meta, &mut self.pixels)
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        if self.lifecycle.is_closed() {
            return;
        }
        if self.disconnected_reason.is_some() {
            match msg {
                CompositorMessage::Configure { configure, .. } => {
                    self.pixels.configure(&configure);
                    self.last_configure_serial = configure.serial.0;
                    self.last_configure_logical = (configure.width, configure.height);
                    self.disconnected_ui_dirty = true;
                }
                CompositorMessage::Visibility { visible, .. } => {
                    self.last_visible_sent = Some(visible);
                }
                CompositorMessage::CloseRequested { .. } => {
                    self.lifecycle.mark_closed_by_compositor();
                    self.disconnected_ui = None;
                    self.disconnected_ui_dirty = false;
                    if let Some(active) = self.active_gpu_lease.take() {
                        self.retired_gpu_leases.push(active);
                    }
                }
                CompositorMessage::Input { event, .. } => {
                    self.handle_disconnected_input(event);
                }
                CompositorMessage::Focus { focused, .. } => {
                    self.last_focused = focused;
                    self.modifiers.set_focused(focused);
                    if !focused {
                        self.modifiers.released_all();
                    }
                }
            }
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
                let was_hidden = self.last_visible_sent == Some(false);
                if self.last_visible_sent != Some(visible) {
                    self.last_visible_sent = Some(visible);
                    if !visible {
                        self.release_keys();
                    }
                    self.send_ctrl(PairedControlMsg::Visibility { visible });
                    if visible && was_hidden {
                        // Wake the decode thread immediately on false -> true transitions so
                        // `MediaGopReceiver::on_reveal` flushes stale decoder GOP refs and emits
                        // a PLI paced by real SRTT (A-B9).
                        self.mailbox.reveal_pending.store(true, Ordering::Release);
                        self.wake_pipe.signal();
                    }
                }
            }
            CompositorMessage::Input { event, .. } => {
                let (before, forward) = self.modifiers.admit(&event);
                for event in before {
                    self.send_ctrl(PairedControlMsg::Input { event });
                }
                if forward {
                    let mapped = self.map_pointer_event(event);
                    self.send_ctrl(PairedControlMsg::Input { event: mapped });
                }
            }
            CompositorMessage::CloseRequested { .. } => {
                self.release_keys();
                self.send_ctrl(PairedControlMsg::close());
                self.lifecycle.mark_closed_by_compositor();
                if let Some(active) = self.active_gpu_lease.take() {
                    self.retired_gpu_leases.push(active);
                }
            }
            CompositorMessage::Focus { focused, .. } => {
                self.last_focused = focused;
                self.modifiers.set_focused(focused);
                if !focused {
                    self.release_keys();
                }
            }
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        if !self.is_open() {
            return None;
        }
        let mut desc = self.pixels.external_texture()?;
        if let Some((_, _, exp_w, exp_h)) = self.fitted_video_rect(desc.width, desc.height) {
            desc.expect_px = (exp_w, exp_h);
        }
        Some(desc)
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        if !self.is_open() {
            let _ = self.pixels.take_frame();
            return None;
        }
        self.pixels.take_frame()
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        if !self.is_open() {
            self.pending_gpu = None;
            return None;
        }
        let (handle, lease) = self.pending_gpu.take()?;
        self.in_flight_gpu_lease = Some(lease);
        Some(handle)
    }

    fn set_target_pace_hz(&mut self, hz: u16) {
        if self.lifecycle.is_closed() || self.last_pace_hz_sent == Some(hz) {
            return;
        }
        self.last_pace_hz_sent = Some(hz);
        let (pw, ph) = self.physical_configure_dims();
        if self.is_open() && pw > 0 && ph > 0 {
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

    use super::super::wire::write_ctrl_msg;
    use super::*;
    use crate::media::RawBgraCodec;

    fn key_msg(pressed: bool) -> PairedControlMsg {
        PairedControlMsg::Input {
            event: SurfaceInput::Key {
                key: "a".to_owned(),
                code: Some("KeyA".to_owned()),
                text: None,
                pressed,
                repeat: false,
                mods: Modifiers::default(),
            },
        }
    }

    #[test]
    fn queued_movements_add_up_and_keep_their_place_among_keys_and_modes() {
        let ch = MediaCtrlChannel::new();
        let delta = |dx, dy| PairedControlMsg::PointerDelta { dx, dy };
        let relative = PairedControlMsg::PointerMode { relative: true };
        for msg in [
            relative.clone(),
            delta(1.0, 2.0),
            delta(3.0, -5.0),
            key_msg(true),
            delta(7.0, 0.0),
        ] {
            ch.push(msg);
        }
        let got: Vec<_> = (0..4).map(|_| ch.pop().expect("queued")).collect();
        assert_eq!(
            got,
            [relative, delta(4.0, -3.0), key_msg(true), delta(7.0, 0.0)]
        );
    }

    #[test]
    fn a_full_queue_still_delivers_the_whole_movement() {
        let ch = MediaCtrlChannel::new();
        let pairs = MEDIA_INPUT_QUEUE_CAP * 2;
        for _ in 0..pairs {
            ch.push(PairedControlMsg::PointerDelta { dx: 1.0, dy: -2.0 });
            ch.push(key_msg(true));
        }
        ch.push(PairedControlMsg::close());
        let (mut x, mut y, mut queued) = (0.0, 0.0, 0);
        while let Some(msg) = ch.pop() {
            match msg {
                PairedControlMsg::PointerDelta { dx, dy } => {
                    x += dx;
                    y += dy;
                }
                PairedControlMsg::Close { .. } => break,
                _ => {}
            }
            queued += 1;
        }
        assert!(queued <= MEDIA_INPUT_QUEUE_CAP, "{queued}");
        assert_eq!((x, y), (pairs as f32, -2.0 * pairs as f32));
    }

    #[test]
    fn a_full_queue_drops_presses_before_what_the_remote_cannot_do_without() {
        let ch = MediaCtrlChannel::new();
        let relative = PairedControlMsg::PointerMode { relative: true };
        ch.push(key_msg(false));
        ch.push(relative.clone());
        for _ in 0..MEDIA_INPUT_QUEUE_CAP * 2 {
            ch.push(key_msg(true));
        }
        ch.push(PairedControlMsg::close());
        let got: Vec<_> = std::iter::from_fn(|| match ch.pop() {
            Some(PairedControlMsg::Close { .. }) | None => None,
            msg => msg,
        })
        .collect();
        assert!(got.len() <= MEDIA_INPUT_QUEUE_CAP, "{}", got.len());
        assert!(got.contains(&key_msg(false)), "the release arrives");
        assert!(got.contains(&relative), "the mode arrives");
    }

    #[test]
    fn media_ctrl_channel_orders_release_keys_after_sent_inputs_and_drops_unsent_presses() {
        let ch = MediaCtrlChannel::new();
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
        assert!(provider.take_cursor_shape_dirty());
        assert!(!provider.take_cursor_shape_dirty());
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

    /// Proves A-B9 fix (fixed decoder): `Visibility(false -> true)` flushes stale decoder GOP
    /// references AND paces reveal PLIs using live `PathTelemetry` SRTT (`2 * 2 s = 4 s` cooldown
    /// suppresses a 2nd reveal at `300 ms`, which a `Duration::ZERO` `250 ms` floor would emit),
    /// while initial `None -> true` does not emit a spurious flush/PLI.
    #[test]
    fn reveal_flushes_decoder_and_paces_pli_with_live_telemetry_srtt() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        use crate::media::wire::encode_gop_stream_new;
        use crate::media::{EncodedUnit, MediaDecoderConfig, UnitFlags};

        struct CountingFlushDecoder {
            flushes: Arc<AtomicUsize>,
            flush_tx: mpsc::Sender<usize>,
            decode_tx: mpsc::Sender<()>,
        }
        impl MediaDecoder for CountingFlushDecoder {
            fn codec_id(&self) -> CodecId {
                CodecId::Raw
            }
            fn configure(&mut self, _cfg: MediaDecoderConfig) -> Result<(), String> {
                Ok(())
            }
            fn decode(&mut self, _unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
                let _ = self.decode_tx.send(());
                Ok(None)
            }
            fn flush_gop(&mut self) {
                let n = self.flushes.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.flush_tx.send(n);
            }
        }

        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (mut peer_data, host_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let flushes = Arc::new(AtomicUsize::new(0));
        let (flush_tx, flush_rx) = mpsc::channel();
        let (decode_tx, decode_rx) = mpsc::channel();
        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(77),
            770,
            host_ctrl,
            host_data,
            Box::new(CountingFlushDecoder {
                flushes: Arc::clone(&flushes),
                flush_tx,
                decode_tx,
            }),
            "test-reveal".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("spawn media provider");

        let mk_barrier = |gop_id: u32| {
            encode_gop_stream_new(
                GopStreamHeader {
                    version: crate::media::MEDIA_WIRE_VERSION,
                    kind: crate::media::MEDIA_STREAM_KIND_GOP,
                    session_id: 1,
                    gop_id,
                    codec_id: CodecId::Raw,
                    color_info: crate::media::MediaColorInfo::Srgb,
                    width: 4,
                    height: 4,
                },
                &EncodedUnit {
                    codec_id: CodecId::Raw,
                    gop_id,
                    frame_seq: gop_id,
                    pts_us: u64::from(gop_id),
                    flags: UnitFlags::IDR,
                    payload: vec![0u8; 4 * 4 * 4],
                },
            )
            .expect("encode barrier")
        };

        // 1. Feed PathTelemetry(srtt = 2 s -> 2 * srtt = 4 s PLI cooldown) followed by a
        //    StreamNew barrier so we know deterministically that `receiver.srtt` was updated.
        write_data_frame(
            &mut peer_data,
            &DataFrame::PathTelemetry(agent_dp_wire::PathTelemetry {
                srtt_us: 2_000_000,
                ..agent_dp_wire::PathTelemetry::default()
            }),
        )
        .expect("write telemetry");
        write_data_frame(&mut peer_data, &DataFrame::StreamNew(mk_barrier(1)))
            .expect("write barrier 1");
        decode_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("decode thread must consume PathTelemetry + StreamNew barrier");

        // Initial None -> true must NOT trigger reveal flush (synchronized via barrier 2).
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(77),
            visible: true,
        });
        assert_eq!(
            read_ctrl_msg(&mut peer_ctrl).expect("initial Visibility(true)"),
            PairedControlMsg::Visibility { visible: true }
        );
        // Same-GOP StreamNew wouldn't trigger a new-GOP flush; send a second frame on gop 1
        // to synchronize with the decode loop without flushing.
        write_data_frame(
            &mut peer_data,
            &DataFrame::StreamAppend(
                crate::media::wire::encode_au(&EncodedUnit {
                    codec_id: CodecId::Raw,
                    gop_id: 1,
                    frame_seq: 2,
                    pts_us: 2,
                    flags: UnitFlags::from_bits(0),
                    payload: vec![0u8; 4 * 4 * 4],
                })
                .expect("encode append"),
            ),
        )
        .expect("write barrier append");
        decode_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("decode thread barrier after initial None->true");
        assert_eq!(flushes.load(Ordering::Acquire), 0);

        // 2. First false -> true reveal MUST flush decoder AND emit Pli { reason: "reveal" }.
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(77),
            visible: false,
        });
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(77),
            visible: true,
        });
        assert_eq!(
            flush_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first reveal flush"),
            1
        );
        let mut saw_first_pli = false;
        for _ in 0..8 {
            match read_ctrl_msg(&mut peer_ctrl) {
                Ok(PairedControlMsg::Pli { reason, .. }) if reason == "reveal" => {
                    saw_first_pli = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            saw_first_pli,
            "expected first reveal PLI from MediaGopReceiver::on_reveal"
        );

        // 3. Second reveal after >= 300 ms: PAST the 250 ms Duration::ZERO floor, well INSIDE
        //    the 4 s real-SRTT cooldown (`2 * 2 s`, leaving >3.5 s of load slack). Decoder MUST
        //    flush, PLI MUST be suppressed! (Cooldown expiry is covered deterministically in wire.rs.)
        thread::sleep(Duration::from_millis(300));
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(77),
            visible: false,
        });
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(77),
            visible: true,
        });
        assert_eq!(
            flush_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("second reveal must still flush decoder"),
            2
        );
        peer_ctrl
            .set_read_timeout(Some(Duration::from_millis(80)))
            .expect("short timeout");
        loop {
            match read_ctrl_msg(&mut peer_ctrl) {
                Ok(PairedControlMsg::Pli { reason, .. }) => {
                    panic!(
                        "reveal PLI ({reason}) must be suppressed by 4 s SRTT cooldown at 300 ms!"
                    );
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    /// Proves the pre-decoder auto-select `PathTelemetry` wiring in `RemoteMediaProvider`:
    /// even BEFORE any `Hello` or `StreamNew` instantiates a decoder, incoming `PathTelemetry`
    /// updates `MediaGopReceiver::srtt` so reveal PLIs are paced by real SRTT (4 s) rather
    /// than falling back to the 250 ms floor.
    #[test]
    fn reveal_auto_select_paces_pli_with_pre_decoder_telemetry_srtt() {
        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (mut peer_data, host_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let mut provider = RemoteMediaProvider::from_split_streams_auto(
            SurfaceId(78),
            780,
            host_ctrl,
            host_data,
            "test-reveal-auto".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("spawn auto media provider");

        // Send PathTelemetry(srtt = 2 s -> 4 s cooldown) with NO Hello and NO StreamNew.
        write_data_frame(
            &mut peer_data,
            &DataFrame::PathTelemetry(agent_dp_wire::PathTelemetry {
                srtt_us: 2_000_000,
                ..agent_dp_wire::PathTelemetry::default()
            }),
        )
        .expect("write telemetry");

        // First false -> true reveal emits reveal PLI and wakes the loop which drains PathTelemetry.
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(78),
            visible: false,
        });
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(78),
            visible: true,
        });
        let mut saw_first = false;
        for _ in 0..8 {
            match read_ctrl_msg(&mut peer_ctrl) {
                Ok(PairedControlMsg::Pli { reason, .. }) if reason == "reveal" => {
                    saw_first = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(saw_first, "expected first auto-select reveal PLI");

        // After 300 ms (past 250 ms default floor, well inside 4 s SRTT cooldown), second reveal
        // MUST be suppressed (fails if `receiver.on_telemetry(t)` in `decoder == None` is removed).
        thread::sleep(Duration::from_millis(300));
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(78),
            visible: false,
        });
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(78),
            visible: true,
        });
        peer_ctrl
            .set_read_timeout(Some(Duration::from_millis(80)))
            .expect("short timeout");
        loop {
            match read_ctrl_msg(&mut peer_ctrl) {
                Ok(PairedControlMsg::Pli { reason, .. }) => {
                    panic!(
                        "auto-select reveal PLI ({reason}) must be paced by pre-decoder 4 s SRTT cooldown"
                    );
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    #[test]
    fn remote_media_provider_set_max_kbps_emits_configure_only_on_change_and_after_layout() {
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let mut peer_ctrl_r = peer_ctrl.try_clone().expect("clone");
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_millis(120)))
            .unwrap();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(5),
            15,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(|| {}),
        )
        .expect("provider");

        assert_eq!(provider.max_kbps(), DEFAULT_MEDIA_MAX_KBPS);
        // Setting the same cap is a no-op.
        assert!(!provider.set_max_kbps(DEFAULT_MEDIA_MAX_KBPS));
        // Updating cap before initial layout Configure records the cap without emitting a 0x0 Configure.
        assert!(provider.set_max_kbps(16_000));
        assert_eq!(provider.max_kbps(), 16_000);
        assert!(
            read_ctrl_msg(&mut peer_ctrl_r).is_err(),
            "set_max_kbps before initial layout must not send a 0x0 Configure"
        );

        // Initial layout Configure advertises the updated 16_000 kbps cap.
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(5),
            configure: WindowConfigure {
                serial: ConfigureSerial(11),
                width: 1280.0,
                height: 720.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(
            read_ctrl_msg(&mut peer_ctrl_r).expect("initial Configure"),
            PairedControlMsg::Configure {
                serial: 11,
                width: 1280,
                height: 720,
                target_hz: 60,
                max_kbps: 16_000,
                scale_pct: 100,
            }
        );

        // Re-setting 16_000 emits zero wire traffic.
        assert!(!provider.set_max_kbps(16_000));
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        assert!(
            read_ctrl_msg(&mut peer_ctrl_r).is_err(),
            "unchanged max_kbps must not emit duplicate Configure"
        );

        // Stepping down to 12_800 emits exactly one Configure preserving current geometry & scale.
        peer_ctrl_r
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert!(provider.set_max_kbps(12_800));
        assert_eq!(
            read_ctrl_msg(&mut peer_ctrl_r).expect("backoff Configure"),
            PairedControlMsg::Configure {
                serial: 11,
                width: 1280,
                height: 720,
                target_hz: 60,
                max_kbps: 12_800,
                scale_pct: 100,
            }
        );
    }

    #[test]
    fn remote_host_close_reason_sanitizes_bounds_and_drives_disconnected_card_interactions() {
        use std::sync::mpsc;

        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let (woke_tx, woke_rx) = mpsc::channel();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(91),
            910,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            Some("workstation desktop".to_owned()),
            Arc::new(move || {
                let _ = woke_tx.send(());
            }),
        )
        .expect("provider");
        provider.set_remote_host("workstation".to_owned());
        provider.set_reconnect_target("workstation".to_owned(), "stage.desk.screen/v1".to_owned());
        // Initial Register + Configure gives the disconnected card a real logical size.
        let _ = provider.poll(0.016);
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(91),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 800.0,
                height: 500.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });

        let long_dirty = format!("PipeWire\n\r\t\u{202E}capture error: {}", "x".repeat(300));
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::close_with_reason(Some(long_dirty)),
        )
        .expect("write Close");
        drop(peer_ctrl);

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let _ = provider.drain_mailbox();
            if provider
                .disconnected_reason()
                .is_some_and(|r| r.starts_with("remote host: PipeWire capture error: "))
            {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if woke_rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
        assert!(!provider.is_open());
        assert!(provider.is_disconnected());
        assert!(provider.take_needs_gpu_unregister());
        assert!(provider.external_texture().is_none());

        let reason = provider.disconnected_reason().expect("disconnected reason");
        assert!(
            reason.starts_with("remote host: PipeWire capture error: "),
            "unexpected reason: {reason:?}"
        );
        assert!(
            !reason.chars().any(is_disallowed_reason_char),
            "control and bidi format characters must be stripped: {reason:?}"
        );
        assert!(reason.contains('…'), "overlong reason must be truncated");

        // Disconnected pane stays open in-place: poll must NOT emit Unregister.
        assert!(
            provider
                .poll(0.016)
                .into_iter()
                .all(|m| !matches!(m, SurfaceMessage::Unregister { .. })),
            "unexpected disconnect must keep the pane open in-place"
        );

        let theme = ThemeTokens::default();
        provider.sync_disconnected_ui(&theme);
        assert!(!provider.is_ui_dirty());
        let dl = provider
            .disconnected_ui_draw_list()
            .expect("disconnected card draw list");
        let rec_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == MEDIA_RECONNECT_HIT_ID)
            .expect("Reconnect hitbox");
        let close_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == MEDIA_CLOSE_HIT_ID)
            .expect("Close hitbox");
        let rec_center = (
            rec_hb.rect[0] + rec_hb.rect[2] * 0.5,
            rec_hb.rect[1] + rec_hb.rect[3] * 0.5,
        );
        let close_center = (
            close_hb.rect[0] + close_hb.rect[2] * 0.5,
            close_hb.rect[1] + close_hb.rect[3] * 0.5,
        );

        assert!(provider.cursor_hint_at(rec_center.0, rec_center.1));
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(91),
            event: SurfaceInput::PointerMotion {
                x: rec_center.0,
                y: rec_center.1,
                mods: Modifiers::default(),
            },
        });
        assert!(provider.is_ui_dirty());

        // Clicking Reconnect queues Reconnect.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(91),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: rec_center.0,
                y: rec_center.1,
                mods: Modifiers::default(),
            },
        });
        assert_eq!(
            provider.take_pending_action(),
            Some(RemoteMediaAction::Reconnect)
        );

        // Clicking Close queues Close.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(91),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: close_center.0,
                y: close_center.1,
                mods: Modifiers::default(),
            },
        });
        assert_eq!(
            provider.take_pending_action(),
            Some(RemoteMediaAction::Close)
        );

        // Ctrl+Enter must NOT trigger Reconnect; bare Enter must.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(91),
            event: SurfaceInput::Key {
                key: "Enter".to_owned(),
                code: Some("Enter".to_owned()),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
            },
        });
        assert_eq!(provider.take_pending_action(), None);
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(91),
            event: SurfaceInput::Key {
                key: "Enter".to_owned(),
                code: Some("Enter".to_owned()),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        assert_eq!(
            provider.take_pending_action(),
            Some(RemoteMediaAction::Reconnect)
        );

        // Compositor CloseRequested shuts down the disconnected pane quietly without Unregister.
        provider.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(91),
        });
        assert!(!provider.is_disconnected());
        assert!(!provider.is_open());
        assert!(provider.poll(0.016).is_empty());
    }

    #[test]
    fn data_eof_still_drains_buffered_host_close_reason() {
        use std::sync::mpsc;

        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (peer_data, host_data) = UnixStream::pair().expect("data pair");
        let (woke_tx, woke_rx) = mpsc::channel();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(92),
            920,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(move || {
                let _ = woke_tx.send(());
            }),
        )
        .expect("provider");

        // Write structured Close reason and tear down data_fd immediately to exercise the race
        // where data_reader observes EOF before ctrl_reader drains the buffered Close frame.
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::close_with_reason(Some(
                "PipeWire capture error (monitor 0): no more input formats".to_owned(),
            )),
        )
        .expect("write Close");
        drop(peer_data);
        drop(peer_ctrl);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_host_reason = false;
        while Instant::now() < deadline {
            let _ = provider.drain_mailbox();
            if provider.disconnected_reason().is_some_and(|r| {
                r.contains("PipeWire capture error (monitor 0): no more input formats")
            }) {
                saw_host_reason = true;
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if woke_rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
        assert!(
            saw_host_reason,
            "expected structured host close reason, got {:?}",
            provider.disconnected_reason()
        );
    }

    /// Deterministically proves (even on Linux where `SHUT_RDWR` keeps already-queued bytes
    /// readable) that `ctrl_reader` stays open in its bounded post-close drain window after
    /// `data_fd` EOF, receives a `PairedControlMsg::Close { reason }` written *after* `data_fd`
    /// already closed and transitioned the provider to disconnected, and upgrades both
    /// `disconnected_reason()` and `take_close_reason()`.
    #[test]
    fn late_host_close_reason_arriving_after_data_eof_upgrades_disconnected_card() {
        use std::sync::mpsc;

        let (mut peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (peer_data, host_data) = UnixStream::pair().expect("data pair");
        let (woke_tx, woke_rx) = mpsc::channel();

        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(93),
            930,
            host_ctrl,
            host_data,
            Box::new(RawBgraCodec::new()),
            "media:workstation/stage.desk.screen/v1".to_owned(),
            None,
            Arc::new(move || {
                let _ = woke_tx.send(());
            }),
        )
        .expect("provider");

        // Step 1: Tear down `data_fd` FIRST and wait until the provider actually observes the
        // data-EOF disconnect (`"data channel lost"`).
        drop(peer_data);
        let deadline1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline1 {
            let _ = provider.drain_mailbox();
            if provider.is_disconnected() {
                break;
            }
            let remaining = deadline1.saturating_duration_since(Instant::now());
            if woke_rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
        assert!(
            provider.is_disconnected(),
            "data_fd EOF must transition provider to disconnected"
        );
        let initial = provider
            .take_close_reason()
            .expect("initial disconnect reason");
        assert!(
            initial.contains("data channel lost"),
            "expected initial data-EOF reason, got {initial:?}"
        );

        // Step 2: Only AFTER data EOF was observed, deliver the host's structured Close frame on
        // `ctrl_fd` (modeling independent QUIC stream arrival order).
        let host_err = "PipeWire capture error (monitor 0): no more input formats";
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::close_with_reason(Some(host_err.to_owned())),
        )
        .expect("write late Close");
        drop(peer_ctrl);

        let deadline2 = Instant::now() + Duration::from_secs(2);
        let mut upgraded = false;
        while Instant::now() < deadline2 {
            let _ = provider.drain_mailbox();
            if provider
                .disconnected_reason()
                .is_some_and(|r| r.contains(host_err))
            {
                upgraded = true;
                break;
            }
            let remaining = deadline2.saturating_duration_since(Instant::now());
            if woke_rx.recv_timeout(remaining).is_err() {
                break;
            }
        }
        assert!(
            upgraded,
            "late host Close reason must upgrade disconnected card, got {:?}",
            provider.disconnected_reason()
        );
        assert!(
            provider
                .take_close_reason()
                .is_some_and(|r| r.contains(host_err)),
            "late host Close reason must also surface to StageDiagnostics"
        );
    }

    #[test]
    fn audio_endpoint_validates_prefix_and_surfaces_via_drain_mailbox() {
        let (peer_ctrl, host_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (_peer_data, host_data) = UnixStream::pair().expect("data pair");
        let (woke_tx, woke_rx) = std::sync::mpsc::channel();
        let mut peer_ctrl = peer_ctrl;
        let mut provider = RemoteMediaProvider::from_split_streams(
            SurfaceId(901),
            901,
            host_ctrl,
            host_data,
            Box::new(crate::media::RawBgraCodec::default()),
            "media:workstation/stage.app.p1-1/v1".to_owned(),
            Some("Spire".to_owned()),
            Arc::new(move || {
                let _ = woke_tx.send(());
            }),
        )
        .expect("provider");

        // Invalid prefix and non-`.rt/v1` app capabilities (like `stage.app.ctl/v1`) are rejected;
        // valid `stage.app.<id>.rt/v1` is accepted.
        assert!(!is_valid_audio_endpoint_capability("evil.cap/v1"));
        assert!(!is_valid_audio_endpoint_capability("stage.app.ctl/v1"));
        assert!(is_valid_audio_endpoint_capability("stage.desk.rt/v1"));
        assert!(is_valid_audio_endpoint_capability("stage.app.p1-1.rt/v1"));
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::AudioEndpoint {
                capability: "stage.app.ctl/v1".to_owned(),
            },
        )
        .expect("write rejected ctl endpoint");
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::AudioEndpoint {
                capability: "evil.cap/v1".to_owned(),
            },
        )
        .expect("write invalid endpoint");
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::AudioEndpoint {
                capability: "stage.app.p1-1.rt/v1".to_owned(),
            },
        )
        .expect("write valid endpoint");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let _ = provider.drain_mailbox();
            if provider.audio_endpoint() == Some("stage.app.p1-1.rt/v1") {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if woke_rx.recv_timeout(rem).is_err() {
                break;
            }
        }
        assert_eq!(provider.audio_endpoint(), Some("stage.app.p1-1.rt/v1"));
    }
}
