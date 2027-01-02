//! Real-time `stage.desk.rt/v1` RFC 9221 QUIC datagram audio worker & `audio-test` diagnostic.
//!
//! Runs completely GPU-free (`0 MiB` VRAM idle AND active):
//! - Streams **2.5 ms (`120`-sample) stereo 48 kHz Opus `RESTRICTED_LOWDELAY`** packets (`~50 B`)
//!   over `DataFrame::Datagram` on `data_fd` (zero heap allocation on the PipeWire RT capture path).
//! - Echoes `DeskRtDatagram::ClockPing` -> `ClockPong` immediately on `data_fd` for exact RTT &
//!   jitter telemetry.
//! - Honors `PairedControlMsg::AudioConfig { enabled, .. }` on `ctrl_fd` so muted viewers drop to
//!   `0 bps` audio immediately.

use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{read_data_frame, write_data_frame, DataFrame};
use glyph_media::wire::{
    monotonic_clock_us, AUDIO_OPUS_RED_HEADER_LEN, MAX_AUDIO_RED_FRAMES, MAX_DESK_RT_DATAGRAM_BYTES,
};
use glyph_media::{
    boost_audio_thread_qos, read_ctrl_msg, write_ctrl_msg, AudioJitterFeeder, AudioOutputStream,
    AudioPlayoutBuffer, DeskRtDatagram, OpusLowDelayEncoder, PairedControlMsg, AUDIO_CHANNELS,
    AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_FLOATS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES,
    AUDIO_FRAME_US, AUDIO_MAX_PACKET_BYTES, AUDIO_SAMPLE_RATE, CAP_DESK_RT,
};

use crate::data_sock::open_split_stream;
use crate::supervisor::{send_shutdown_close, StopSignal, WORKER_SHUTDOWN_REASON};

/// Default piggybacked redundancy depth (`K = 2` prior frames `[seq-1, seq-2]`): recovers both
/// 1- and 2-packet Wi-Fi bursts with 0 PLC at ~170 B/pkt (15% of MTU), and keeps a 6-packet drop
/// strictly below Apple AudioToolbox's PLC `#6` cliff (`4` PLC + `2` lossless recoveries).
const DEFAULT_AUDIO_RED_DEPTH: usize = 2;

/// Bounded 3-slot ring of the last encoded Opus payloads for zero-extra-CPU piggybacked redundancy
/// (`DeskRtDatagram::AudioOpusRed`), cleared across mute/unmute so stale pre-mute payloads are
/// never piggybacked onto post-unmute packets.
struct AudioRedHistory {
    slots: [Vec<u8>; MAX_AUDIO_RED_FRAMES],
    /// Index of the most recently recorded payload (`0..MAX_AUDIO_RED_FRAMES`).
    head: usize,
    /// Number of valid contiguous prior frames currently stored (`0..=MAX_AUDIO_RED_FRAMES`).
    len: usize,
    /// Sequence number of `slots[head]`, enforcing exact `[seq-1, seq-2, ...]` contiguity.
    last_seq: Option<u32>,
    /// Target number of prior frames to piggyback (`0..=MAX_AUDIO_RED_FRAMES`).
    depth: usize,
}

impl AudioRedHistory {
    fn new(depth: usize) -> Self {
        Self {
            slots: std::array::from_fn(|_| Vec::new()),
            head: 0,
            len: 0,
            last_seq: None,
            depth: depth.min(MAX_AUDIO_RED_FRAMES),
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.last_seq = None;
    }

    fn get_newest(&self, offset: usize) -> &[u8] {
        debug_assert!(offset < self.len);
        let idx = (self.head + MAX_AUDIO_RED_FRAMES - offset) % MAX_AUDIO_RED_FRAMES;
        &self.slots[idx]
    }

    fn record(&mut self, seq: u32, payload: &[u8]) {
        if self.len == 0 {
            self.head = 0;
            self.len = 1;
        } else {
            self.head = (self.head + 1) % MAX_AUDIO_RED_FRAMES;
            self.len = (self.len + 1).min(MAX_AUDIO_RED_FRAMES);
        }
        let slot = &mut self.slots[self.head];
        slot.clear();
        slot.extend_from_slice(payload);
        self.last_seq = Some(seq);
    }

    /// Build an MTU-bounded [`DeskRtDatagram::AudioOpusRed`] carrying `primary` plus up to
    /// `self.depth` prior frames ordered newest-first (`[seq-1, seq-2, ...]`), trimming older
    /// redundant frames dynamically if needed so a large primary frame never drops, and record
    /// `primary` into the history ring.
    fn build_and_record(
        &mut self,
        seq: u32,
        timestamp_48k: u32,
        capture_mono_us: u64,
        primary: &[u8],
    ) -> DeskRtDatagram {
        if self
            .last_seq
            .is_some_and(|prev| seq != prev.wrapping_add(1))
        {
            self.clear();
        }
        let max_red = self.depth.min(self.len);
        let mut redundant = Vec::with_capacity(max_red);
        let mut budget = AUDIO_OPUS_RED_HEADER_LEN + 2 + primary.len();
        for offset in 0..max_red {
            let prior = self.get_newest(offset);
            let needed = 2 + prior.len();
            if budget.saturating_add(needed) > MAX_DESK_RT_DATAGRAM_BYTES {
                // Stop immediately rather than skipping an offset, preserving exact `[seq-1, seq-2, ...]`.
                break;
            }
            redundant.push(prior.to_vec());
            budget += needed;
        }
        self.record(seq, primary);
        DeskRtDatagram::AudioOpusRed {
            seq,
            timestamp_48k,
            capture_mono_us,
            primary: primary.to_vec(),
            redundant,
        }
    }
}

/// Platform-neutral active audio capture handle stopped cleanly on worker exit.
pub trait AudioCaptureHandle: Send {
    fn stop(self: Box<Self>);
}

struct TestToneCaptureHandle {
    join: Option<thread::JoinHandle<()>>,
}

impl AudioCaptureHandle for TestToneCaptureHandle {
    fn stop(mut self: Box<Self>) {
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn spawn_test_tone_capture(
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
) -> Result<Box<dyn AudioCaptureHandle>, String> {
    let join = thread::Builder::new()
        .name("g3d-desk-rt-tone".to_owned())
        .spawn(move || generate_test_tone(tx, stop))
        .map_err(|e| format!("spawn test-tone thread: {e}"))?;
    Ok(Box::new(TestToneCaptureHandle { join: Some(join) }))
}

fn spawn_system_audio_capture(
    target_sink: Option<&str>,
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
    capture_drops: Arc<AtomicU64>,
) -> Result<Box<dyn AudioCaptureHandle>, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(crate::linux::spawn_pipewire_audio_capture_target(
            target_sink.map(str::to_owned),
            tx,
            stop,
            capture_drops,
        )?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target_sink, capture_drops);
        // Phase 3 wires ScreenCaptureKit audio capture on macOS; fall back cleanly to synthetic
        // tone on non-Linux hosts in the interim.
        spawn_test_tone_capture(tx, stop)
    }
}

/// Run one ephemeral `stage.desk.rt/v1` audio worker session until the viewer disconnects or
/// `worker_stop` triggers (`SIGTERM` / `SIGINT`), sending `PairedControlMsg::Close { reason }` on
/// graceful daemon shutdown, tearing down capture, joining reader threads, and returning `Ok(())`.
///
/// # Errors
/// Returns an error if Opus or the OS audio capture source fails to initialize.
pub(crate) fn run_rt_audio_worker(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    caller: &str,
    test_tone: bool,
    worker_stop: Option<Arc<StopSignal>>,
) -> Result<(), String> {
    run_rt_audio_worker_inner(
        ctrl_stream,
        data_stream,
        caller,
        None,
        test_tone,
        None,
        worker_stop,
    )
}

/// Like [`run_rt_audio_worker`], optionally capturing exclusively from a named isolated audio sink
/// (e.g. a per-app PipeWire `support.null-audio-sink` for `stage.app.<id>.rt/v1`) and observing
/// an external `external_stop` signal so teardown never blocks on a silent/partitioned viewer.
///
/// # Errors
/// Returns an error if Opus or the OS audio capture source fails to initialize.
#[cfg_attr(
    all(not(target_os = "linux"), not(test)),
    expect(
        dead_code,
        reason = "used by Linux single-app Wayland worker (wayland_app.rs) and unit tests"
    )
)]
pub fn run_rt_audio_worker_for_sink(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    caller: &str,
    target_sink: Option<&str>,
    test_tone: bool,
    external_stop: Option<Arc<AtomicBool>>,
) -> Result<(), String> {
    run_rt_audio_worker_inner(
        ctrl_stream,
        data_stream,
        caller,
        target_sink,
        test_tone,
        external_stop,
        None,
    )
}

fn run_rt_audio_worker_inner(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    caller: &str,
    target_sink: Option<&str>,
    test_tone: bool,
    external_stop: Option<Arc<AtomicBool>>,
    worker_stop: Option<Arc<StopSignal>>,
) -> Result<(), String> {
    if worker_stop.as_ref().is_some_and(|s| s.is_stopped()) {
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        return Ok(());
    }
    if external_stop
        .as_ref()
        .is_some_and(|ext| ext.load(Ordering::Acquire))
    {
        let _ = ctrl_stream.shutdown(Shutdown::Both);
        let _ = data_stream.shutdown(Shutdown::Both);
        return Ok(());
    }
    let mut ctrl_writer = ctrl_stream
        .try_clone()
        .map_err(|e| format!("clone rt ctrl_fd: {e}"))?;
    let mut ctrl_reader = ctrl_stream;
    let data_writer = Arc::new(Mutex::new(
        data_stream
            .try_clone()
            .map_err(|e| format!("clone rt data_fd: {e}"))?,
    ));
    let mut data_reader = data_stream;

    let mut encoder = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS)?;

    // Announce 48 kHz stereo 2.5 ms (`120` samples) Opus session on `ctrl_fd`.
    let _ = write_ctrl_msg(
        &mut ctrl_writer,
        &PairedControlMsg::AudioConfig {
            enabled: true,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
            frame_samples: AUDIO_FRAME_SAMPLES as u16,
            mute_local: false,
        },
    );

    let stop = Arc::new(AtomicBool::new(false));
    let is_stopped = || {
        stop.load(Ordering::Acquire)
            || external_stop
                .as_ref()
                .is_some_and(|ext| ext.load(Ordering::Acquire))
    };
    let audio_enabled = Arc::new(AtomicBool::new(true));
    let red_reset = Arc::new(AtomicBool::new(false));
    let (pcm_tx, pcm_rx) = mpsc::sync_channel::<[f32; AUDIO_FRAME_FLOATS]>(16);

    let _worker_stop_hook = worker_stop.as_ref().map(|ws| {
        let hook_stop = Arc::clone(&stop);
        let wake_tx = pcm_tx.clone();
        ws.on_stop(move || {
            hook_stop.store(true, Ordering::Release);
            let _ = wake_tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
        })
    });

    // `ctrl_fd` reader: handles mute/unmute (`AudioConfig`) and clean disconnect (`Close`/EOF).
    let cr_stop = Arc::clone(&stop);
    let cr_wake_tx = pcm_tx.clone();
    let cr_enabled = Arc::clone(&audio_enabled);
    let cr_red_reset = Arc::clone(&red_reset);
    let cr_data_ctl = data_reader.try_clone().ok();
    let ctrl_join = thread::Builder::new()
        .name("g3d-desk-rt-ctrl".to_owned())
        .spawn(move || loop {
            match read_ctrl_msg(&mut ctrl_reader) {
                Ok(PairedControlMsg::AudioConfig { enabled, .. }) => {
                    let prev = cr_enabled.swap(enabled, Ordering::AcqRel);
                    if prev != enabled || !enabled {
                        cr_red_reset.store(true, Ordering::Release);
                    }
                    log::info!("g3d-desk rt: AudioConfig enabled={enabled}");
                }
                Ok(PairedControlMsg::Close { .. }) | Err(_) => {
                    cr_stop.store(true, Ordering::Release);
                    let _ = cr_wake_tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
                    if let Some(ref d) = cr_data_ctl {
                        let _ = d.shutdown(Shutdown::Both);
                    }
                    break;
                }
                Ok(_) => {}
            }
        })
        .map_err(|e| format!("spawn rt ctrl reader: {e}"))?;

    // `data_fd` reader: immediately echoes `ClockPing` -> `ClockPong` for live RTT measurement.
    let dr_stop = Arc::clone(&stop);
    let dr_wake_tx = pcm_tx.clone();
    let dr_writer = Arc::clone(&data_writer);
    let dr_ctrl_ctl = ctrl_writer.try_clone().ok();
    let data_join = thread::Builder::new()
        .name("g3d-desk-rt-rx".to_owned())
        .spawn(move || loop {
            match read_data_frame(&mut data_reader) {
                Ok(DataFrame::Datagram(bytes)) => {
                    if let Ok(DeskRtDatagram::ClockPing { ping_id, t0_us, .. }) =
                        DeskRtDatagram::from_bytes(&bytes)
                    {
                        let pong = DeskRtDatagram::ClockPong {
                            ping_id,
                            t0_us,
                            t1_us: monotonic_clock_us(),
                        };
                        if let Ok(raw) = pong.to_bytes() {
                            let mut w = dr_writer.lock().unwrap_or_else(|e| e.into_inner());
                            if write_data_frame(&mut *w, &DataFrame::Datagram(raw)).is_err() {
                                dr_stop.store(true, Ordering::Release);
                                let _ = dr_wake_tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
                                break;
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if !dr_stop.swap(true, Ordering::AcqRel) {
                        let _ = dr_wake_tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
                        if let Some(ref c) = dr_ctrl_ctl {
                            let _ = c.shutdown(Shutdown::Both);
                        }
                    }
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn rt data reader: {e}"))?;

    let capture_drops = Arc::new(AtomicU64::new(0));

    let capture_handle: Box<dyn AudioCaptureHandle> = if test_tone {
        spawn_test_tone_capture(pcm_tx, Arc::clone(&stop))?
    } else {
        spawn_system_audio_capture(
            target_sink,
            pcm_tx,
            Arc::clone(&stop),
            Arc::clone(&capture_drops),
        )?
    };

    log::info!(
        "g3d-desk rt: streaming 2.5 ms 48 kHz stereo Opus (red_depth={DEFAULT_AUDIO_RED_DEPTH}) to caller={caller} (test_tone={test_tone})"
    );

    let mut opus_buf = vec![0u8; AUDIO_MAX_PACKET_BYTES];
    let mut red_history = AudioRedHistory::new(DEFAULT_AUDIO_RED_DEPTH);
    let mut seq: u32 = 0;
    let mut timestamp_48k: u32 = 0;
    let mut packets_sent: u64 = 0;

    while !is_stopped() {
        let pcm = if external_stop.is_some() {
            match pcm_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(p) => p,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match pcm_rx.recv() {
                Ok(p) => p,
                Err(_) => break,
            }
        };
        if is_stopped() {
            break;
        }
        if !audio_enabled.load(Ordering::Acquire) {
            red_history.clear();
            red_reset.store(false, Ordering::Release);
            timestamp_48k = timestamp_48k.wrapping_add(AUDIO_FRAME_SAMPLES as u32);
            continue;
        }
        if red_reset.swap(false, Ordering::AcqRel) {
            red_history.clear();
        }
        let nbytes = match encoder.encode_frame(&pcm, &mut opus_buf) {
            Ok(n) if n > 0 => n,
            Ok(_) => continue,
            Err(err) => {
                log::warn!("g3d-desk rt: Opus encode error: {err}");
                continue;
            }
        };
        let dgram = red_history.build_and_record(
            seq,
            timestamp_48k,
            monotonic_clock_us(),
            &opus_buf[..nbytes],
        );
        seq = seq.wrapping_add(1);
        timestamp_48k = timestamp_48k.wrapping_add(AUDIO_FRAME_SAMPLES as u32);
        let Ok(wire) = dgram.to_bytes() else {
            continue;
        };
        let mut w = data_writer.lock().unwrap_or_else(|e| e.into_inner());
        if write_data_frame(&mut *w, &DataFrame::Datagram(wire)).is_err() {
            stop.store(true, Ordering::Release);
            break;
        }
        packets_sent += 1;
    }

    stop.store(true, Ordering::Release);
    // Drop `pcm_rx` BEFORE stopping/joining `capture_handle` so a test-tone producer blocked in
    // `SyncSender::send` on a full channel immediately receives `Disconnected` and exits.
    drop(pcm_rx);
    let graceful_shutdown = worker_stop.as_ref().is_some_and(|s| s.is_stopped());
    if graceful_shutdown {
        let _ = write_ctrl_msg(
            &mut ctrl_writer,
            &PairedControlMsg::close_with_reason(Some(WORKER_SHUTDOWN_REASON.to_owned())),
        );
    }
    // Send FIN after `Close` (`Shutdown::Write`) and unblock `ctrl_reader` on `ctrl_join`
    // (`Shutdown::Read`) even when `external_stop` fired with an idle/partitioned viewer.
    let _ = ctrl_writer.shutdown(Shutdown::Write);
    let _ = ctrl_writer.shutdown(Shutdown::Read);
    if let Ok(w) = data_writer.lock() {
        let _ = w.shutdown(Shutdown::Both);
    }
    capture_handle.stop();
    let _ = ctrl_join.join();
    let _ = data_join.join();
    let drops = capture_drops.load(Ordering::Relaxed);
    if drops > 0 {
        log::warn!(
            "g3d-desk rt: audio capture channel dropped {drops} PCM frames (caller={caller})"
        );
    }
    log::info!(
        "g3d-desk rt: session ended cleanly after {packets_sent} packets (capture_drops={drops}, caller={caller})"
    );
    Ok(())
}

/// Generate a crisp 440 Hz stereo sine wave with a 2.5 ms 880 Hz click every 500 ms, paced at
/// exact 2.5 ms boundaries for end-to-end audio latency and glitch diagnostics.
fn generate_test_tone(tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>, stop: Arc<AtomicBool>) {
    let start = Instant::now();
    let mut frame_idx: u64 = 0;
    let mut sample_idx: u64 = 0;
    while !stop.load(Ordering::Acquire) {
        let target = start + Duration::from_micros(frame_idx * AUDIO_FRAME_US);
        let now = Instant::now();
        if target > now {
            thread::sleep(target - now);
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        let is_click = frame_idx.is_multiple_of(200); // 200 * 2.5 ms = 500 ms marker click
        let freq = if is_click { 880.0f32 } else { 440.0f32 };
        let amp = if is_click { 0.45f32 } else { 0.18f32 };
        let mut pcm = [0.0f32; AUDIO_FRAME_FLOATS];
        for i in 0..AUDIO_FRAME_SAMPLES {
            let t = (sample_idx as f32) / (AUDIO_SAMPLE_RATE as f32);
            let s = amp * (2.0 * std::f32::consts::PI * freq * t).sin();
            pcm[i * 2] = s;
            pcm[i * 2 + 1] = s;
            sample_idx += 1;
        }
        if tx.send(pcm).is_err() {
            break;
        }
        frame_idx += 1;
    }
    stop.store(true, Ordering::Release);
    let _ = tx.try_send([0.0f32; AUDIO_FRAME_FLOATS]);
}

/// Stereo frames pulled per simulated silent-drain callback (matches 128-frame CoreAudio/PipeWire
/// hardware quantum at 48 kHz = `2.666667 ms`).
const SILENT_DRAIN_CALLBACK_FRAMES: usize = 128;

/// Exact monotonic offset from stream start for audio callback `callback_index`
/// (`callback_index * frames_per_callback` samples at `sample_rate_hz`).
///
/// Computing from a fixed anchor via exact integer division avoids both the cumulative `+0.333 us`
/// rounding drift of `+2_667 us` steps and scheduler wake-jitter accumulation that otherwise slow
/// simulated playback below 48 kHz and fabricate overflow trims.
fn monotonic_callback_offset(
    callback_index: u64,
    frames_per_callback: u32,
    sample_rate_hz: u32,
) -> Duration {
    debug_assert!(sample_rate_hz > 0, "sample_rate_hz must be non-zero");
    let total_nanos =
        u128::from(callback_index) * u128::from(frames_per_callback) * 1_000_000_000u128
            / u128::from(sample_rate_hz.max(1));
    let secs = (total_nanos / 1_000_000_000u128) as u64;
    let subsec_nanos = (total_nanos % 1_000_000_000u128) as u32;
    Duration::new(secs, subsec_nanos)
}

/// Dedicated silent-drain consumer thread for `g3d-desk audio-test --no-play`.
///
/// Runs independently of the socket-receive loop so network stalls genuinely drain the playout
/// ring (exposing real underruns instead of pausing the consumer), paced against an exact 48 kHz
/// monotonic schedule from the first packet's arrival.
struct SilentDrainHandle {
    stop: Arc<AtomicBool>,
    start_tx: Option<mpsc::SyncSender<Instant>>,
    join: thread::JoinHandle<f32>,
}

impl SilentDrainHandle {
    fn spawn(playout: Arc<AudioPlayoutBuffer>, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let (start_tx, start_rx) = mpsc::sync_channel::<Instant>(1);
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("g3d-desk-audio-drain".to_owned())
            .spawn(move || {
                boost_audio_thread_qos();
                let Ok(drain_start) = start_rx.recv() else {
                    return 0.0;
                };
                let mut drain_scratch = [0.0f32; SILENT_DRAIN_CALLBACK_FRAMES * 2];
                let mut peak_abs: f32 = 0.0;
                let mut callback_index: u64 = 1;
                while !thread_stop.load(Ordering::Acquire) {
                    let target_at = drain_start
                        + monotonic_callback_offset(
                            callback_index,
                            SILENT_DRAIN_CALLBACK_FRAMES as u32,
                            AUDIO_SAMPLE_RATE,
                        );
                    let now = Instant::now();
                    if target_at > now {
                        thread::sleep(target_at - now);
                    }
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    playout.read_interleaved_rt(&mut drain_scratch);
                    for &sample in &drain_scratch {
                        let abs = sample.abs();
                        if abs > peak_abs {
                            peak_abs = abs;
                        }
                    }
                    callback_index += 1;
                }
                peak_abs
            })
            .map_err(|e| format!("spawn audio-test silent-drain thread: {e}"))?;
        Ok(Self {
            stop,
            start_tx: Some(start_tx),
            join,
        })
    }

    fn notify_first_packet(&mut self) {
        if let Some(tx) = self.start_tx.take() {
            let _ = tx.send(Instant::now());
        }
    }

    fn stop_and_join(mut self) -> f32 {
        self.stop.store(true, Ordering::Release);
        drop(self.start_tx.take());
        self.join.join().unwrap_or(0.0)
    }
}

/// Built-in `g3d-desk audio-test <host>` diagnostic measuring real RTT, inter-arrival jitter,
/// Opus packet loss / PLC count, underruns, actual mean ring depth, and measured OS device output
/// latency over `stage.desk.rt/v1`.
///
/// # Errors
/// Returns an error if dialing `stage.desk.rt/v1` or initializing the Opus decoder fails.
pub fn run_audio_test_client(
    data_sock_path: &Path,
    host: &str,
    seconds: u16,
    play_audio: bool,
) -> Result<(), String> {
    boost_audio_thread_qos();

    let duration = Duration::from_secs(u64::from(seconds.max(1)));
    let (mut ctrl_stream, data_stream) =
        open_split_stream(data_sock_path, host, CAP_DESK_RT, "datagram")?;
    let mut data_writer = data_stream
        .try_clone()
        .map_err(|e| format!("clone audio-test data_fd: {e}"))?;
    let mut data_reader = data_stream;
    let _ = data_reader.set_read_timeout(Some(Duration::from_millis(100)));

    let playout = AudioPlayoutBuffer::new();
    let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout))?;
    let stop = Arc::new(AtomicBool::new(false));
    let audio_out = if play_audio {
        Some(AudioOutputStream::start(
            Arc::clone(&playout),
            "g3d-desk-audio-test",
        )?)
    } else {
        None
    };
    let mut silent_drain = if !play_audio {
        Some(SilentDrainHandle::spawn(
            Arc::clone(&playout),
            Arc::clone(&stop),
        )?)
    } else {
        None
    };

    let start = Instant::now();

    // Send 10 Hz `ClockPing` datagrams while the test runs.
    let ping_stop = Arc::clone(&stop);
    let ping_thread = match thread::Builder::new()
        .name("g3d-desk-audio-ping".to_owned())
        .spawn(move || {
            let mut ping_id: u32 = 1;
            while !ping_stop.load(Ordering::Acquire) {
                let ping = DeskRtDatagram::ClockPing {
                    ping_id,
                    t0_us: start.elapsed().as_micros() as u64,
                    t1_us: 0,
                };
                if let Ok(raw) = ping.to_bytes() {
                    if write_data_frame(&mut data_writer, &DataFrame::Datagram(raw)).is_err() {
                        break;
                    }
                }
                ping_id = ping_id.wrapping_add(1);
                thread::sleep(Duration::from_millis(100));
            }
        }) {
        Ok(handle) => handle,
        Err(e) => {
            if let Some(drain) = silent_drain {
                let _ = drain.stop_and_join();
            }
            return Err(format!("spawn audio-test ping thread: {e}"));
        }
    };

    let mut rx_packets: u64 = 0;
    let mut rx_bytes: u64 = 0;
    let mut seq_gaps: u64 = 0;
    let mut out_of_order: u64 = 0;
    let mut last_seq: Option<u32> = None;
    let mut prev_capture_us: Option<u64> = None;
    let mut prev_arrival_us: Option<u64> = None;
    let mut tx_gaps_us: Vec<u64> = Vec::with_capacity(4096);
    let mut rx_gaps_us: Vec<u64> = Vec::with_capacity(4096);
    let mut prev_transit_us: Option<i64> = None;
    let mut jitter_us: f64 = 0.0;
    let mut rtts_us: Vec<u64> = Vec::new();

    while start.elapsed() < duration {
        match read_data_frame(&mut data_reader) {
            Ok(DataFrame::Datagram(bytes)) => {
                let Ok(dgram) = DeskRtDatagram::from_bytes(&bytes) else {
                    continue;
                };
                let audio_pkt = match dgram {
                    DeskRtDatagram::AudioOpus {
                        seq,
                        capture_mono_us,
                        payload,
                        ..
                    } => Some((seq, capture_mono_us, payload, Vec::new())),
                    DeskRtDatagram::AudioOpusRed {
                        seq,
                        capture_mono_us,
                        primary,
                        redundant,
                        ..
                    } => Some((seq, capture_mono_us, primary, redundant)),
                    DeskRtDatagram::ClockPong { t0_us, .. } => {
                        let now_us = start.elapsed().as_micros() as u64;
                        rtts_us.push(now_us.saturating_sub(t0_us));
                        None
                    }
                    _ => None,
                };
                if let Some((seq, capture_mono_us, primary, redundant)) = audio_pkt {
                    rx_packets += 1;
                    rx_bytes += bytes.len().saturating_sub(17) as u64;
                    if let Some(prev) = last_seq {
                        let delta = seq.wrapping_sub(prev) as i32;
                        if delta > 1 {
                            seq_gaps += (delta - 1) as u64;
                        } else if delta <= 0 {
                            out_of_order += 1;
                        }
                    }
                    last_seq = Some(seq);

                    let arrival_u64 = start.elapsed().as_micros() as u64;
                    if rx_packets > 16 {
                        if let Some(pc) = prev_capture_us {
                            tx_gaps_us.push(capture_mono_us.saturating_sub(pc));
                        }
                        if let Some(pa) = prev_arrival_us {
                            rx_gaps_us.push(arrival_u64.saturating_sub(pa));
                        }
                    }
                    prev_capture_us = Some(capture_mono_us);
                    prev_arrival_us = Some(arrival_u64);

                    let arrival_us = arrival_u64 as i64;
                    let transit = arrival_us.wrapping_sub(capture_mono_us as i64);
                    if let Some(prev_t) = prev_transit_us {
                        let d = transit.wrapping_sub(prev_t).unsigned_abs() as f64;
                        jitter_us += (d - jitter_us) / 16.0;
                    }
                    prev_transit_us = Some(transit);

                    let mut red_slices: [&[u8]; MAX_AUDIO_RED_FRAMES] = [&[]; MAX_AUDIO_RED_FRAMES];
                    let red_len = redundant.len().min(MAX_AUDIO_RED_FRAMES);
                    for (slot, frame) in red_slices.iter_mut().zip(redundant.iter()).take(red_len) {
                        *slot = frame.as_slice();
                    }
                    feeder.on_opus_packet_with_red(seq, &primary, &red_slices[..red_len]);
                    if let Some(ref mut drain) = silent_drain {
                        drain.notify_first_packet();
                    }
                }
            }
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }

    let out_dev_ms = audio_out
        .as_ref()
        .map_or(2.67, AudioOutputStream::measured_output_latency_ms);
    drop(audio_out);

    stop.store(true, Ordering::Release);
    let peak_abs = silent_drain.map_or(0.0, SilentDrainHandle::stop_and_join);
    let _ = write_ctrl_msg(&mut ctrl_stream, &PairedControlMsg::close());
    let _ = ctrl_stream.shutdown(Shutdown::Both);
    let _ = data_reader.shutdown(Shutdown::Both);
    let _ = ping_thread.join();

    let elapsed_s = start.elapsed().as_secs_f64().max(0.001);
    let stats = playout.stats();
    let pct_of = |sorted: &[u64], p: f64| -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
    };
    rtts_us.sort_unstable();
    tx_gaps_us.sort_unstable();
    rx_gaps_us.sort_unstable();
    let rtt_p50 = pct_of(&rtts_us, 0.50);
    let rtt_p95 = pct_of(&rtts_us, 0.95);
    let rtt_max = pct_of(&rtts_us, 1.00);
    let tx_p50 = pct_of(&tx_gaps_us, 0.50);
    let tx_p95 = pct_of(&tx_gaps_us, 0.95);
    let tx_p99 = pct_of(&tx_gaps_us, 0.99);
    let tx_max = pct_of(&tx_gaps_us, 1.00);
    let rx_p50 = pct_of(&rx_gaps_us, 0.50);
    let rx_p95 = pct_of(&rx_gaps_us, 0.95);
    let rx_p99 = pct_of(&rx_gaps_us, 0.99);
    let rx_max = pct_of(&rx_gaps_us, 1.00);
    let one_way_ms = rtt_p50 * 0.5;
    let mean_ring_ms =
        f64::from(stats.mean_queued_frames) / (f64::from(AUDIO_SAMPLE_RATE) / 1000.0);
    let target_buf_ms = f64::from(stats.target_frames) / (f64::from(AUDIO_SAMPLE_RATE) / 1000.0);
    // Honest end-to-end budget: 1.33 ms mean PW 128f capture + 1.25 ms packetization + 2.5 ms Opus
    // lookahead + measured one-way network + measured mean ring depth + measured OS output device.
    let capture_pkt_ms = 2.58;
    let total_glass_to_ear = capture_pkt_ms + 2.5 + one_way_ms + mean_ring_ms + out_dev_ms;
    let avg_bytes = if rx_packets > 0 {
        rx_bytes as f64 / rx_packets as f64
    } else {
        0.0
    };
    let kbps = (rx_bytes as f64 * 8.0) / (elapsed_s * 1000.0);
    let peak_dbfs = if peak_abs > 1e-6 {
        20.0 * peak_abs.log10()
    } else {
        -120.0
    };

    println!(
        "g3d-desk audio-test {host} ({elapsed_s:.1} s, 2.5 ms stereo 48 kHz Opus, play={play_audio}):"
    );
    println!(
        "  packets: {rx_packets} rx (gaps={seq_gaps}, plc={}, red={}, ooo={out_of_order}, dropped={}, avg={avg_bytes:.1} B, {kbps:.1} kbps)",
        stats.plc_frames,
        stats.red_recovered,
        stats.packets_dropped,
    );
    println!(
        "  rtt_ms:  p50={rtt_p50:.2}  p95={rtt_p95:.2}  max={rtt_max:.2}  (one_way≈{one_way_ms:.2} ms, pongs={})",
        rtts_us.len()
    );
    println!(
        "  jitter:  {:.2} ms  |  mean_ring: {mean_ring_ms:.1} ms  |  target: {target_buf_ms:.1} ms  |  out_dev: {out_dev_ms:.2} ms  |  underruns: {}  |  trims: {}  |  peak: {peak_dbfs:.1} dBFS",
        jitter_us / 1000.0,
        stats.underruns,
        stats.overflow_trims,
    );
    println!(
        "  gaps_ms: tx(p50={tx_p50:.2} p95={tx_p95:.2} p99={tx_p99:.2} max={tx_max:.2})  rx(p50={rx_p50:.2} p95={rx_p95:.2} p99={rx_p99:.2} max={rx_max:.2})"
    );
    println!(
        "  measured glass-to-ear latency: ~{total_glass_to_ear:.1} ms ({capture_pkt_ms:.2} ms cap/pkt + 2.50 ms Opus + {one_way_ms:.2} ms net + {mean_ring_ms:.1} ms ring + {out_dev_ms:.2} ms DAC)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_callback_offset_has_zero_cumulative_drift_at_48khz() {
        let frames = SILENT_DRAIN_CALLBACK_FRAMES as u32;
        assert_eq!(
            monotonic_callback_offset(0, frames, AUDIO_SAMPLE_RATE),
            Duration::ZERO
        );
        // 3 * 128 = 384 samples = 8.000 ms exact at 48 kHz.
        assert_eq!(
            monotonic_callback_offset(3, frames, AUDIO_SAMPLE_RATE),
            Duration::from_millis(8)
        );
        // 375 * 128 = 48_000 samples = 1.000000000 s exact at 48 kHz.
        assert_eq!(
            monotonic_callback_offset(375, frames, AUDIO_SAMPLE_RATE),
            Duration::from_secs(1)
        );
        // 37_500 * 128 = 4_800_000 samples = 100.000000000 s exact at 48 kHz.
        assert_eq!(
            monotonic_callback_offset(37_500, frames, AUDIO_SAMPLE_RATE),
            Duration::from_secs(100)
        );

        // Verify strict monotonicity and zero cumulative drift across 10,000 callbacks:
        // every step is 2_666_666 ns or 2_666_667 ns, and total elapsed at 10,000 callbacks
        // matches the exact rational 1_280_000 / 48_000 s to within 1 ns (vs >3.3 ms drift from
        // naive +2_667 us accumulation).
        let mut prev = Duration::ZERO;
        for callback_index in 1..=10_000u64 {
            let offset = monotonic_callback_offset(callback_index, frames, AUDIO_SAMPLE_RATE);
            let step_ns = offset
                .checked_sub(prev)
                .expect("callback offsets must be strictly increasing")
                .as_nanos();
            assert!(
                step_ns == 2_666_666 || step_ns == 2_666_667,
                "unexpected step at callback {callback_index}: {step_ns} ns"
            );
            prev = offset;
        }
        assert_eq!(prev, Duration::new(26, 666_666_666));
        let implied_rate_hz = (10_000.0 * f64::from(frames)) / prev.as_secs_f64();
        assert!(
            (implied_rate_hz - f64::from(AUDIO_SAMPLE_RATE)).abs() < 1e-4,
            "implied sample rate {implied_rate_hz} Hz drifted from {AUDIO_SAMPLE_RATE} Hz"
        );
    }

    #[test]
    fn silent_drain_handle_stops_cleanly_without_first_packet() {
        let playout = AudioPlayoutBuffer::new();
        let stop = Arc::new(AtomicBool::new(false));
        let drain = SilentDrainHandle::spawn(playout, stop).expect("spawn silent drain");
        let peak_abs = drain.stop_and_join();
        assert_eq!(peak_abs, 0.0);
    }

    #[test]
    fn silent_drain_handle_drains_independently_and_reports_peak() {
        let playout = AudioPlayoutBuffer::new();
        let block = [0.5f32; AUDIO_FRAME_FLOATS];
        for _ in 0..8 {
            playout.push_interleaved(&block);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut drain =
            SilentDrainHandle::spawn(Arc::clone(&playout), stop).expect("spawn silent drain");
        drain.notify_first_packet();

        let deadline = Instant::now() + Duration::from_secs(10);
        while playout.stats().frames_played == 0 {
            assert!(
                Instant::now() < deadline,
                "silent drain thread did not consume frames before deadline"
            );
            thread::sleep(Duration::from_millis(2));
        }

        let peak_abs = drain.stop_and_join();
        assert!(
            peak_abs > 0.4,
            "expected drained peak_abs > 0.4 from 0.5 amplitude block, got {peak_abs}"
        );
    }

    #[test]
    fn audio_red_history_piggybacks_newest_first_trims_mtu_and_clears_on_mute() {
        let mut hist = AudioRedHistory::new(DEFAULT_AUDIO_RED_DEPTH);

        // Seq 0..=3: newest-first `[seq-1, seq-2]` up to K=2.
        let d0 = hist.build_and_record(0, 0, 1000, &[0x10]);
        assert_eq!(
            d0,
            DeskRtDatagram::AudioOpusRed {
                seq: 0,
                timestamp_48k: 0,
                capture_mono_us: 1000,
                primary: vec![0x10],
                redundant: vec![],
            }
        );
        let d1 = hist.build_and_record(1, 120, 3500, &[0x20, 0x21]);
        assert_eq!(
            d1,
            DeskRtDatagram::AudioOpusRed {
                seq: 1,
                timestamp_48k: 120,
                capture_mono_us: 3500,
                primary: vec![0x20, 0x21],
                redundant: vec![vec![0x10]],
            }
        );
        let d2 = hist.build_and_record(2, 240, 6000, &[0x30, 0x31, 0x32]);
        assert_eq!(
            d2,
            DeskRtDatagram::AudioOpusRed {
                seq: 2,
                timestamp_48k: 240,
                capture_mono_us: 6000,
                primary: vec![0x30, 0x31, 0x32],
                redundant: vec![vec![0x20, 0x21], vec![0x10]],
            }
        );
        let d3 = hist.build_and_record(3, 360, 8500, &[0x40]);
        assert_eq!(
            d3,
            DeskRtDatagram::AudioOpusRed {
                seq: 3,
                timestamp_48k: 360,
                capture_mono_us: 8500,
                primary: vec![0x40],
                redundant: vec![vec![0x30, 0x31, 0x32], vec![0x20, 0x21]],
            }
        );
        // Round-trip emitted datagram cleanly.
        let wire = d3.to_bytes().expect("encode d3");
        assert_eq!(DeskRtDatagram::from_bytes(&wire), Ok(d3));

        // Mute/unmute clears history so stale pre-mute frames are NEVER piggybacked!
        hist.clear();
        let post0 = hist.build_and_record(4, 9600, 500_000, &[0x50]);
        assert_eq!(
            post0,
            DeskRtDatagram::AudioOpusRed {
                seq: 4,
                timestamp_48k: 9600,
                capture_mono_us: 500_000,
                primary: vec![0x50],
                redundant: vec![],
            }
        );
        let post1 = hist.build_and_record(5, 9720, 502_500, &[0x60]);
        assert_eq!(
            post1,
            DeskRtDatagram::AudioOpusRed {
                seq: 5,
                timestamp_48k: 9720,
                capture_mono_us: 502_500,
                primary: vec![0x60],
                redundant: vec![vec![0x50]],
            }
        );

        // Dynamic MTU trimming: 18 + (2+800) + (2+200) = 1022 <= 1100, adding (2+150) = 1174 > 1100
        // -> trims K=2 down to K=1 cleanly without dropping primary.
        let mut mtu_hist = AudioRedHistory::new(2);
        let _ = mtu_hist.build_and_record(10, 0, 1000, &[0xaa; 150]);
        let _ = mtu_hist.build_and_record(11, 120, 3500, &[0xbb; 200]);
        let trimmed = mtu_hist.build_and_record(12, 240, 6000, &[0xcc; 800]);
        match &trimmed {
            DeskRtDatagram::AudioOpusRed {
                primary, redundant, ..
            } => {
                assert_eq!(primary.len(), 800);
                assert_eq!(redundant.len(), 1, "expected MTU trim from K=2 to K=1");
                assert_eq!(redundant[0].len(), 200);
            }
            other => panic!("unexpected datagram: {other:?}"),
        }
        let trimmed_wire = trimmed.to_bytes().expect("trimmed datagram must fit MTU");
        assert!(trimmed_wire.len() <= MAX_DESK_RT_DATAGRAM_BYTES);

        // Max-size primary (1024 B) trims K all the way to 0 (1044 B <= 1100 B) without dropping.
        let max_primary = mtu_hist.build_and_record(13, 360, 8500, &[0xdd; AUDIO_MAX_PACKET_BYTES]);
        match &max_primary {
            DeskRtDatagram::AudioOpusRed {
                primary, redundant, ..
            } => {
                assert_eq!(primary.len(), AUDIO_MAX_PACKET_BYTES);
                assert!(redundant.is_empty(), "expected MTU trim to K=0");
            }
            other => panic!("unexpected datagram: {other:?}"),
        }
        assert!(
            max_primary.to_bytes().expect("max primary fits MTU").len()
                <= MAX_DESK_RT_DATAGRAM_BYTES
        );
    }

    #[test]
    fn rt_audio_worker_emits_monotonic_opus_red_and_clears_history_across_mute() {
        let (server_ctrl, mut client_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (server_data, mut client_data) = UnixStream::pair().expect("data pair");
        client_ctrl
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("ctrl read timeout");
        client_data
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("data read timeout");

        let worker = thread::spawn(move || {
            run_rt_audio_worker(server_ctrl, server_data, "test-red-mute", true, None)
        });

        let cfg = read_ctrl_msg(&mut client_ctrl).expect("initial AudioConfig");
        assert!(matches!(
            cfg,
            PairedControlMsg::AudioConfig { enabled: true, .. }
        ));

        // Collect 4 pre-mute packets and verify monotonic clock + newest-first K=2 redundancy.
        let mut pre_primaries: Vec<Vec<u8>> = Vec::new();
        let mut last_mono_us: u64 = 0;
        for expected_seq in 0..4u32 {
            let DataFrame::Datagram(raw) =
                read_data_frame(&mut client_data).expect("read pre-mute datagram")
            else {
                panic!("expected DataFrame::Datagram");
            };
            let DeskRtDatagram::AudioOpusRed {
                seq,
                capture_mono_us,
                primary,
                redundant,
                ..
            } = DeskRtDatagram::from_bytes(&raw).expect("decode AudioOpusRed")
            else {
                panic!("expected AudioOpusRed");
            };
            assert_eq!(seq, expected_seq);
            assert!(capture_mono_us >= last_mono_us);
            #[cfg(unix)]
            assert!(capture_mono_us > 0);
            last_mono_us = capture_mono_us;

            let expected_red = (expected_seq as usize).min(DEFAULT_AUDIO_RED_DEPTH);
            assert_eq!(redundant.len(), expected_red);
            for (offset, red_frame) in redundant.iter().enumerate() {
                assert_eq!(red_frame, &pre_primaries[pre_primaries.len() - 1 - offset]);
            }
            pre_primaries.push(primary);
        }

        // Mute the worker and drain until the socket goes quiet (proving mute took effect).
        write_ctrl_msg(
            &mut client_ctrl,
            &PairedControlMsg::AudioConfig {
                enabled: false,
                sample_rate: AUDIO_SAMPLE_RATE,
                channels: AUDIO_CHANNELS,
                frame_ms: AUDIO_FRAME_MS,
                frame_samples: AUDIO_FRAME_SAMPLES as u16,
                mute_local: false,
            },
        )
        .expect("send mute");
        client_data
            .set_read_timeout(Some(Duration::from_millis(40)))
            .expect("short quiet timeout");
        let quiet_deadline = Instant::now() + Duration::from_secs(5);
        let mut last_pre_mute_ts: u32 = 0;
        loop {
            assert!(
                Instant::now() < quiet_deadline,
                "worker did not stop emitting packets after mute"
            );
            match read_data_frame(&mut client_data) {
                Ok(DataFrame::Datagram(raw)) => {
                    if let Ok(DeskRtDatagram::AudioOpusRed {
                        timestamp_48k,
                        primary,
                        ..
                    }) = DeskRtDatagram::from_bytes(&raw)
                    {
                        last_pre_mute_ts = timestamp_48k;
                        pre_primaries.push(primary);
                    }
                }
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) => panic!("unexpected data_fd error during mute: {err}"),
            }
        }

        // Unmute and confirm the first 3 post-unmute packets carry 0, 1, 2 post-unmute frames
        // (ZERO stale pre-mute payloads piggybacked!).
        client_data
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("restore read timeout");
        write_ctrl_msg(
            &mut client_ctrl,
            &PairedControlMsg::AudioConfig {
                enabled: true,
                sample_rate: AUDIO_SAMPLE_RATE,
                channels: AUDIO_CHANNELS,
                frame_ms: AUDIO_FRAME_MS,
                frame_samples: AUDIO_FRAME_SAMPLES as u16,
                mute_local: false,
            },
        )
        .expect("send unmute");

        let mut post_primaries: Vec<Vec<u8>> = Vec::new();
        for idx in 0..3usize {
            let DataFrame::Datagram(raw) =
                read_data_frame(&mut client_data).expect("read post-unmute datagram")
            else {
                panic!("expected DataFrame::Datagram");
            };
            let DeskRtDatagram::AudioOpusRed {
                timestamp_48k,
                primary,
                redundant,
                ..
            } = DeskRtDatagram::from_bytes(&raw).expect("decode post-unmute AudioOpusRed")
            else {
                panic!("expected AudioOpusRed");
            };
            if idx == 0 {
                assert!(
                    timestamp_48k.wrapping_sub(last_pre_mute_ts) > AUDIO_FRAME_SAMPLES as u32,
                    "expected timestamp_48k to advance across mute silence"
                );
            }
            assert_eq!(
                redundant.len(),
                idx.min(DEFAULT_AUDIO_RED_DEPTH),
                "post-unmute pkt {idx} piggybacked stale pre-mute frames! len={}",
                redundant.len()
            );
            for (offset, red_frame) in redundant.iter().enumerate() {
                assert_eq!(
                    red_frame,
                    &post_primaries[post_primaries.len() - 1 - offset]
                );
            }
            post_primaries.push(primary);
        }

        // Clean shutdown.
        let _ = write_ctrl_msg(&mut client_ctrl, &PairedControlMsg::close());
        let _ = client_ctrl.shutdown(Shutdown::Both);
        let _ = client_data.shutdown(Shutdown::Both);
        worker
            .join()
            .expect("worker thread panicked")
            .expect("worker returned error");
    }

    #[test]
    fn rt_audio_worker_exits_promptly_on_external_stop_even_when_viewer_stays_open() {
        let (srv_ctrl, _client_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (srv_data, _client_data) = UnixStream::pair().expect("data pair");
        let ext_stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&ext_stop);

        let worker = thread::spawn(move || {
            run_rt_audio_worker_for_sink(
                srv_ctrl,
                srv_data,
                "silent-viewer",
                None,
                true,
                Some(worker_stop),
            )
        });

        // Signal external stop WITHOUT closing `_client_ctrl` or `_client_data` (models a hung
        // or partitioned viewer during app-worker teardown, D2).
        ext_stop.store(true, Ordering::Release);

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = done_tx.send(worker.join());
        });
        let join_res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("rt audio worker hung waiting on viewer despite external_stop");
        join_res
            .expect("worker thread panicked")
            .expect("worker returned error");
    }

    #[test]
    fn rt_audio_worker_viewer_disconnect_does_not_mutate_external_stop() {
        let (srv_ctrl, client_ctrl) = UnixStream::pair().expect("ctrl pair");
        let (srv_data, client_data) = UnixStream::pair().expect("data pair");
        let ext_stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&ext_stop);

        let worker = thread::spawn(move || {
            run_rt_audio_worker_for_sink(
                srv_ctrl,
                srv_data,
                "closing-viewer",
                None,
                true,
                Some(worker_stop),
            )
        });

        // Viewer closes the audio channel on its own; worker must exit cleanly WITHOUT flipping
        // the caller's shared `external_stop` flag (R1).
        drop(client_ctrl);
        drop(client_data);

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = done_tx.send(worker.join());
        });
        let join_res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("rt audio worker did not exit after viewer closed audio");
        join_res
            .expect("worker thread panicked")
            .expect("worker returned error");
        assert!(
            !ext_stop.load(Ordering::Acquire),
            "audio session teardown must never mutate read-only external_stop (R1)"
        );
    }
}
