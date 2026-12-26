//! Platform-neutral desktop streaming worker core (`run_desk_session`).
//!
//! Bridges:
//! - A 1-slot latest-wins captured frame source ([`FrameMailbox`])
//! - Any [`glyph_media::MediaEncoder`] (`H264AnnexB` / `HevcAnnexB` NVENC, VideoToolbox, or `Raw`)
//! - An [`InputSink`] (`ConnectToEIS` on Linux, `CoreGraphics` on macOS, or no-op in test mode)
//! - The split `(ctrl_fd, data_fd)` sockets from `<bus_dir>/data.sock`
//!
//! Invariants:
//! - Zero-backlog capture: [`FrameMailbox`] overwrites any un-encoded frame immediately.
//! - Immediate teardown: EOF or `Close` on either `ctrl_fd` or `data_fd` wakes the encode loop,
//!   releases all held remote keys via [`InputSink::release_all`], and exits cleanly.
//! - Adaptive bitrate: responds smoothly to `0x05 PATH_TELEMETRY` congestion/stall flags and
//!   recovers gradually once clear.

use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{read_data_frame, write_data_frame, DataFrame, PathTelemetry};
use glyph_media::{
    create_media_encoder, read_ctrl_msg, write_ctrl_msg, CodecId, DeskMonitorSpec, MediaColorInfo,
    MediaEncoder, MediaEncoderConfig, MediaFrameInput, MediaGopSender, PairedControlMsg,
};
use glyph_port::{ContentKind, SurfaceInput, SurfaceMeta};
use local_sock::SelfPipe;

use crate::data_sock::DataSockListener;
use crate::hostname_short;

/// Latest-wins 1-slot capture mailbox: overwrites any un-encoded frame immediately so capture
/// latency never builds a queue behind NVENC or the network.
#[derive(Default)]
pub struct FrameMailbox {
    state: Mutex<FrameMailboxState>,
    ready: Condvar,
}

#[derive(Default)]
struct FrameMailboxState {
    latest: Option<MediaFrameInput>,
    closed: bool,
    /// Optional fatal backend error (e.g. EIS input disconnect) that triggered closure.
    fatal_error: Option<String>,
    /// Pending control events forwarded from the `ctrl_fd` reader thread.
    ctrl_queue: Vec<PairedControlMsg>,
    /// Pending host -> viewer control messages (e.g. `CursorShape`) to write on `ctrl_fd`.
    outbound_ctrl: Vec<PairedControlMsg>,
    /// Pending `0x05 PATH_TELEMETRY` frames forwarded from `data_fd`.
    telemetry_queue: Vec<PathTelemetry>,
    /// Pending `StreamReset` / IDR request from `data_fd`.
    idr_requested: bool,
}

impl FrameMailbox {
    /// Create an empty frame mailbox.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store the newest captured frame (dropping any un-encoded older frame immediately).
    pub fn push_frame(&self, frame: MediaFrameInput) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        s.latest = Some(frame);
        self.ready.notify_one();
    }

    /// Queue a control message for the encode loop (`Visibility`, `Configure`, `Pli`).
    pub fn push_control(&self, msg: PairedControlMsg) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        s.ctrl_queue.push(msg);
        self.ready.notify_one();
    }

    /// Queue a host -> viewer control message (e.g. `CursorShape`) to send on `ctrl_fd`.
    #[cfg(target_os = "linux")]
    pub fn push_outbound_ctrl(&self, msg: PairedControlMsg) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        // Keep only the latest `CursorShape` if multiple shapes queue between frames.
        if matches!(msg, PairedControlMsg::CursorShape { .. }) {
            s.outbound_ctrl
                .retain(|m| !matches!(m, PairedControlMsg::CursorShape { .. }));
        }
        s.outbound_ctrl.push(msg);
        self.ready.notify_one();
    }

    /// Queue a `PathTelemetry` frame for GOP stall shedding & adaptive bitrate.
    pub fn push_telemetry(&self, t: PathTelemetry) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        s.telemetry_queue.push(t);
        self.ready.notify_one();
    }

    /// Request an immediate IDR / fresh GOP (e.g. after inbound `StreamReset`).
    pub fn request_idr(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.idr_requested = true;
        self.ready.notify_one();
    }

    /// Signal session shutdown and wake the encode loop immediately.
    pub fn close(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.closed = true;
        s.latest = None;
        self.ready.notify_all();
    }

    /// Signal fatal backend shutdown (e.g. EIS disconnect) with an error reason and wake the
    /// encode loop immediately so `ctrl_fd` tears down cleanly instead of silently dropping input.
    pub fn close_with_error(&self, reason: String) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.fatal_error.is_none() {
            s.fatal_error = Some(reason);
        }
        s.closed = true;
        s.latest = None;
        self.ready.notify_all();
    }

    /// Take any fatal error recorded via [`Self::close_with_error`].
    pub fn take_fatal_error(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fatal_error
            .take()
    }

    /// Whether shutdown has been signaled.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Wait up to `timeout` for one captured frame (event-driven via `Condvar::wait_timeout`,
    /// zero polling). Used by one-shot `stage.desk.snapshot/v1`.
    #[cfg(target_os = "linux")]
    pub fn wait_frame_timeout(&self, timeout: Duration) -> Option<MediaFrameInput> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while !s.closed && s.latest.is_none() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, res) = self
                .ready
                .wait_timeout(s, rem)
                .unwrap_or_else(|e| e.into_inner());
            s = guard;
            if res.timed_out() {
                break;
            }
        }
        s.latest.take()
    }

    /// Block until at least one frame, control event, telemetry event, shutdown, or an optional
    /// trailing-edge deadline (`max_wait`) arrives.
    fn wait_batch(&self, max_wait: Option<Duration>) -> Option<EncodeWakeBatch> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = max_wait.map(|d| Instant::now() + d);
        while !s.closed
            && s.latest.is_none()
            && s.ctrl_queue.is_empty()
            && s.outbound_ctrl.is_empty()
            && s.telemetry_queue.is_empty()
            && !s.idr_requested
        {
            if let Some(dl) = deadline {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (guard, res) = self
                    .ready
                    .wait_timeout(s, rem)
                    .unwrap_or_else(|e| e.into_inner());
                s = guard;
                if res.timed_out() {
                    break;
                }
            } else {
                s = self.ready.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        }
        if s.closed {
            return None;
        }
        let batch = EncodeWakeBatch {
            frame: s.latest.take(),
            controls: std::mem::take(&mut s.ctrl_queue),
            outbound_ctrl: std::mem::take(&mut s.outbound_ctrl),
            telemetry: std::mem::take(&mut s.telemetry_queue),
            idr_requested: std::mem::replace(&mut s.idr_requested, false),
        };
        Some(batch)
    }
}

/// Trailing-edge debouncer for virtual-monitor resize + HiDPI scale requests (D9, D10).
///
/// - Rapid mid-drag dimension changes coalesce into `pending` and fire on the trailing edge after
///   `debounce` (`150 ms`) so the final window size is ALWAYS applied (never dropped).
/// - Dimensions clamp to `[320, max_dim] x [240, max_dim]` (even-aligned) so H.264/HEVC encoder
///   limits (D10) are respected cleanly.
/// - Pure `scale_pct` changes (`scale_pct > 0` with unchanged dimensions) apply immediately.
#[derive(Debug)]
struct VirtualResizeDebouncer {
    max_dim: u16,
    debounce: Duration,
    applied_dims: (u16, u16),
    applied_scale_pct: u16,
    last_applied_at: Option<Instant>,
    pending: Option<(u16, u16, u16)>,
}

impl VirtualResizeDebouncer {
    fn new(initial_w: u16, initial_h: u16, max_dim: u16, debounce: Duration) -> Self {
        Self {
            max_dim: max_dim.max(320) & !1,
            debounce,
            applied_dims: (initial_w & !1, initial_h & !1),
            applied_scale_pct: 0,
            last_applied_at: None,
            pending: None,
        }
    }

    fn request(
        &mut self,
        width: u16,
        height: u16,
        scale_pct: u16,
        now: Instant,
    ) -> Option<(u16, u16, u16)> {
        if width < 320 || height < 240 {
            return None;
        }
        let even_w = width.min(self.max_dim) & !1;
        let even_h = height.min(self.max_dim) & !1;
        let dims_changed = (even_w, even_h) != self.applied_dims;
        let scale_changed = scale_pct > 0 && scale_pct != self.applied_scale_pct;
        if !dims_changed && !scale_changed {
            self.pending = None;
            return None;
        }
        let ready_now = !dims_changed
            || self
                .last_applied_at
                .is_none_or(|t| now.saturating_duration_since(t) >= self.debounce);
        if ready_now {
            self.applied_dims = (even_w, even_h);
            if scale_pct > 0 {
                self.applied_scale_pct = scale_pct;
            }
            self.last_applied_at = Some(now);
            self.pending = None;
            Some((even_w, even_h, scale_pct))
        } else {
            self.pending = Some((even_w, even_h, scale_pct));
            None
        }
    }

    fn next_deadline(&self, now: Instant) -> Option<Duration> {
        self.pending?;
        let last = self.last_applied_at?;
        Some(
            self.debounce
                .saturating_sub(now.saturating_duration_since(last)),
        )
    }

    fn poll_due(&mut self, now: Instant) -> Option<(u16, u16, u16)> {
        let (w, h, scale_pct) = self.pending?;
        let ready = self
            .last_applied_at
            .is_none_or(|t| now.saturating_duration_since(t) >= self.debounce);
        if !ready {
            return None;
        }
        self.pending = None;
        self.applied_dims = (w, h);
        if scale_pct > 0 {
            self.applied_scale_pct = scale_pct;
        }
        self.last_applied_at = Some(now);
        Some((w, h, scale_pct))
    }
}

struct EncodeWakeBatch {
    frame: Option<MediaFrameInput>,
    controls: Vec<PairedControlMsg>,
    outbound_ctrl: Vec<PairedControlMsg>,
    telemetry: Vec<PathTelemetry>,
    idr_requested: bool,
}

/// Input injection target (Linux EIS, macOS CoreGraphics, or no-op test sink).
pub trait InputSink: Send + 'static {
    /// Update authoritative desktop capture dimensions so incoming surface pointer coordinates
    /// map accurately into host screen space.
    fn set_desktop_size(&mut self, width: u16, height: u16);

    /// Forward one `SurfaceInput` event from Stage.
    fn handle_input(&mut self, event: SurfaceInput);

    /// Release every currently pressed key and mouse button (called on `ReleaseKeys` and exit).
    fn release_all(&mut self);

    /// Return an explicit fatal backend error (e.g. EIS disconnect or loss of all input devices)
    /// so `run_desk_session` closes `ctrl_fd` cleanly instead of silently black-holing input.
    fn fatal_error(&self) -> Option<String> {
        None
    }
}

/// Optional callback invoked when Stage requests a virtual-monitor resize (`width, height, scale_pct`).
pub type ResizeCallback = Box<dyn Fn(u16, u16, u16) + Send + Sync>;

/// No-op input sink for `--test-pattern` or view-only mode.
pub struct NullInputSink;

impl InputSink for NullInputSink {
    fn set_desktop_size(&mut self, _width: u16, _height: u16) {}
    fn handle_input(&mut self, _event: SurfaceInput) {}
    fn release_all(&mut self) {}
}

/// Parameters controlling a live desktop streaming session.
pub struct DeskSessionConfig {
    pub title: String,
    pub codec_id: CodecId,
    pub initial_width: u16,
    pub initial_height: u16,
    pub target_fps: u16,
    pub initial_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub virtual_output: bool,
    /// Maximum virtual-output dimension accepted from Stage `Configure` requests (`4096` for
    /// H.264, `7680` for HEVC, D10).
    pub max_virtual_dim: u16,
    /// Additional monitors (`index >= 1`) in this multi-monitor portal session to advertise to
    /// Stage immediately after `Hello` so Stage spawns one pane per monitor automatically.
    pub sibling_monitors: Vec<DeskMonitorSpec>,
}

/// Run one complete desktop KVM session until the viewer disconnects or the capture source ends.
///
/// # Errors
/// Returns an error if the initial handshake or encoder setup fails.
pub fn run_desk_session(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    cfg: DeskSessionConfig,
    encoder: Box<dyn MediaEncoder>,
    mailbox: Arc<FrameMailbox>,
    input_sink: Box<dyn InputSink>,
    on_virtual_resize: Option<ResizeCallback>,
) -> Result<(), String> {
    let mut ctrl_writer = ctrl_stream
        .try_clone()
        .map_err(|e| format!("clone ctrl_fd: {e}"))?;
    let ctrl_shutdown_ctl = ctrl_stream
        .try_clone()
        .map_err(|e| format!("clone ctrl_fd ctl: {e}"))?;
    let mut ctrl_reader = ctrl_stream;
    let mut data_writer = data_stream
        .try_clone()
        .map_err(|e| format!("clone data_fd: {e}"))?;
    let data_shutdown_ctl = data_stream
        .try_clone()
        .map_err(|e| format!("clone data_fd ctl: {e}"))?;
    let mut data_reader = data_stream;

    let enc_cfg = MediaEncoderConfig {
        codec_id: cfg.codec_id,
        width: cfg.initial_width.max(2),
        height: cfg.initial_height.max(2),
        color_info: MediaColorInfo::Bt709Limited,
        target_fps: cfg.target_fps.max(1),
        bitrate_kbps: cfg.initial_bitrate_kbps.max(500),
        max_gop_frames: 120,
    };

    let mut gop_sender = MediaGopSender::new(1, encoder, enc_cfg.clone())?;

    // Send initial `Hello` carrying initial desktop `width`/`height` so Stage opens the matching
    // decoder & geometry (`DeskGeometry` is emitted subsequently whenever dimensions change).
    let hello = gop_sender.hello_msg(SurfaceMeta {
        title: cfg.title.clone(),
        app_id: "glyph.desk".to_owned(),
        kind: ContentKind::ExternalTexture,
        ..SurfaceMeta::default()
    });
    write_ctrl_msg(&mut ctrl_writer, &hello).map_err(|e| format!("send Hello: {e}"))?;
    if !cfg.sibling_monitors.is_empty() {
        let mon_msg = PairedControlMsg::DeskMonitors {
            monitors: cfg.sibling_monitors.clone(),
        };
        write_ctrl_msg(&mut ctrl_writer, &mon_msg)
            .map_err(|e| format!("send DeskMonitors: {e}"))?;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let ctrl_writer_shared = Arc::new(Mutex::new(ctrl_writer));
    let input_sink_shared = Arc::new(Mutex::new(input_sink));
    input_sink_shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .set_desktop_size(cfg.initial_width, cfg.initial_height);

    // 1. ctrl_fd reader thread (input + visibility + configure + PLI + ReleaseKeys + Close).
    let cr_mailbox = Arc::clone(&mailbox);
    let cr_stop = Arc::clone(&stop);
    let cr_input = Arc::clone(&input_sink_shared);
    let ctrl_thread = thread::Builder::new()
        .name("g3d-desk-ctrl-rx".to_owned())
        .spawn(move || {
            loop {
                match read_ctrl_msg(&mut ctrl_reader) {
                    Ok(PairedControlMsg::Input { event }) => {
                        let fatal = {
                            let mut sink = cr_input.lock().unwrap_or_else(|e| e.into_inner());
                            sink.handle_input(event);
                            sink.fatal_error()
                        };
                        if let Some(err) = fatal {
                            log::warn!("g3d-desk: input sink fatal error: {err}");
                            cr_stop.store(true, Ordering::Release);
                            cr_mailbox.close_with_error(err);
                            let _ = data_shutdown_ctl.shutdown(Shutdown::Both);
                            break;
                        }
                    }
                    Ok(PairedControlMsg::ReleaseKeys) => {
                        cr_input
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .release_all();
                    }
                    Ok(msg @ PairedControlMsg::Configure { .. }) => {
                        // Forward raw Configure to the encode loop so virtual resize debouncing
                        // (including trailing-edge flush on idle) and bitrate clamping stay
                        // single-threaded and lock-free (D9, D10, J2).
                        cr_mailbox.push_control(msg);
                    }
                    Ok(PairedControlMsg::Visibility { visible }) => {
                        if !visible {
                            cr_input
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .release_all();
                        }
                        cr_mailbox.push_control(PairedControlMsg::Visibility { visible });
                    }
                    Ok(PairedControlMsg::Pli {
                        last_good_gop,
                        reason,
                    }) => {
                        cr_mailbox.push_control(PairedControlMsg::Pli {
                            last_good_gop,
                            reason,
                        });
                    }
                    Ok(PairedControlMsg::Close) => {
                        log::info!("g3d-desk: peer sent Close on ctrl_fd");
                        cr_stop.store(true, Ordering::Release);
                        cr_mailbox.close();
                        let _ = data_shutdown_ctl.shutdown(Shutdown::Both);
                        break;
                    }
                    Err(err) => {
                        log::info!("g3d-desk: ctrl_fd read ended: {err}");
                        cr_stop.store(true, Ordering::Release);
                        cr_mailbox.close();
                        let _ = data_shutdown_ctl.shutdown(Shutdown::Both);
                        break;
                    }
                    Ok(_) => {}
                }
            }
            cr_input
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .release_all();
        })
        .map_err(|e| format!("spawn ctrl rx thread: {e}"))?;

    // 2. data_fd reader thread (`PathTelemetry` + `StreamReset` + EOF detection).
    let dr_mailbox = Arc::clone(&mailbox);
    let dr_stop = Arc::clone(&stop);
    let data_rx_thread = thread::Builder::new()
        .name("g3d-desk-data-rx".to_owned())
        .spawn(move || loop {
            match read_data_frame(&mut data_reader) {
                Ok(DataFrame::PathTelemetry(t)) => {
                    dr_mailbox.push_telemetry(t);
                }
                Ok(DataFrame::StreamReset { .. }) => {
                    dr_mailbox.request_idr();
                }
                Ok(_) => {}
                Err(err) => {
                    log::info!("g3d-desk: data_fd read ended: {err}");
                    if !dr_stop.swap(true, Ordering::AcqRel) {
                        dr_mailbox.close();
                        let _ = ctrl_shutdown_ctl.shutdown(Shutdown::Both);
                    }
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn data rx thread: {e}"))?;

    // 3. Main encode + data_fd write loop.
    let mut cur_w = enc_cfg.width;
    let mut cur_h = enc_cfg.height;
    let mut cur_bitrate_kbps = enc_cfg.bitrate_kbps;
    let mut last_bitrate_adjust = Instant::now();
    let mut frames_sent: u64 = 0;
    let mut last_frame: Option<MediaFrameInput> = None;
    let mut stall_resend_pending = false;
    let mut resize_debouncer = VirtualResizeDebouncer::new(
        cfg.initial_width,
        cfg.initial_height,
        cfg.max_virtual_dim,
        Duration::from_millis(150),
    );

    loop {
        let now_wait = Instant::now();
        let resize_deadline = resize_debouncer.next_deadline(now_wait);
        let stall_deadline = (stall_resend_pending && gop_sender.is_visible())
            .then(|| gop_sender.next_stall_probe_deadline())
            .flatten()
            .map(|d| d.saturating_duration_since(now_wait));
        let wait_deadline = match (resize_deadline, stall_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(batch) = mailbox.wait_batch(wait_deadline) else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        let mut idr_trigger = batch.idr_requested;
        for msg in batch.controls {
            let is_pli = matches!(msg, PairedControlMsg::Pli { .. });
            let msg = match msg {
                PairedControlMsg::Configure {
                    serial,
                    width,
                    height,
                    target_hz,
                    max_kbps,
                    scale_pct,
                } => {
                    if cfg.virtual_output {
                        if let Some((rw, rh, rs)) =
                            resize_debouncer.request(width, height, scale_pct, now)
                        {
                            if let Some(ref cb) = on_virtual_resize {
                                cb(rw, rh, rs);
                            }
                        }
                    }
                    // Clamp peer-requested bitrate to the host's configured min..=max bounds (J2).
                    let clamped_kbps = if max_kbps > 0 {
                        let c = max_kbps.clamp(cfg.min_bitrate_kbps, cfg.max_bitrate_kbps);
                        cur_bitrate_kbps = c;
                        c
                    } else {
                        0
                    };
                    // Never shrink/stretch encoder to Stage window size independently of the
                    // captured frame dimensions; `encode` reconfigures cleanly when captured
                    // frames arrive at the new size.
                    PairedControlMsg::Configure {
                        serial,
                        width: 0,
                        height: 0,
                        target_hz,
                        max_kbps: clamped_kbps,
                        scale_pct,
                    }
                }
                other => other,
            };
            let was_visible = gop_sender.is_visible();
            if let Err(err) = gop_sender.handle_control(msg) {
                log::warn!("g3d-desk: handle_control failed: {err}");
            } else if is_pli || (!was_visible && gop_sender.is_visible()) {
                idr_trigger = true;
            }
        }
        if cfg.virtual_output {
            if let Some((rw, rh, rs)) = resize_debouncer.poll_due(Instant::now()) {
                if let Some(ref cb) = on_virtual_resize {
                    cb(rw, rh, rs);
                }
            }
        }
        for out_msg in batch.outbound_ctrl {
            let mut cw = ctrl_writer_shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = write_ctrl_msg(&mut *cw, &out_msg) {
                log::warn!("g3d-desk: outbound ctrl write failed: {err}");
                stop.store(true, Ordering::Release);
                break;
            }
        }
        for t in batch.telemetry {
            let resets = gop_sender.handle_telemetry(t);
            for rf in resets {
                if write_data_frame(&mut data_writer, &rf).is_err() {
                    stop.store(true, Ordering::Release);
                    break;
                }
            }
            // Adaptive bitrate driven strictly by real QUIC `PATH_TELEMETRY` feedback.
            if last_bitrate_adjust.elapsed() >= Duration::from_millis(500) {
                let target_kbps = if t.is_stalled_50ms() || t.is_congested() {
                    ((cur_bitrate_kbps * 3) / 4).max(cfg.min_bitrate_kbps)
                } else {
                    (cur_bitrate_kbps + (cur_bitrate_kbps / 10).max(500)).min(cfg.max_bitrate_kbps)
                };
                if target_kbps != cur_bitrate_kbps
                    && gop_sender
                        .handle_control(PairedControlMsg::Configure {
                            serial: 0,
                            width: 0,
                            height: 0,
                            target_hz: cfg.target_fps,
                            max_kbps: target_kbps,
                            scale_pct: 0,
                        })
                        .is_ok()
                {
                    cur_bitrate_kbps = target_kbps;
                    last_bitrate_adjust = Instant::now();
                }
            }
        }
        if batch.idr_requested {
            let _ = gop_sender.handle_control(PairedControlMsg::Pli {
                last_good_gop: gop_sender.current_gop_id(),
                reason: "stream_reset".to_owned(),
            });
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !gop_sender.is_visible() {
            stall_resend_pending = false;
        }
        // Cache the latest valid captured frame so `Visibility(false -> true)`, `Pli`, or a
        // stall-cap silence deadline on an idle KWin screen re-encodes instead of freezing stale.
        let stall_probe_due = stall_resend_pending
            && gop_sender.is_visible()
            && gop_sender
                .next_stall_probe_deadline()
                .is_none_or(|d| Instant::now() >= d);
        if stall_probe_due {
            // Consume the pending probe up front so any zero-output path (encoder Err, empty
            // units, target_hz == 0, or failed resize Configure) never busy-spins on a past
            // deadline.
            stall_resend_pending = false;
        }
        let had_fresh_frame = batch.frame.is_some();
        let frame_to_encode = if let Some(fresh) = batch.frame {
            let (fw, fh) = fresh.size();
            if fw == 0 || fh == 0 {
                continue;
            }
            last_frame = Some(fresh);
            last_frame.as_ref()
        } else if (idr_trigger || stall_probe_due) && gop_sender.is_visible() {
            if let Some(ref mut cached) = last_frame {
                match cached {
                    MediaFrameInput::BgraCpu { pts_us, .. }
                    | MediaFrameInput::Nv12Cpu { pts_us, .. } => {
                        *pts_us = pts_us.saturating_add(1);
                    }
                }
            }
            last_frame.as_ref()
        } else {
            None
        };
        let Some(frame) = frame_to_encode else {
            continue;
        };
        let (fw, fh) = frame.size();
        if fw == 0 || fh == 0 {
            continue;
        }
        if fw != cur_w || fh != cur_h {
            log::info!("g3d-desk: capture geometry changed {cur_w}x{cur_h} -> {fw}x{fh}");
            if let Err(err) = gop_sender.handle_control(PairedControlMsg::Configure {
                serial: 0,
                width: fw,
                height: fh,
                target_hz: cfg.target_fps,
                max_kbps: cur_bitrate_kbps,
                scale_pct: 0,
            }) {
                log::warn!("g3d-desk: encoder resize to {fw}x{fh} failed: {err}");
                continue;
            }
            cur_w = fw;
            cur_h = fh;
            input_sink_shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_desktop_size(fw, fh);
            let geom = PairedControlMsg::DeskGeometry {
                width: fw,
                height: fh,
                scale_fp8: 256,
                virtual_output: cfg.virtual_output,
            };
            let _ = write_ctrl_msg(
                &mut *ctrl_writer_shared.lock().unwrap_or_else(|e| e.into_inner()),
                &geom,
            );
        }

        match gop_sender.submit_frame(frame) {
            Ok(out_frames) => {
                if out_frames.is_empty() {
                    if had_fresh_frame
                        && gop_sender.is_visible()
                        && gop_sender
                            .next_stall_probe_deadline()
                            .is_some_and(|d| Instant::now() < d)
                    {
                        stall_resend_pending = true;
                    }
                } else {
                    stall_resend_pending = false;
                    for df in out_frames {
                        if let Err(err) = write_data_frame(&mut data_writer, &df) {
                            log::info!("g3d-desk: viewer data_fd closed ({err})");
                            stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                    frames_sent += 1;
                }
            }
            Err(err) => {
                stall_resend_pending = false;
                log::warn!("g3d-desk: encode_frame failed: {err}");
            }
        }
    }

    // Teardown: guarantee all held remote keys are released and sockets are shut down cleanly.
    let fatal_err = mailbox.take_fatal_error().or_else(|| {
        input_sink_shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fatal_error()
    });
    mailbox.close();
    input_sink_shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release_all();
    if let Ok(mut cw) = ctrl_writer_shared.lock() {
        let _ = write_ctrl_msg(&mut *cw, &PairedControlMsg::Close);
        let _ = cw.shutdown(Shutdown::Both);
    }
    let _ = data_writer.shutdown(Shutdown::Both);
    let _ = ctrl_thread.join();
    let _ = data_rx_thread.join();
    if let Some(err) = fatal_err {
        log::warn!("g3d-desk: session ended due to fatal error after {frames_sent} frames: {err}");
        return Err(err);
    }
    log::info!("g3d-desk: session ended cleanly after {frames_sent} frames");
    Ok(())
}

/// Geometry and placement metadata for one captured OS monitor.
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "platform-neutral multi-monitor worker seam (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeskMonitorInfo {
    pub width: u16,
    pub height: u16,
    pub x: i32,
    pub y: i32,
}

/// Configuration for [`run_multi_monitor_desk_worker`].
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "platform-neutral multi-monitor worker seam (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
#[derive(Clone, Debug)]
pub struct MultiMonitorWorkerConfig {
    pub virtual_output: bool,
    pub caller: String,
    pub data_sock_path: PathBuf,
    pub codec_id: CodecId,
    pub target_fps: u16,
    pub bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
}

/// Platform-specific desktop capture and input backend driving [`run_multi_monitor_desk_worker`].
///
/// Implemented by Linux (`xdg-desktop-portal` + PipeWire + EIS) today and macOS
/// (`ScreenCaptureKit` + `CoreGraphics`) in Phase 3, keeping all sibling-monitor listener
/// registration, caller verification (`m3`), codec auto-upgrade, and session teardown in ONE
/// platform-neutral implementation.
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "platform-neutral multi-monitor worker seam (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
pub trait DeskHostBackend: Send + Sync {
    /// Captured monitor descriptors (`monitors.len() >= 1`).
    fn monitors(&self) -> &[DeskMonitorInfo];
    /// Frame mailbox for monitor `idx`.
    fn mailbox(&self, idx: usize) -> Arc<FrameMailbox>;
    /// Input sink for monitor `idx` (or [`NullInputSink`] if view-only).
    fn input_sink(&self, idx: usize) -> Box<dyn InputSink>;
    /// Optional dynamic virtual-monitor resize callback for monitor `0`.
    fn virtual_resize_callback(&self) -> Option<ResizeCallback>;
    /// Disconnect capture stream `idx` once its pane closes.
    fn disconnect_monitor(&self, idx: usize);
}

/// Choose the effective hardware codec for a capture of size `w x h`, automatically upgrading
/// H.264 to HEVC when either dimension exceeds H.264's 4096 px profile limit.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral multi-monitor worker seam (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
#[must_use]
pub fn effective_codec_for_size(codec_id: CodecId, w: u16, h: u16) -> CodecId {
    if codec_id == CodecId::H264AnnexB && (w > 4096 || h > 4096) {
        log::info!("g3d-desk: capture {w}x{h} exceeds H.264 4096 px limit; auto-upgrading to HEVC");
        CodecId::HevcAnnexB
    } else {
        codec_id
    }
}

/// RAII watcher that sets `cancel` if `ctrl_stream` hangs up while waiting on an OS capture
/// permission/portal dialog (`D5`), waking immediately via [`SelfPipe`] on drop (zero timers).
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral setup hangup watcher (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
pub struct CtrlHangupGuard {
    done: Arc<AtomicBool>,
    stop_pipe: Arc<SelfPipe>,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for CtrlHangupGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        self.stop_pipe.signal();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Watch `ctrl_stream` for peer hangup (`POLLHUP`/`POLLERR` + `POLLRDHUP` on Linux) until the
/// returned [`CtrlHangupGuard`] drops.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "platform-neutral setup hangup watcher (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
#[must_use]
pub fn watch_ctrl_hangup_during_setup(
    ctrl_stream: &UnixStream,
    cancel: Arc<AtomicBool>,
) -> Option<CtrlHangupGuard> {
    let stop_pipe = Arc::new(SelfPipe::new().ok()?);
    let cloned = ctrl_stream.try_clone().ok()?;
    let done = Arc::new(AtomicBool::new(false));
    let bg_done = Arc::clone(&done);
    let bg_pipe = Arc::clone(&stop_pipe);
    let join = thread::Builder::new()
        .name("g3d-setup-watch".to_owned())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            let hup_events = libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP;
            #[cfg(not(target_os = "linux"))]
            let hup_events = libc::POLLHUP | libc::POLLERR;

            while !bg_done.load(Ordering::Acquire) {
                let mut fds = [
                    libc::pollfd {
                        fd: cloned.as_raw_fd(),
                        events: hup_events,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: bg_pipe.read_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` is a valid 2-element `pollfd` array with open descriptors.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if (fds[1].revents & libc::POLLIN) != 0 || bg_done.load(Ordering::Acquire) {
                    bg_pipe.drain();
                    break;
                }
                if (fds[0].revents & hup_events) != 0 {
                    cancel.store(true, Ordering::Release);
                    break;
                }
            }
        })
        .ok()?;
    Some(CtrlHangupGuard {
        done,
        stop_pipe,
        join: Some(join),
    })
}

/// Platform-neutral multi-monitor desktop worker orchestration (`1..N` monitors).
///
/// Monitor `0` streams directly on `(ctrl_stream, data_stream)`. For every additional monitor
/// `1..N`, registers an ephemeral `stage.desk.mon.<pid>.<idx>/v1` listener on `data.sock`
/// BEFORE sending `DeskMonitors` on Monitor `0`, verifies `notice.caller == cfg.caller` (`m3`)
/// under a bounded 15 s accept timeout, and keeps the worker alive until every open monitor pane
/// disconnects.
///
/// # Errors
/// Returns an error if `backend` exposes no monitors or the primary encoder/session fails.
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        reason = "platform-neutral multi-monitor worker seam (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
    )
)]
pub fn run_multi_monitor_desk_worker<B: DeskHostBackend + 'static>(
    backend: Arc<B>,
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    cfg: MultiMonitorWorkerConfig,
) -> Result<(), String> {
    let monitors = backend.monitors().to_vec();
    if monitors.is_empty() {
        return Err("desktop capture backend returned zero monitors".to_owned());
    }

    let host = hostname_short();
    let pid = std::process::id();
    let mut sibling_specs = Vec::new();
    let mut sibling_threads = Vec::new();

    // Register ephemeral per-monitor `data.sock` listeners for monitors `1..N` BEFORE sending
    // `DeskMonitors` on Monitor 0 so Stage can dial them immediately with zero race.
    for (idx, mon) in monitors.iter().enumerate().skip(1) {
        let cap = format!("stage.desk.mon.{pid}.{idx}/v1");
        match DataSockListener::register(&cfg.data_sock_path, &cap, &["latest_wins"], true, 1) {
            Ok(mut listener) => {
                let label = format!("{host} monitor {}", idx + 1);
                sibling_specs.push(DeskMonitorSpec {
                    index: idx as u16,
                    label: label.clone(),
                    capability: cap.clone(),
                    width: mon.width,
                    height: mon.height,
                    x: mon.x,
                    y: mon.y,
                });
                let mb = backend.mailbox(idx);
                let backend_cb = Arc::clone(&backend);
                let sink = backend.input_sink(idx);
                let eff_codec = effective_codec_for_size(cfg.codec_id, mon.width, mon.height);
                let expected_caller = cfg.caller.clone();
                let w = mon.width;
                let h = mon.height;
                let target_fps = cfg.target_fps;
                let bitrate_kbps = cfg.bitrate_kbps;
                let max_bitrate_kbps = cfg.max_bitrate_kbps;
                let min_bitrate_kbps = cfg.min_bitrate_kbps;
                let join = thread::Builder::new()
                    .name(format!("g3d-desk-mon-{idx}"))
                    .spawn(move || {
                        // Bounded accept wait (15 s) and strict caller verification (m3) so an
                        // unrelated peer cannot hijack a sibling monitor channel.
                        match listener.accept_timeout(Duration::from_secs(15)) {
                            Ok(Some((notice, fds))) => {
                                if notice.caller != expected_caller {
                                    log::warn!(
                                        "g3d-desk mon[{idx}] rejected unexpected caller={} (expected={expected_caller})",
                                        notice.caller
                                    );
                                } else {
                                    let mut it = fds.into_iter();
                                    if let (Some(c_fd), Some(d_fd)) = (it.next(), it.next()) {
                                        drop(listener);
                                        match create_media_encoder(eff_codec) {
                                            Ok(enc) => {
                                                let _ = run_desk_session(
                                                    UnixStream::from(c_fd),
                                                    UnixStream::from(d_fd),
                                                    DeskSessionConfig {
                                                        title: label,
                                                        codec_id: eff_codec,
                                                        initial_width: w,
                                                        initial_height: h,
                                                        target_fps,
                                                        initial_bitrate_kbps: bitrate_kbps,
                                                        max_bitrate_kbps,
                                                        min_bitrate_kbps,
                                                        virtual_output: false,
                                                        max_virtual_dim: 4096,
                                                        sibling_monitors: Vec::new(),
                                                    },
                                                    enc,
                                                    Arc::clone(&mb),
                                                    sink,
                                                    None,
                                                );
                                            }
                                            Err(err) => {
                                                log::warn!(
                                                    "g3d-desk mon[{idx}] encoder init: {err}"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                log::info!("g3d-desk mon[{idx}] not dialed within 15 s; releasing");
                            }
                            Err(err) => {
                                log::warn!("g3d-desk mon[{idx}] accept failed: {err}");
                            }
                        }
                        mb.close();
                        backend_cb.disconnect_monitor(idx);
                    })
                    .map_err(|e| format!("spawn sibling monitor thread {idx}: {e}"))?;
                sibling_threads.push(join);
            }
            Err(err) => {
                log::warn!("g3d-desk: failed registering sibling monitor {idx} ({cap}): {err}");
            }
        }
    }

    let m0 = &monitors[0];
    let eff_codec0 = effective_codec_for_size(cfg.codec_id, m0.width, m0.height);
    let encoder0 = create_media_encoder(eff_codec0)?;
    let sink0 = backend.input_sink(0);
    let on_virtual_resize = backend.virtual_resize_callback();

    let title0 = if cfg.virtual_output {
        format!("{host} virtual ({})", cfg.caller)
    } else if monitors.len() > 1 {
        format!("{host} monitor 1")
    } else {
        format!("{host} desktop ({})", cfg.caller)
    };

    let mb0 = backend.mailbox(0);
    let res = run_desk_session(
        ctrl_stream,
        data_stream,
        DeskSessionConfig {
            title: title0,
            codec_id: eff_codec0,
            initial_width: m0.width,
            initial_height: m0.height,
            target_fps: cfg.target_fps,
            initial_bitrate_kbps: cfg.bitrate_kbps,
            max_bitrate_kbps: cfg.max_bitrate_kbps,
            min_bitrate_kbps: cfg.min_bitrate_kbps,
            virtual_output: cfg.virtual_output,
            max_virtual_dim: if eff_codec0 == CodecId::H264AnnexB {
                4096
            } else {
                7680
            },
            sibling_monitors: sibling_specs,
        },
        encoder0,
        Arc::clone(&mb0),
        sink0,
        on_virtual_resize,
    );

    mb0.close();
    backend.disconnect_monitor(0);

    // Keep worker alive while any sibling monitor pane is still open, then exit immediately.
    for j in sibling_threads {
        let _ = j.join();
    }
    for idx in 0..monitors.len() {
        backend.mailbox(idx).close();
    }
    res
}

/// Spawn a synthetic 60 FPS moving-gradient BGRA test-pattern producer into `mailbox`
/// (used for `--test-pattern` end-to-end verification without requiring a desktop portal prompt).
pub fn spawn_test_pattern_producer(
    mailbox: Arc<FrameMailbox>,
    width: u16,
    height: u16,
    fps: u16,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("g3d-desk-test-pattern".to_owned())
        .spawn(move || {
            let w = usize::from(width.max(64));
            let h = usize::from(height.max(64));
            let interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
            let start = Instant::now();
            let mut seq: u64 = 0;
            let mut buf = vec![0u8; w * h * 4];
            while !mailbox.is_closed() {
                let t0 = Instant::now();
                let phase = (seq * 4) as usize;
                for y in 0..h {
                    let row = &mut buf[y * w * 4..(y + 1) * w * 4];
                    let gy = ((y * 255) / h) as u8;
                    for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let gx = (((x + phase) * 255) / w) as u8;
                        let checker = if ((x + phase) / 64 + y / 64).is_multiple_of(2) {
                            220u8
                        } else {
                            40u8
                        };
                        px[0] = gx; // B
                        px[1] = gy; // G
                        px[2] = checker; // R
                        px[3] = 255; // A
                    }
                }
                mailbox.push_frame(MediaFrameInput::BgraCpu {
                    width: w as u16,
                    height: h as u16,
                    stride: (w * 4) as u32,
                    pts_us: start.elapsed().as_micros() as u64,
                    data: buf.clone(),
                });
                seq += 1;
                let elapsed = t0.elapsed();
                if let Some(rem) = interval.checked_sub(elapsed) {
                    thread::sleep(rem);
                }
            }
        })
        .expect("spawn test pattern thread")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use glyph_media::{write_ctrl_msg, RawBgraCodec};

    use super::*;

    struct RecordingSink {
        releases: Arc<AtomicUsize>,
        inputs: Arc<Mutex<Vec<SurfaceInput>>>,
    }

    impl InputSink for RecordingSink {
        fn set_desktop_size(&mut self, _width: u16, _height: u16) {}
        fn handle_input(&mut self, event: SurfaceInput) {
            self.inputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(event);
        }
        fn release_all(&mut self) {
            self.releases.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn desk_session_sends_hello_geometry_and_releases_keys_on_blur_hide_and_close() {
        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, mut peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        peer_data
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let releases = Arc::new(AtomicUsize::new(0));
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let sink = RecordingSink {
            releases: Arc::clone(&releases),
            inputs: Arc::clone(&inputs),
        };
        let mailbox = Arc::new(FrameMailbox::new());
        let mb_tx = Arc::clone(&mailbox);

        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "test desk".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 64,
                    initial_height: 64,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(RawBgraCodec::new()),
                mailbox,
                Box::new(sink),
                None,
            )
            .expect("run_desk_session");
        });

        let hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");
        assert!(matches!(
            hello,
            PairedControlMsg::Hello {
                width: 64,
                height: 64,
                ..
            }
        ));

        // Push a raw frame and verify StreamNew arrives on data_fd.
        mb_tx.push_frame(MediaFrameInput::BgraCpu {
            width: 64,
            height: 64,
            stride: 64 * 4,
            pts_us: 1000,
            data: vec![0xaa; 64 * 64 * 4],
        });
        let df = read_data_frame(&mut peer_data).expect("first DataFrame");
        assert!(matches!(df, DataFrame::StreamNew(_)));

        // Exercise ReleaseKeys + Visibility(false) + Close -> must release held keys and exit.
        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::ReleaseKeys).unwrap();
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::Visibility { visible: false },
        )
        .unwrap();
        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::Close).unwrap();

        worker.join().expect("worker joined cleanly");
        assert!(
            releases.load(Ordering::Relaxed) >= 3,
            "ReleaseKeys + Visibility(false) + teardown must all trigger release_all()"
        );
    }

    #[test]
    fn virtual_resize_debouncer_applies_trailing_edge_scale_only_and_max_dim_clamp() {
        let t0 = Instant::now();
        let mut d = VirtualResizeDebouncer::new(1920, 1080, 4096, Duration::from_millis(150));

        // Leading resize applies immediately and clamps to max_dim (4096) & even alignment (D10).
        assert_eq!(d.request(5121, 2881, 200, t0), Some((4096, 2880, 200)));
        assert!(d.next_deadline(t0).is_none());

        // Mid-drag resizes inside 150 ms coalesce into pending instead of being dropped (D9).
        assert_eq!(
            d.request(2000, 1200, 200, t0 + Duration::from_millis(30)),
            None
        );
        assert_eq!(
            d.request(2561, 1441, 200, t0 + Duration::from_millis(60)),
            None
        );
        assert!(d.poll_due(t0 + Duration::from_millis(100)).is_none());
        assert!(d.next_deadline(t0 + Duration::from_millis(100)).is_some());

        // Once 150 ms elapses, the final drag size (2560x1440) flushes on the trailing edge!
        assert_eq!(
            d.poll_due(t0 + Duration::from_millis(155)),
            Some((2560, 1440, 200))
        );
        assert!(d.next_deadline(t0 + Duration::from_millis(155)).is_none());

        // Scale-only change with unchanged dims applies immediately without waiting for resize (D9).
        assert_eq!(
            d.request(2560, 1440, 100, t0 + Duration::from_millis(160)),
            Some((2560, 1440, 100))
        );
    }

    #[test]
    fn effective_codec_upgrades_h264_above_4096_and_setup_hangup_wakes_immediately() {
        assert_eq!(
            effective_codec_for_size(CodecId::H264AnnexB, 3840, 2160),
            CodecId::H264AnnexB
        );
        assert_eq!(
            effective_codec_for_size(CodecId::H264AnnexB, 5120, 1440),
            CodecId::HevcAnnexB
        );
        assert_eq!(
            effective_codec_for_size(CodecId::Raw, 5120, 1440),
            CodecId::Raw
        );

        // Dropping guard wakes the poll thread immediately (0 ms self-pipe wakeup).
        let (peer, ctrl) = UnixStream::pair().expect("pair");
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = watch_ctrl_hangup_during_setup(&ctrl, Arc::clone(&cancel)).expect("guard");
        let t0 = Instant::now();
        drop(guard);
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(!cancel.load(Ordering::Acquire));

        // Peer disconnect flips `cancel = true` immediately via POLLHUP.
        let cancel2 = Arc::new(AtomicBool::new(false));
        let _guard2 = watch_ctrl_hangup_during_setup(&ctrl, Arc::clone(&cancel2)).expect("guard2");
        drop(peer);
        let deadline = Instant::now() + Duration::from_secs(1);
        while !cancel2.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(cancel2.load(Ordering::Acquire));
    }

    #[test]
    fn desk_session_reencodes_cached_frame_on_reveal_and_pli_when_capture_is_idle() {
        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, mut peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        peer_data
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mailbox = Arc::new(FrameMailbox::new());
        let mb_tx = Arc::clone(&mailbox);
        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "idle reveal test".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 32,
                    initial_height: 32,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(RawBgraCodec::new()),
                mailbox,
                Box::new(NullInputSink),
                None,
            )
            .expect("run_desk_session");
        });

        let _hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");

        // Push exactly ONE captured frame (simulating an idle KWin screen afterwards).
        mb_tx.push_frame(MediaFrameInput::BgraCpu {
            width: 32,
            height: 32,
            stride: 32 * 4,
            pts_us: 1000,
            data: vec![0x5a; 32 * 32 * 4],
        });
        let DataFrame::StreamNew(gop1_bytes) = read_data_frame(&mut peer_data).expect("GOP 1")
        else {
            panic!("expected initial StreamNew");
        };
        let (gop1_hdr, gop1_unit) =
            glyph_media::parse_gop_stream_new(&gop1_bytes).expect("parse GOP 1");
        assert_eq!(gop1_hdr.gop_id, 1);
        assert_eq!(gop1_unit.pts_us, 1000);

        // Hide then reveal WITHOUT pushing any new PipeWire frame -> must immediately emit GOP 2 IDR!
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::Visibility { visible: false },
        )
        .unwrap();
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::Visibility { visible: true },
        )
        .unwrap();
        let DataFrame::StreamNew(gop2_bytes) =
            read_data_frame(&mut peer_data).expect("cached frame IDR on reveal")
        else {
            panic!("expected StreamNew on Visibility(false -> true)");
        };
        let (gop2_hdr, gop2_unit) =
            glyph_media::parse_gop_stream_new(&gop2_bytes).expect("parse GOP 2");
        assert_eq!(gop2_hdr.gop_id, 2);
        assert!(gop2_unit.flags.is_idr());
        assert!(gop2_unit.pts_us > gop1_unit.pts_us);

        // Send PLI WITHOUT pushing any new PipeWire frame -> must immediately emit GOP 3 IDR!
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::Pli {
                last_good_gop: 2,
                reason: "test_idle_pli".to_owned(),
            },
        )
        .unwrap();
        let DataFrame::StreamNew(gop3_bytes) =
            read_data_frame(&mut peer_data).expect("cached frame IDR on PLI")
        else {
            panic!("expected StreamNew on Pli");
        };
        let (gop3_hdr, gop3_unit) =
            glyph_media::parse_gop_stream_new(&gop3_bytes).expect("parse GOP 3");
        assert_eq!(gop3_hdr.gop_id, 3);
        assert!(gop3_unit.flags.is_idr());
        assert!(gop3_unit.pts_us > gop2_unit.pts_us);

        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::Close).unwrap();
        worker.join().expect("worker joined cleanly");
    }

    #[test]
    fn desk_session_closes_ctrl_fd_and_returns_error_on_fatal_input_sink_disconnect() {
        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, _peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mailbox = Arc::new(FrameMailbox::new());
        let mb_fatal = Arc::clone(&mailbox);
        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "fatal input test".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 32,
                    initial_height: 32,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(RawBgraCodec::new()),
                mailbox,
                Box::new(NullInputSink),
                None,
            )
        });

        let _hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");
        // Simulate EisHub's on_fatal callback firing while session is idle.
        mb_fatal.close_with_error("EIS disconnected (Error): portal gone".to_owned());

        // Stage peer MUST receive Close promptly on ctrl_fd instead of silently dropping input.
        let close_msg = read_ctrl_msg(&mut peer_ctrl).expect("Close on fatal EIS error");
        assert!(matches!(close_msg, PairedControlMsg::Close));

        let res = worker.join().expect("worker joined");
        assert!(
            res.is_err_and(|e| e.contains("EIS disconnected")),
            "run_desk_session must propagate fatal EIS error"
        );
    }

    #[test]
    fn desk_session_ctrl_rx_propagates_input_sink_fatal_error_on_input() {
        struct FailingOnInputSink {
            fatal: Option<String>,
        }
        impl InputSink for FailingOnInputSink {
            fn set_desktop_size(&mut self, _width: u16, _height: u16) {}
            fn handle_input(&mut self, _event: glyph_port::SurfaceInput) {
                self.fatal = Some("EIS sink died on input".to_owned());
            }
            fn release_all(&mut self) {}
            fn fatal_error(&self) -> Option<String> {
                self.fatal.clone()
            }
        }

        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, _peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mailbox = Arc::new(FrameMailbox::new());
        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "ctrl rx fatal sink test".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 32,
                    initial_height: 32,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(RawBgraCodec::new()),
                mailbox,
                Box::new(FailingOnInputSink { fatal: None }),
                None,
            )
        });

        let _hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");
        write_ctrl_msg(
            &mut peer_ctrl,
            &PairedControlMsg::Input {
                event: glyph_port::SurfaceInput::PointerMotion {
                    x: 10.0,
                    y: 20.0,
                    mods: glyph_port::Modifiers::default(),
                },
            },
        )
        .expect("send input");

        let close_msg = read_ctrl_msg(&mut peer_ctrl).expect("Close after sink fatal");
        assert!(matches!(close_msg, PairedControlMsg::Close));

        let res = worker.join().expect("worker joined");
        assert!(
            res.is_err_and(|e| e.contains("EIS sink died on input")),
            "ctrl_rx must close session and propagate InputSink::fatal_error()"
        );
    }

    #[test]
    fn desk_session_resubmits_dropped_stall_frame_when_screen_goes_idle() {
        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, mut peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        peer_data
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mailbox = Arc::new(FrameMailbox::new());
        let mb_tx = Arc::clone(&mailbox);
        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "idle stall resend test".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 16,
                    initial_height: 16,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(RawBgraCodec::new()),
                mailbox,
                Box::new(NullInputSink),
                None,
            )
            .expect("run_desk_session");
        });

        let _hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");

        let mk = |pts_us: u64, byte: u8| MediaFrameInput::BgraCpu {
            width: 16,
            height: 16,
            stride: 16 * 4,
            pts_us,
            data: vec![byte; 16 * 16 * 4],
        };

        // Establish GOP 1 before entering a stall episode so STALLED_50MS sheds an active GOP.
        mb_tx.push_frame(mk(50, 0x01));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("initial GOP 1"),
            DataFrame::StreamNew(_)
        ));

        // Enter a stall episode (`STALLED_50MS`, srtt = 10 ms -> 250 ms probe deadline).
        let stalled = agent_dp_wire::PathTelemetry {
            srtt_us: 10_000,
            cwnd_bytes: 16_384,
            lost_packets: 1,
            max_datagram_payload: 1_200,
            tx_queue_age_ms: 60,
            flags: agent_dp_wire::TELEMETRY_FLAG_STALLED_50MS,
            pacing_rate_kbps: 2_000,
        };
        write_data_frame(&mut peer_data, &DataFrame::PathTelemetry(stalled)).unwrap();
        // Wait for the shed StreamReset so we know the session observed STALLED_50MS.
        let reset = read_data_frame(&mut peer_data).expect("stall shed reset");
        assert!(matches!(reset, DataFrame::StreamReset { .. }));

        // Emit 2 in-flight frames (saturating max_inflight_frames = 2), then a 3rd final hover
        // frame that gets shed by the stall cap, and then go completely idle (no more frames!).
        mb_tx.push_frame(mk(100, 0x11));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("frame 1"),
            DataFrame::StreamNew(_)
        ));
        mb_tx.push_frame(mk(200, 0x22));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("frame 2"),
            DataFrame::StreamAppend(_)
        ));
        // Frame 3 arrives while stall-capped (inside 250 ms window) and screen then stays idle!
        mb_tx.push_frame(mk(300, 0x33));

        // Without ANY further captured frames, session MUST wake at the ~250 ms silence-supervision
        // deadline and deliver the cached 3rd frame (`pts_us >= 300`).
        let DataFrame::StreamAppend(probe_bytes) =
            read_data_frame(&mut peer_data).expect("idle stall probe resend")
        else {
            panic!("expected StreamAppend for stall-probe resend of cached frame 3");
        };
        let probe_unit = glyph_media::parse_au(&probe_bytes, CodecId::Raw, 1).expect("parse au");
        assert!(
            probe_unit.pts_us >= 300,
            "re-probed frame must carry cached frame 3's pts_us, got {}",
            probe_unit.pts_us
        );

        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::Close).unwrap();
        worker.join().expect("worker joined cleanly");
    }

    #[test]
    fn desk_session_stall_probe_failure_does_not_busy_spin() {
        use std::sync::atomic::AtomicUsize;

        struct FailOnProbeEncoder {
            inner: RawBgraCodec,
            calls: Arc<AtomicUsize>,
            fail_from_call: usize,
            probe_tx: std::sync::mpsc::SyncSender<usize>,
        }
        impl glyph_media::MediaEncoder for FailOnProbeEncoder {
            fn codec_id(&self) -> CodecId {
                self.inner.codec_id()
            }
            fn configure(&mut self, cfg: glyph_media::MediaEncoderConfig) -> Result<(), String> {
                self.inner.configure(cfg)
            }
            fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
                self.inner.reconfigure_bitrate(bitrate_kbps)
            }
            fn request_idr(&mut self) {
                self.inner.request_idr();
            }
            fn encode(
                &mut self,
                frame: &MediaFrameInput,
            ) -> Result<Vec<glyph_media::EncodedUnit>, String> {
                let n = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
                if n >= self.fail_from_call {
                    let _ = self.probe_tx.try_send(n);
                    return Err("simulated encoder failure on probe".to_owned());
                }
                self.inner.encode(frame)
            }
        }

        let (host_ctrl, mut peer_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (host_data, mut peer_data) = UnixStream::pair().expect("data pair");
        peer_ctrl
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        peer_data
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let encode_calls = Arc::new(AtomicUsize::new(0));
        let calls_enc = Arc::clone(&encode_calls);
        let (probe_tx, probe_rx) = std::sync::mpsc::sync_channel::<usize>(4);
        let mailbox = Arc::new(FrameMailbox::new());
        let mb_tx = Arc::clone(&mailbox);
        let worker = thread::spawn(move || {
            run_desk_session(
                host_ctrl,
                host_data,
                DeskSessionConfig {
                    title: "stall probe no-spin test".to_owned(),
                    codec_id: CodecId::Raw,
                    initial_width: 16,
                    initial_height: 16,
                    target_fps: 60,
                    initial_bitrate_kbps: 8_000,
                    max_bitrate_kbps: 20_000,
                    min_bitrate_kbps: 2_000,
                    virtual_output: false,
                    max_virtual_dim: 4096,
                    sibling_monitors: Vec::new(),
                },
                Box::new(FailOnProbeEncoder {
                    inner: RawBgraCodec::new(),
                    calls: calls_enc,
                    fail_from_call: 4, // calls 1..=3 succeed; call 4 (the due stall probe) fails
                    probe_tx,
                }),
                mailbox,
                Box::new(NullInputSink),
                None,
            )
            .expect("run_desk_session");
        });

        let _hello = read_ctrl_msg(&mut peer_ctrl).expect("Hello");
        let mk = |pts_us: u64, byte: u8| MediaFrameInput::BgraCpu {
            width: 16,
            height: 16,
            stride: 16 * 4,
            pts_us,
            data: vec![byte; 16 * 16 * 4],
        };

        // Call 1: initial GOP 1.
        mb_tx.push_frame(mk(50, 0x01));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("GOP 1"),
            DataFrame::StreamNew(_)
        ));
        // Trigger STALLED_50MS (250 ms probe window).
        let stalled = agent_dp_wire::PathTelemetry {
            srtt_us: 10_000,
            cwnd_bytes: 16_384,
            lost_packets: 1,
            max_datagram_payload: 1_200,
            tx_queue_age_ms: 60,
            flags: agent_dp_wire::TELEMETRY_FLAG_STALLED_50MS,
            pacing_rate_kbps: 2_000,
        };
        write_data_frame(&mut peer_data, &DataFrame::PathTelemetry(stalled)).unwrap();
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("shed reset"),
            DataFrame::StreamReset { .. }
        ));
        // Calls 2 & 3 saturate max_inflight_frames = 2.
        mb_tx.push_frame(mk(100, 0x11));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("frame 2"),
            DataFrame::StreamNew(_)
        ));
        mb_tx.push_frame(mk(200, 0x22));
        assert!(matches!(
            read_data_frame(&mut peer_data).expect("frame 3"),
            DataFrame::StreamAppend(_)
        ));
        // Frame 4 is shed by stall cap -> arms stall_resend_pending for ~250 ms.
        mb_tx.push_frame(mk(300, 0x33));

        // Due stall probe fires once (call 4), then session must go idle with zero re-entry.
        assert_eq!(
            probe_rx.recv_timeout(Duration::from_secs(2)),
            Ok(4),
            "due stall probe must fire once"
        );
        assert_eq!(
            probe_rx.recv_timeout(Duration::from_millis(120)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "failed stall probe must NOT busy-spin on a past deadline"
        );
        assert_eq!(encode_calls.load(Ordering::Acquire), 4);

        write_ctrl_msg(&mut peer_ctrl, &PairedControlMsg::Close).unwrap();
        worker.join().expect("worker joined cleanly");
    }
}
