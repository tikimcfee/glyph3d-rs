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
use glyph_media::{
    boost_audio_thread_qos, read_ctrl_msg, write_ctrl_msg, AudioJitterFeeder, AudioOutputStream,
    AudioPlayoutBuffer, DeskRtDatagram, OpusLowDelayEncoder, PairedControlMsg, AUDIO_CHANNELS,
    AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_FLOATS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES,
    AUDIO_FRAME_US, AUDIO_MAX_PACKET_BYTES, AUDIO_SAMPLE_RATE, CAP_DESK_RT,
};

use crate::data_sock::open_split_stream;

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
    tx: mpsc::SyncSender<[f32; AUDIO_FRAME_FLOATS]>,
    stop: Arc<AtomicBool>,
    capture_drops: Arc<AtomicU64>,
) -> Result<Box<dyn AudioCaptureHandle>, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(crate::linux::spawn_pipewire_audio_capture(
            tx,
            stop,
            capture_drops,
        )?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = capture_drops;
        // Phase 3 wires ScreenCaptureKit audio capture on macOS; fall back cleanly to synthetic
        // tone on non-Linux hosts in the interim.
        spawn_test_tone_capture(tx, stop)
    }
}

/// Run one ephemeral `stage.desk.rt/v1` audio worker session until the viewer disconnects.
///
/// # Errors
/// Returns an error if Opus or the OS audio capture source fails to initialize.
pub fn run_rt_audio_worker(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    caller: &str,
    test_tone: bool,
) -> Result<(), String> {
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
    let audio_enabled = Arc::new(AtomicBool::new(true));
    let start = Instant::now();

    // `ctrl_fd` reader: handles mute/unmute (`AudioConfig`) and clean disconnect (`Close`/EOF).
    let cr_stop = Arc::clone(&stop);
    let cr_enabled = Arc::clone(&audio_enabled);
    let cr_data_ctl = data_reader.try_clone().ok();
    let ctrl_join = thread::Builder::new()
        .name("g3d-desk-rt-ctrl".to_owned())
        .spawn(move || loop {
            match read_ctrl_msg(&mut ctrl_reader) {
                Ok(PairedControlMsg::AudioConfig { enabled, .. }) => {
                    cr_enabled.store(enabled, Ordering::Release);
                    log::info!("g3d-desk rt: AudioConfig enabled={enabled}");
                }
                Ok(PairedControlMsg::Close) | Err(_) => {
                    cr_stop.store(true, Ordering::Release);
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
                            t1_us: start.elapsed().as_micros() as u64,
                        };
                        if let Ok(raw) = pong.to_bytes() {
                            let mut w = dr_writer.lock().unwrap_or_else(|e| e.into_inner());
                            if write_data_frame(&mut *w, &DataFrame::Datagram(raw)).is_err() {
                                dr_stop.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    dr_stop.store(true, Ordering::Release);
                    if let Some(ref c) = dr_ctrl_ctl {
                        let _ = c.shutdown(Shutdown::Both);
                    }
                    break;
                }
            }
        })
        .map_err(|e| format!("spawn rt data reader: {e}"))?;

    let (pcm_tx, pcm_rx) = mpsc::sync_channel::<[f32; AUDIO_FRAME_FLOATS]>(16);
    let capture_drops = Arc::new(AtomicU64::new(0));

    let capture_handle: Box<dyn AudioCaptureHandle> = if test_tone {
        spawn_test_tone_capture(pcm_tx, Arc::clone(&stop))?
    } else {
        spawn_system_audio_capture(pcm_tx, Arc::clone(&stop), Arc::clone(&capture_drops))?
    };

    log::info!(
        "g3d-desk rt: streaming 2.5 ms 48 kHz stereo Opus to caller={caller} (test_tone={test_tone})"
    );

    let mut opus_buf = vec![0u8; AUDIO_MAX_PACKET_BYTES];
    let mut seq: u32 = 0;
    let mut timestamp_48k: u32 = 0;
    let mut packets_sent: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let pcm = match pcm_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(p) => p,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if !audio_enabled.load(Ordering::Acquire) {
            timestamp_48k = timestamp_48k.wrapping_add(AUDIO_FRAME_SAMPLES as u32);
            continue;
        }
        let nbytes = match encoder.encode_frame(&pcm, &mut opus_buf) {
            Ok(n) if n > 0 => n,
            Ok(_) => continue,
            Err(err) => {
                log::warn!("g3d-desk rt: Opus encode error: {err}");
                continue;
            }
        };
        let dgram = DeskRtDatagram::AudioOpus {
            seq,
            timestamp_48k,
            capture_mono_us: start.elapsed().as_micros() as u64,
            payload: opus_buf[..nbytes].to_vec(),
        };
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
    capture_handle.stop();
    let _ = ctrl_writer.shutdown(Shutdown::Both);
    if let Ok(w) = data_writer.lock() {
        let _ = w.shutdown(Shutdown::Both);
    }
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
                match dgram {
                    DeskRtDatagram::AudioOpus {
                        seq,
                        capture_mono_us,
                        payload,
                        ..
                    } => {
                        rx_packets += 1;
                        rx_bytes += payload.len() as u64;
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
                        let transit = arrival_us - (capture_mono_us as i64);
                        if let Some(prev_t) = prev_transit_us {
                            let d = (transit - prev_t).abs() as f64;
                            jitter_us += (d - jitter_us) / 16.0;
                        }
                        prev_transit_us = Some(transit);

                        feeder.on_opus_packet(seq, &payload);
                        if let Some(ref mut drain) = silent_drain {
                            drain.notify_first_packet();
                        }
                    }
                    DeskRtDatagram::ClockPong { t0_us, .. } => {
                        let now_us = start.elapsed().as_micros() as u64;
                        rtts_us.push(now_us.saturating_sub(t0_us));
                    }
                    _ => {}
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
    let _ = write_ctrl_msg(&mut ctrl_stream, &PairedControlMsg::Close);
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
        "  packets: {rx_packets} rx (gaps={seq_gaps}, plc={}, ooo={out_of_order}, dropped={}, avg={avg_bytes:.1} B, {kbps:.1} kbps)",
        stats.plc_frames,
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
}
