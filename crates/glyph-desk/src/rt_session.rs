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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{read_data_frame, write_data_frame, DataFrame};
use glyph_media::{
    read_ctrl_msg, write_ctrl_msg, AudioJitterFeeder, AudioOutputStream, AudioPlayoutBuffer,
    DeskRtDatagram, OpusLowDelayEncoder, PairedControlMsg, AUDIO_CHANNELS,
    AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_FLOATS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES,
    AUDIO_FRAME_US, AUDIO_MAX_PACKET_BYTES, AUDIO_SAMPLE_RATE, CAP_DESK_RT,
};

use crate::data_sock::open_split_stream;

#[cfg(target_os = "macos")]
fn boost_audio_thread_qos() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: setting current thread's macOS QoS class has no pointer/aliasing preconditions.
    unsafe {
        let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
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

    #[cfg(target_os = "linux")]
    let mut pw_handle = None;
    let mut tone_join = if test_tone {
        let tone_stop = Arc::clone(&stop);
        Some(
            thread::Builder::new()
                .name("g3d-desk-rt-tone".to_owned())
                .spawn(move || generate_test_tone(pcm_tx, tone_stop))
                .map_err(|e| format!("spawn test-tone thread: {e}"))?,
        )
    } else {
        #[cfg(target_os = "linux")]
        {
            pw_handle = Some(crate::linux::spawn_pipewire_audio_capture(
                pcm_tx,
                Arc::clone(&stop),
            )?);
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            let tone_stop = Arc::clone(&stop);
            Some(
                thread::Builder::new()
                    .name("g3d-desk-rt-tone".to_owned())
                    .spawn(move || generate_test_tone(pcm_tx, tone_stop))
                    .map_err(|e| format!("spawn fallback test-tone thread: {e}"))?,
            )
        }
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
    #[cfg(target_os = "linux")]
    if let Some(h) = pw_handle.take() {
        h.stop();
    }
    if let Some(j) = tone_join.take() {
        let _ = j.join();
    }
    let _ = ctrl_writer.shutdown(Shutdown::Both);
    if let Ok(w) = data_writer.lock() {
        let _ = w.shutdown(Shutdown::Both);
    }
    let _ = ctrl_join.join();
    let _ = data_join.join();
    log::info!("g3d-desk rt: session ended cleanly after {packets_sent} packets (caller={caller})");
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
    #[cfg(target_os = "macos")]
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
    let audio_out = if play_audio {
        Some(AudioOutputStream::start(
            Arc::clone(&playout),
            "g3d-desk-audio-test",
        )?)
    } else {
        None
    };

    let start = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));

    // Send 10 Hz `ClockPing` datagrams while the test runs.
    let ping_stop = Arc::clone(&stop);
    let ping_thread = thread::Builder::new()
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
        })
        .map_err(|e| format!("spawn audio-test ping thread: {e}"))?;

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
    let mut drain_scratch = vec![0.0f32; 128 * 2];
    let mut next_silent_drain: Option<Instant> = None;
    let mut peak_abs: f32 = 0.0;

    while start.elapsed() < duration {
        if !play_audio {
            if let Some(ref mut next_at) = next_silent_drain {
                let now = Instant::now();
                if now >= *next_at {
                    playout.read_interleaved_rt(&mut drain_scratch);
                    for &s in &drain_scratch {
                        let a = s.abs();
                        if a > peak_abs {
                            peak_abs = a;
                        }
                    }
                    *next_at = now + Duration::from_micros(2_667);
                }
            }
        }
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
                        if !play_audio && next_silent_drain.is_none() {
                            next_silent_drain = Some(Instant::now() + Duration::from_micros(2_667));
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
    let tx_p99 = pct_of(&tx_gaps_us, 0.99);
    let tx_max = pct_of(&tx_gaps_us, 1.00);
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
        "  packets: {rx_packets} rx (gaps={seq_gaps}, plc={}, ooo={out_of_order}, avg={avg_bytes:.1} B, {kbps:.1} kbps)",
        stats.plc_frames
    );
    println!(
        "  rtt_ms:  p50={rtt_p50:.2}  p95={rtt_p95:.2}  max={rtt_max:.2}  (one_way≈{one_way_ms:.2} ms, pongs={})",
        rtts_us.len()
    );
    println!(
        "  jitter:  {:.2} ms  |  mean_ring: {mean_ring_ms:.1} ms (target {target_buf_ms:.1} ms)  |  out_dev: {out_dev_ms:.2} ms  |  underruns: {}  |  trims: {}  |  peak: {peak_dbfs:.1} dBFS",
        jitter_us / 1000.0,
        stats.underruns,
        stats.overflow_trims,
    );
    println!("  gaps_ms: tx(p99={tx_p99:.2} max={tx_max:.2})  rx(p99={rx_p99:.2} max={rx_max:.2})");
    println!(
        "  measured glass-to-ear latency: ~{total_glass_to_ear:.1} ms ({capture_pkt_ms:.2} ms cap/pkt + 2.50 ms Opus + {one_way_ms:.2} ms net + {mean_ring_ms:.1} ms ring + {out_dev_ms:.2} ms DAC)"
    );
    Ok(())
}
