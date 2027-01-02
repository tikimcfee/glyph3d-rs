//! UI-free per-host `stage.desk.rt/v1` ultra-low-latency 2.5 ms Opus audio client.
//!
//! Reusable by desktop Stage (`glyph-host`), `tinytab/stage`, and standalone diagnostics. Spawns
//! ONE background audio session per active remote `desk://` host, running dial, Opus decode +
//! immediate PLC, and OS audio output (`CoreAudio` `AudioUnit` on macOS, `PipeWire` on Linux)
//! strictly off any UI thread.

use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{read_data_frame, DataFrame};

use crate::audio::{
    boost_audio_thread_qos, AudioJitterFeeder, AudioPlayoutBuffer, AudioPlayoutStats,
    AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
};
use crate::audio_out::AudioOutputStream;
use crate::transport::SplitStreamCtl;
use crate::wire::{write_ctrl_msg, DeskRtDatagram, PairedControlMsg, MAX_AUDIO_RED_FRAMES};

const AUDIO_CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PLAYOUT_DIAG_INTERVAL: Duration = Duration::from_secs(10);

fn frames_to_ms(frames: u32) -> f64 {
    f64::from(frames) / (f64::from(AUDIO_SAMPLE_RATE) / 1000.0)
}

/// Concise session-close playout summary for Stage logs.
fn format_playout_close_summary(host: &str, stats: &AudioPlayoutStats) -> String {
    let mean_ring_ms = frames_to_ms(stats.mean_queued_frames);
    let target_ms = frames_to_ms(stats.target_frames);
    format!(
        "glyph-media: desk audio closed for '{host}' (frames_played={} underruns={} plc_frames={} red_recovered={} overflow_trims={} packets_dropped={} mean_ring_ms={mean_ring_ms:.1} target_ms={target_ms:.1})",
        stats.frames_played,
        stats.underruns,
        stats.plc_frames,
        stats.red_recovered,
        stats.overflow_trims,
        stats.packets_dropped,
    )
}

/// Format a periodic playout glitch delta line, returning `None` when none of the glitch/recovery
/// counters increased so clean sessions emit zero extra log noise.
fn format_playout_glitch_delta(
    host: &str,
    elapsed_s: f64,
    prev: &AudioPlayoutStats,
    current: &AudioPlayoutStats,
) -> Option<String> {
    let delta_underruns = current.underruns.saturating_sub(prev.underruns);
    let delta_plc_frames = current.plc_frames.saturating_sub(prev.plc_frames);
    let delta_red_recovered = current.red_recovered.saturating_sub(prev.red_recovered);
    let delta_overflow_trims = current.overflow_trims.saturating_sub(prev.overflow_trims);
    let delta_packets_dropped = current.packets_dropped.saturating_sub(prev.packets_dropped);
    if delta_underruns == 0
        && delta_plc_frames == 0
        && delta_red_recovered == 0
        && delta_overflow_trims == 0
        && delta_packets_dropped == 0
    {
        return None;
    }
    let mean_ring_ms = frames_to_ms(current.mean_queued_frames);
    let target_ms = frames_to_ms(current.target_frames);
    Some(format!(
        "glyph-media: desk audio '{host}' ({elapsed_s:.1}s delta): underruns=+{delta_underruns} ({}) plc_frames=+{delta_plc_frames} ({}) red_recovered=+{delta_red_recovered} ({}) overflow_trims=+{delta_overflow_trims} ({}) packets_dropped=+{delta_packets_dropped} ({}) mean_ring_ms={mean_ring_ms:.1} target_ms={target_ms:.1}",
        current.underruns,
        current.plc_frames,
        current.red_recovered,
        current.overflow_trims,
        current.packets_dropped,
    ))
}

/// Timer-free periodic playout glitch snapshot tracker piggybacked on incoming audio packets.
#[derive(Clone, Copy, Debug)]
struct PlayoutDeltaTracker {
    last_check_at: Instant,
    prev_stats: AudioPlayoutStats,
}

impl PlayoutDeltaTracker {
    fn new(started_at: Instant, initial_stats: AudioPlayoutStats) -> Self {
        Self {
            last_check_at: started_at,
            prev_stats: initial_stats,
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_check_at) >= PLAYOUT_DIAG_INTERVAL
    }

    fn poll(&mut self, host: &str, now: Instant, current: AudioPlayoutStats) -> Option<String> {
        if !self.is_due(now) {
            return None;
        }
        let elapsed_s = now
            .saturating_duration_since(self.last_check_at)
            .as_secs_f64();
        let line = format_playout_glitch_delta(host, elapsed_s, &self.prev_stats, &current);
        self.last_check_at = now;
        self.prev_stats = current;
        line
    }
}

/// Live per-host real-time audio receiver (`stage.desk.rt/v1`, RFC 9221 QUIC datagrams).
///
/// Dropping this handle immediately closes the `data.sock` sockets, stops the OS audio stream,
/// and releases all audio hardware handles without blocking the caller's thread.
pub struct DeskAudioClient {
    host: String,
    playout: Arc<AudioPlayoutBuffer>,
    ctrl_tx: mpsc::SyncSender<PairedControlMsg>,
    ctl: Arc<SplitStreamCtl>,
    _thread: Option<thread::JoinHandle<()>>,
}

impl DeskAudioClient {
    /// Dial `<host>/stage.desk.rt/v1` (`datagram` + `paired_control`) strictly off the UI thread
    /// and begin low-latency Opus playback immediately upon connect using `"glyph3d-stage"` as
    /// the OS audio client name.
    ///
    /// # Errors
    /// Returns an error if spawning the background audio thread fails.
    pub fn connect_background<F>(host: String, muted: bool, opener: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        Self::connect_background_with_app(host, "glyph3d-stage", muted, opener)
    }

    /// Like [`Self::connect_background`], specifying a custom OS audio application name.
    ///
    /// # Errors
    /// Returns an error if spawning the background audio thread fails.
    pub fn connect_background_with_app<F>(
        host: String,
        app_name: &str,
        muted: bool,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let playout = AudioPlayoutBuffer::new();
        playout.set_muted(muted);
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<PairedControlMsg>(32);
        let ctl = SplitStreamCtl::new();

        let bg_host = host.clone();
        let bg_app = app_name.to_owned();
        let bg_playout = Arc::clone(&playout);
        let bg_ctl = Arc::clone(&ctl);

        let handle = thread::Builder::new()
            .name(format!("stage-desk-audio-{host}"))
            .spawn(move || {
                boost_audio_thread_qos();

                let mut feeder = match AudioJitterFeeder::new(Arc::clone(&bg_playout)) {
                    Ok(f) => f,
                    Err(err) => {
                        log::warn!("glyph-media: desk audio Opus decoder init failed: {err}");
                        bg_ctl.mark_closed();
                        return;
                    }
                };
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::info!(
                            "glyph-media: desk audio {bg_host} unavailable (continuing video-only): {err}"
                        );
                        bg_ctl.mark_closed();
                        return;
                    }
                };
                if bg_ctl.is_shutdown() {
                    let _ = ctrl_fd.shutdown(std::net::Shutdown::Both);
                    let _ = data_fd.shutdown(std::net::Shutdown::Both);
                    bg_ctl.mark_closed();
                    return;
                }
                let Ok(mut ctrl_writer) = ctrl_fd.try_clone() else {
                    bg_ctl.mark_closed();
                    return;
                };
                let Ok(mut data_reader) = data_fd.try_clone() else {
                    bg_ctl.mark_closed();
                    return;
                };
                let _ = ctrl_writer.set_write_timeout(Some(AUDIO_CTRL_WRITE_TIMEOUT));
                let _ = data_reader.set_read_timeout(None);

                if !bg_ctl.install_pair(ctrl_fd, data_fd) {
                    bg_ctl.mark_closed();
                    return;
                }

                let audio_out = match AudioOutputStream::start(Arc::clone(&bg_playout), &bg_app) {
                    Ok(out) => out,
                    Err(err) => {
                        log::warn!("glyph-media: desk audio output init failed: {err}");
                        bg_ctl.mark_closed_and_shutdown();
                        return;
                    }
                };

                // Inform host of initial mute state.
                if bg_playout.is_muted() {
                    let _ = write_ctrl_msg(
                        &mut ctrl_writer,
                        &PairedControlMsg::AudioConfig {
                            enabled: false,
                            sample_rate: AUDIO_SAMPLE_RATE,
                            channels: AUDIO_CHANNELS,
                            frame_ms: AUDIO_FRAME_MS,
                            frame_samples: AUDIO_FRAME_SAMPLES as u16,
                            mute_local: false,
                        },
                    );
                }

                // Dedicated ctrl_fd writer thread (mute toggles & Close).
                let cw_ctl = Arc::clone(&bg_ctl);
                let ctrl_join = thread::Builder::new()
                    .name(format!("stage-desk-acw-{bg_host}"))
                    .spawn(move || {
                        while let Ok(msg) = ctrl_rx.recv() {
                            let is_close = matches!(msg, PairedControlMsg::Close { .. });
                            if write_ctrl_msg(&mut ctrl_writer, &msg).is_err()
                                || is_close
                                || cw_ctl.is_shutdown()
                            {
                                break;
                            }
                        }
                    })
                    .ok();

                log::info!(
                    "glyph-media: desk audio connected for '{bg_host}' (2.5 ms stereo Opus)"
                );

                let mut diag_tracker =
                    PlayoutDeltaTracker::new(Instant::now(), bg_playout.stats());

                while !bg_ctl.is_shutdown() {
                    match read_data_frame(&mut data_reader) {
                        Ok(DataFrame::Datagram(bytes)) => {
                            let handled_at = match DeskRtDatagram::from_bytes(&bytes) {
                                Ok(DeskRtDatagram::AudioOpus { seq, payload, .. }) => {
                                    let now = Instant::now();
                                    feeder.on_opus_packet_at(seq, &payload, now);
                                    Some(now)
                                }
                                Ok(DeskRtDatagram::AudioOpusRed {
                                    seq,
                                    primary,
                                    redundant,
                                    ..
                                }) => {
                                    let now = Instant::now();
                                    let mut red_slices: [&[u8]; MAX_AUDIO_RED_FRAMES] =
                                        [&[]; MAX_AUDIO_RED_FRAMES];
                                    let red_len = redundant.len().min(MAX_AUDIO_RED_FRAMES);
                                    for (slot, frame) in
                                        red_slices.iter_mut().zip(redundant.iter()).take(red_len)
                                    {
                                        *slot = frame.as_slice();
                                    }
                                    feeder.on_opus_packet_with_red_at(
                                        seq,
                                        &primary,
                                        &red_slices[..red_len],
                                        now,
                                    );
                                    Some(now)
                                }
                                _ => None,
                            };
                            if let Some(now) = handled_at {
                                if diag_tracker.is_due(now) {
                                    if let Some(line) =
                                        diag_tracker.poll(&bg_host, now, bg_playout.stats())
                                    {
                                        log::info!("{line}");
                                    }
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }

                // Stop OS audio playback before tearing down sockets and snapshotting final stats
                // so teardown cannot fabricate end-of-session underruns.
                #[cfg_attr(
                    not(any(
                        target_os = "macos",
                        all(target_os = "linux", feature = "pipewire-audio")
                    )),
                    expect(
                        clippy::drop_non_drop,
                        reason = "without an audio backend the stream holds nothing to stop"
                    )
                )]
                drop(audio_out);
                bg_ctl.mark_closed_and_shutdown();
                if let Some(j) = ctrl_join {
                    let _ = j.join();
                }
                let final_stats = bg_playout.stats();
                log::info!("{}", format_playout_close_summary(&bg_host, &final_stats));
            })
            .map_err(|e| format!("spawn desk audio thread: {e}"))?;

        Ok(Self {
            host,
            playout,
            ctrl_tx,
            ctl,
            _thread: Some(handle),
        })
    }

    /// Host name owned by this audio session.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Toggle local mute and notify the remote host so muted sessions drop to `0 bps`.
    pub fn set_muted(&self, muted: bool) {
        self.playout.set_muted(muted);
        let _ = self.ctrl_tx.try_send(PairedControlMsg::AudioConfig {
            enabled: !muted,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            frame_ms: AUDIO_FRAME_MS,
            frame_samples: AUDIO_FRAME_SAMPLES as u16,
            mute_local: false,
        });
    }

    /// Whether local playout is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.playout.is_muted()
    }

    /// Whether the audio session has terminated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.ctl.is_closed()
    }

    /// Snapshot lock-free audio playout stats (underruns, PLC frames, buffer fill, RF transit
    /// excess).
    #[must_use]
    pub fn stats(&self) -> AudioPlayoutStats {
        self.playout.stats()
    }

    /// Current producer-observed one-way RF queuing excess in milliseconds (`0.0` while muted or
    /// closed). Non-destructive snapshot of [`AudioPlayoutStats::transit_excess_us`].
    #[must_use]
    pub fn rf_queue_delay_ms(&self) -> f32 {
        if self.is_closed() || self.is_muted() {
            return 0.0;
        }
        self.playout.stats().transit_excess_us as f32 / 1000.0
    }

    /// Peak one-way RF queuing excess in milliseconds observed since the previous call (floored at
    /// active `transit_excess_us`), resetting the inter-poll peak latch. Always drains the latch
    /// and returns `0.0` while muted or closed so stale pre-mute spikes never leak on unmute.
    #[must_use]
    pub fn take_rf_queue_delay_ms(&self) -> f32 {
        let excess_us = self.playout.take_rf_queue_excess_us();
        if self.is_closed() || self.is_muted() {
            return 0.0;
        }
        excess_us as f32 / 1000.0
    }
}

impl Drop for DeskAudioClient {
    fn drop(&mut self) {
        let _ = self.ctrl_tx.try_send(PairedControlMsg::close());
        self.ctl.request_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playout_delta_tracker_silent_when_clean_and_emits_only_on_glitch_increases() {
        let t0 = Instant::now();
        let mut stats = AudioPlayoutStats {
            mean_queued_frames: 336,
            target_frames: 336,
            ..AudioPlayoutStats::default()
        };
        let mut tracker = PlayoutDeltaTracker::new(t0, stats);

        // Before the 10s interval elapses, even a glitch waits for the window boundary without
        // advancing the snapshot baseline.
        stats.underruns = 1;
        let t_early = t0 + Duration::from_secs(9);
        assert!(!tracker.is_due(t_early));
        assert!(tracker.poll("host-a", t_early, stats).is_none());

        // Clean window (no glitch increases even while frames_played advances) emits nothing.
        stats.underruns = 0;
        stats.frames_played = 480_000;
        let t10 = t0 + Duration::from_secs(10);
        assert!(tracker.is_due(t10));
        assert!(tracker.poll("host-a", t10, stats).is_none());

        // Underrun + PLC increase in the next 10s window emits a single delta line.
        stats.underruns = 2;
        stats.plc_frames = 3;
        stats.mean_queued_frames = 480; // 10.0 ms
        stats.target_frames = 576; // 12.0 ms
        let t20 = t10 + Duration::from_secs(10);
        let line = tracker
            .poll("host-a", t20, stats)
            .expect("expected delta line when underruns/plc_frames increased");
        assert!(line.contains("host-a"), "missing host: {line}");
        assert!(line.contains("10.0s delta"), "missing window: {line}");
        assert!(
            line.contains("underruns=+2 (2)"),
            "missing underruns: {line}"
        );
        assert!(line.contains("plc_frames=+3 (3)"), "missing plc: {line}");
        assert!(
            line.contains("red_recovered=+0 (0)"),
            "missing red_recovered: {line}"
        );
        assert!(
            line.contains("overflow_trims=+0 (0)"),
            "missing trims: {line}"
        );
        assert!(
            line.contains("packets_dropped=+0 (0)"),
            "missing dropped: {line}"
        );
        assert!(
            line.contains("mean_ring_ms=10.0 target_ms=12.0"),
            "missing ring/target ms: {line}"
        );

        // Subsequent clean window with unchanged glitch totals stays silent.
        let t30 = t20 + Duration::from_secs(10);
        assert!(tracker.poll("host-a", t30, stats).is_none());

        // RED lossless recovery alone triggers a delta line so silent packet loss stays visible.
        stats.red_recovered = 7;
        let t35 = t30 + Duration::from_secs(10);
        let red_line = tracker
            .poll("host-a", t35, stats)
            .expect("expected delta line on red_recovered increase");
        assert!(
            red_line.contains("red_recovered=+7 (7)"),
            "unexpected red line: {red_line}"
        );
        assert!(
            red_line.contains("plc_frames=+0 (3)"),
            "old plc_frames should report +0 delta: {red_line}"
        );

        // Overflow trim alone triggers a delta line.
        stats.overflow_trims = 1;
        let t40 = t35 + Duration::from_secs(10);
        let trim_line = tracker
            .poll("host-a", t40, stats)
            .expect("expected delta line on overflow_trims increase");
        assert!(
            trim_line.contains("overflow_trims=+1 (1)"),
            "unexpected trim line: {trim_line}"
        );
        assert!(
            trim_line.contains("underruns=+0 (2)"),
            "old underruns should report +0 delta: {trim_line}"
        );

        // Packet drop alone triggers a delta line.
        stats.packets_dropped = 4;
        let t50 = t40 + Duration::from_secs(10);
        let drop_line = tracker
            .poll("host-a", t50, stats)
            .expect("expected delta line on packets_dropped increase");
        assert!(
            drop_line.contains("packets_dropped=+4 (4)"),
            "unexpected drop line: {drop_line}"
        );
    }

    #[test]
    fn playout_close_summary_formats_all_telemetry_fields() {
        let stats = AudioPlayoutStats {
            queued_frames: 240,
            mean_queued_frames: 360, // 7.5 ms
            target_frames: 480,      // 10.0 ms
            frames_pushed: 960_240,
            frames_played: 960_000,
            underruns: 2,
            overflow_trims: 1,
            plc_frames: 5,
            red_recovered: 9,
            packets_dropped: 3,
            transit_excess_us: 0,
        };
        let summary = format_playout_close_summary("host-b", &stats);
        assert!(
            summary.contains("desk audio closed for 'host-b'"),
            "{summary}"
        );
        assert!(summary.contains("frames_played=960000"), "{summary}");
        assert!(summary.contains("underruns=2"), "{summary}");
        assert!(summary.contains("plc_frames=5"), "{summary}");
        assert!(summary.contains("red_recovered=9"), "{summary}");
        assert!(summary.contains("overflow_trims=1"), "{summary}");
        assert!(summary.contains("packets_dropped=3"), "{summary}");
        assert!(summary.contains("mean_ring_ms=7.5"), "{summary}");
        assert!(summary.contains("target_ms=10.0"), "{summary}");
    }

    #[test]
    fn desk_audio_client_rf_queue_delay_respects_mute_and_closed_states() {
        let playout = AudioPlayoutBuffer::new();
        let (ctrl_tx, _ctrl_rx) = mpsc::sync_channel::<PairedControlMsg>(8);
        let ctl = SplitStreamCtl::new();
        let client = DeskAudioClient {
            host: "workstation".to_owned(),
            playout: Arc::clone(&playout),
            ctrl_tx,
            ctl: Arc::clone(&ctl),
            _thread: None,
        };

        // Active unmuted client reflects live transit excess and inter-poll peak.
        assert_eq!(client.rf_queue_delay_ms(), 0.0);
        playout.set_transit_excess_us(16_500);
        assert!((client.rf_queue_delay_ms() - 16.5).abs() < 1e-3);
        assert!((client.take_rf_queue_delay_ms() - 16.5).abs() < 1e-3);

        // Post-stall burst drain clears active snapshot while take_rf_queue_delay_ms() catches
        // the peak once for 60 Hz callers, then returns 0.0.
        playout.set_transit_excess_us(14_000);
        playout.set_transit_excess_us(0);
        assert_eq!(client.rf_queue_delay_ms(), 0.0);
        assert!((client.take_rf_queue_delay_ms() - 14.0).abs() < 1e-3);
        assert_eq!(client.take_rf_queue_delay_ms(), 0.0);

        // Muting suppresses RF queue reporting even if an in-flight packet arrives while muted,
        // and unmuting clears stale pre-unmute excess cleanly.
        client.set_muted(true);
        assert!(client.is_muted());
        playout.set_transit_excess_us(22_000);
        assert_eq!(client.rf_queue_delay_ms(), 0.0);
        assert_eq!(client.take_rf_queue_delay_ms(), 0.0);
        playout.set_transit_excess_us(19_000);
        client.set_muted(false);
        assert!(!client.is_muted());
        assert_eq!(client.rf_queue_delay_ms(), 0.0);
        assert_eq!(client.take_rf_queue_delay_ms(), 0.0);

        // Closed client always reports 0.0.
        playout.set_transit_excess_us(25_000);
        ctl.mark_closed();
        assert!(client.is_closed());
        assert_eq!(client.rf_queue_delay_ms(), 0.0);
        assert_eq!(client.take_rf_queue_delay_ms(), 0.0);
    }
}
