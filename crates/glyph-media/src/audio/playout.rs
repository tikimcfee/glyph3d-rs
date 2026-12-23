//! Lock-free SPSC stereo `f32` audio playout ring with jitter-sized adaptive buffering,
//! click-free fades, treble-safe clock-drift micro-resampling, and immediate-PLC Opus feeder.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::{
    OpusLowDelayDecoder, AUDIO_FRAME_FLOATS, AUDIO_FRAME_SAMPLES, AUDIO_FRAME_US,
    AUDIO_MAX_PACKET_BYTES, AUDIO_SAMPLE_RATE,
};

/// Ring capacity in stereo frames (`8192` frames = `170.7 ms` @ 48 kHz; power of two).
const RING_CAPACITY_FRAMES: usize = 8192;
const RING_MASK: usize = RING_CAPACITY_FRAMES - 1;
/// Clean-LAN baseline target fill (`336` stereo frames = `7.0 ms` entry / `5.67 ms` mean: covers
/// worst-case two 128-frame OS callbacks during a single lost 2.5 ms packet with zero underruns).
const DEFAULT_TARGET_FILL_FRAMES: u32 = 336;
/// Maximum adaptive target fill under heavy Wi-Fi jitter (`1200` stereo frames = `25 ms`).
const MAX_TARGET_FILL_FRAMES: u32 = 1200;
/// Extra slack above `target` before trimming burst/sleep-wake backlog (`480` frames = `10 ms`).
const OVERFLOW_TRIM_MARGIN_FRAMES: usize = 480;
/// Minimum absolute overflow trim threshold (`960` frames = `20 ms`).
const OVERFLOW_TRIM_MIN_FRAMES: usize = 960;
/// Maximum clock-drift micro-resample skew (`±0.4%`, pitch-imperceptible).
const MAX_DRIFT_SKEW: f64 = 0.004;
/// Fade-in duration in stereo frames (`64` frames = `1.33 ms`) on resume/trim so steps never click.
const FADE_IN_FRAMES: u32 = 64;

/// Live diagnostic counters for [`AudioPlayoutBuffer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioPlayoutStats {
    pub queued_frames: usize,
    pub mean_queued_frames: u32,
    pub target_frames: u32,
    pub frames_pushed: u64,
    pub frames_played: u64,
    pub underruns: u64,
    pub overflow_trims: u64,
    pub plc_frames: u64,
    pub packets_dropped: u64,
}

/// Lock-free single-producer / single-consumer (SPSC) stereo `f32` audio playout ring designed
/// for real-time audio callbacks (`CoreAudio` / `PipeWire`): **zero mutexes, zero allocations**
/// on the consumer path, click-free fade-out/fade-in across underruns and trims, jitter-sized
/// adaptive fill target, and treble-preserving clock-drift compensation.
pub struct AudioPlayoutBuffer {
    /// Fixed heap storage (`RING_CAPACITY_FRAMES * 2` floats) indexed exclusively via SPSC atomics.
    buf: Box<[std::cell::UnsafeCell<f32>]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
    /// Fractional sub-sample phase in fixed-point Q16 (`0..65536`), mutated ONLY by consumer.
    read_frac_q16: AtomicU32,
    /// Previous played stereo sample for click-free fade-out across callbacks (consumer only).
    last_l_bits: AtomicU32,
    last_r_bits: AtomicU32,
    /// Remaining linear fade-in frames (`0..=FADE_IN_FRAMES`, consumer only) on resume / trim.
    fade_in_rem: AtomicU32,
    /// Current adaptive target buffer depth in stereo frames (`336..=1200`).
    target_frames: AtomicU32,
    /// Dynamic jitter floor updated by producer (`AudioJitterFeeder`) from measured packet jitter.
    jitter_floor_frames: AtomicU32,
    /// Smooth clean-callback counter to relax adaptive target back toward `jitter_floor_frames`.
    clean_callbacks: AtomicU32,
    /// Mute flag (`true` outputs silence without counting underruns or ratcheting target).
    muted: AtomicBool,
    /// Primed flag (`false` until `>= target` initially buffered so playback starts cleanly).
    primed: AtomicBool,
    /// Running sum & count of observed ring depth at each consumer callback for true mean latency.
    queued_sum: AtomicU64,
    callback_count: AtomicU64,
    frames_pushed: AtomicU64,
    frames_played: AtomicU64,
    underruns: AtomicU64,
    overflow_trims: AtomicU64,
    plc_frames: AtomicU64,
    packets_dropped: AtomicU64,
}

// SAFETY: SPSC protocol guarantees the producer writes exclusively to indices `[write_pos..]`
// before releasing `write_pos`, and the consumer reads exclusively from `[read_pos..write_pos)`
// after acquiring `write_pos` and before releasing `read_pos`.
unsafe impl Send for AudioPlayoutBuffer {}
// SAFETY: Shared across exactly one producer thread and one real-time audio consumer callback.
unsafe impl Sync for AudioPlayoutBuffer {}

impl AudioPlayoutBuffer {
    /// Allocate a fresh lock-free stereo playout buffer with a `7.0 ms` clean-LAN initial target.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let mut v = Vec::with_capacity(RING_CAPACITY_FRAMES * 2);
        for _ in 0..(RING_CAPACITY_FRAMES * 2) {
            v.push(std::cell::UnsafeCell::new(0.0));
        }
        Arc::new(Self {
            buf: v.into_boxed_slice(),
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
            read_frac_q16: AtomicU32::new(0),
            last_l_bits: AtomicU32::new(0),
            last_r_bits: AtomicU32::new(0),
            fade_in_rem: AtomicU32::new(FADE_IN_FRAMES),
            target_frames: AtomicU32::new(DEFAULT_TARGET_FILL_FRAMES),
            jitter_floor_frames: AtomicU32::new(DEFAULT_TARGET_FILL_FRAMES),
            clean_callbacks: AtomicU32::new(0),
            muted: AtomicBool::new(false),
            primed: AtomicBool::new(false),
            queued_sum: AtomicU64::new(0),
            callback_count: AtomicU64::new(0),
            frames_pushed: AtomicU64::new(0),
            frames_played: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            overflow_trims: AtomicU64::new(0),
            plc_frames: AtomicU64::new(0),
            packets_dropped: AtomicU64::new(0),
        })
    }

    /// Enable or disable local mute (drains cleanly at 0.0 amplitude without ratcheting target).
    pub fn set_muted(&self, muted: bool) {
        let prev = self.muted.swap(muted, Ordering::AcqRel);
        if prev && !muted {
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }
    }

    /// Whether local playout is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Producer hint: update the jitter-derived minimum target depth (`frames`).
    pub fn set_jitter_floor_frames(&self, floor: u32) {
        let clamped = floor.clamp(DEFAULT_TARGET_FILL_FRAMES, MAX_TARGET_FILL_FRAMES);
        self.jitter_floor_frames.store(clamped, Ordering::Relaxed);
    }

    /// Snapshot current lock-free telemetry counters.
    #[must_use]
    pub fn stats(&self) -> AudioPlayoutStats {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let cbs = self.callback_count.load(Ordering::Relaxed);
        let mean_q = self
            .queued_sum
            .load(Ordering::Relaxed)
            .checked_div(cbs)
            .map_or(w.wrapping_sub(r) as u32, |v| v as u32);
        AudioPlayoutStats {
            queued_frames: w.wrapping_sub(r),
            mean_queued_frames: mean_q,
            target_frames: self.target_frames.load(Ordering::Relaxed),
            frames_pushed: self.frames_pushed.load(Ordering::Relaxed),
            frames_played: self.frames_played.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overflow_trims: self.overflow_trims.load(Ordering::Relaxed),
            plc_frames: self.plc_frames.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
        }
    }

    /// Producer-only: push interleaved stereo `f32` samples (`samples.len() == frames * 2`).
    pub fn push_interleaved(&self, samples: &[f32]) {
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        let r = self.read_pos.load(Ordering::Acquire);
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        let free = RING_CAPACITY_FRAMES.saturating_sub(avail + 1);
        let to_write = frames.min(free);
        if to_write < frames {
            self.packets_dropped.fetch_add(1, Ordering::Relaxed);
        }
        for i in 0..to_write {
            let slot = (w & RING_MASK) * 2;
            // SAFETY: SPSC producer exclusively owns `[w..r+CAP)` before publishing `write_pos`.
            unsafe {
                *self.buf[slot].get() = samples[i * 2];
                *self.buf[slot + 1].get() = samples[i * 2 + 1];
            }
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
        self.frames_pushed
            .fetch_add(to_write as u64, Ordering::Relaxed);
    }

    /// Consumer-only (real-time audio callback safe: zero locks, zero allocations):
    /// fill `out_interleaved` (`out_frames * 2` floats) with click-free, clock-drift-compensated
    /// stereo audio.
    pub fn read_interleaved_rt(&self, out_interleaved: &mut [f32]) {
        let out_frames = out_interleaved.len() / 2;
        if out_frames == 0 {
            return;
        }
        let muted = self.muted.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let mut avail = w.wrapping_sub(r);
        let mut last_l = f32::from_bits(self.last_l_bits.load(Ordering::Relaxed));
        let mut last_r = f32::from_bits(self.last_r_bits.load(Ordering::Relaxed));

        let cb_floor = (out_frames + AUDIO_FRAME_SAMPLES).min(MAX_TARGET_FILL_FRAMES as usize);
        let j_floor = self.jitter_floor_frames.load(Ordering::Relaxed) as usize;
        let floor = cb_floor.max(j_floor).min(MAX_TARGET_FILL_FRAMES as usize);
        let target = (self.target_frames.load(Ordering::Relaxed) as usize).max(floor);

        // When muted, smoothly decay to zero and keep draining any leftover frames without
        // counting underruns or ratcheting target_frames (D-lat-4).
        if muted {
            if avail > 0 {
                r = r.wrapping_add(avail.min(out_frames));
                self.read_pos.store(r, Ordering::Release);
            }
            for i in 0..out_frames {
                last_l *= 0.92;
                last_r *= 0.92;
                if last_l.abs() < 1e-6 {
                    last_l = 0.0;
                }
                if last_r.abs() < 1e-6 {
                    last_r = 0.0;
                }
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;
            }
            self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
            self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
            self.frames_played
                .fetch_add(out_frames as u64, Ordering::Relaxed);
            return;
        }

        if !self.primed.load(Ordering::Relaxed) {
            if avail < target {
                // Carry exponential fade smoothly across callbacks instead of hard-stepping to 0.0!
                for i in 0..out_frames {
                    last_l *= 0.94;
                    last_r *= 0.94;
                    if last_l.abs() < 1e-6 {
                        last_l = 0.0;
                    }
                    if last_r.abs() < 1e-6 {
                        last_r = 0.0;
                    }
                    out_interleaved[i * 2] = last_l;
                    out_interleaved[i * 2 + 1] = last_r;
                }
                self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
                self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
                return;
            }
            self.primed.store(true, Ordering::Relaxed);
            // Trim any startup/re-prime socket backlog directly to `target` BEFORE audio starts
            // fading in so sessions never sit at 20-30 ms waiting seconds for 0.4% drift skew!
            if avail > target {
                let skip = avail - target;
                r = r.wrapping_add(skip);
                avail = target;
            }
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }

        // Hard overflow trim (e.g. Wi-Fi stall or sleep-wake burst) with smooth fade-in.
        let trim_threshold = (target + OVERFLOW_TRIM_MARGIN_FRAMES).max(OVERFLOW_TRIM_MIN_FRAMES);
        if avail > trim_threshold {
            let skip = avail.saturating_sub(target);
            r = r.wrapping_add(skip);
            avail = w.wrapping_sub(r);
            self.overflow_trims.fetch_add(1, Ordering::Relaxed);
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }

        // True midpoint ring depth across this callback (`avail` at entry -> `avail - out_frames` at exit).
        let mid_avail = avail.saturating_sub(out_frames / 2);
        self.queued_sum
            .fetch_add(mid_avail as u64, Ordering::Relaxed);
        self.callback_count.fetch_add(1, Ordering::Relaxed);

        // Gentle proportional clock-drift skew (±0.4% max). Inside a narrow deadband near target,
        // snap fractional phase gently back to 0.0 so steady-state audio runs at exact 1:1
        // passthrough with zero linear-interpolation treble cut (J2).
        let err = (avail as f64) - (target as f64);
        let raw_skew = (err * 0.000_015).clamp(-MAX_DRIFT_SKEW, MAX_DRIFT_SKEW);
        let mut frac = f64::from(self.read_frac_q16.load(Ordering::Relaxed)) / 65536.0;
        let step = if raw_skew.abs() < 0.000_25 {
            if frac > 0.0 && frac < 0.5 {
                1.0 - (frac / 64.0).min(0.003)
            } else if frac >= 0.5 {
                1.0 + ((1.0 - frac) / 64.0).min(0.003)
            } else {
                1.0
            }
        } else {
            1.0 + raw_skew
        };

        let mut fade_rem = self.fade_in_rem.load(Ordering::Relaxed);
        let mut had_underrun = false;

        for i in 0..out_frames {
            let cur_avail = w.wrapping_sub(r);
            if cur_avail >= 2 {
                let idx0 = (r & RING_MASK) * 2;
                let (mut l, mut rr) = if frac < 1e-4 {
                    // Exact 1:1 passthrough — zero treble roll-off!
                    // SAFETY: `cur_avail >= 2` guarantees `r` was published before `w`.
                    unsafe { (*self.buf[idx0].get(), *self.buf[idx0 + 1].get()) }
                } else {
                    let idx1 = (r.wrapping_add(1) & RING_MASK) * 2;
                    // SAFETY: `cur_avail >= 2` guarantees both `r` and `r + 1` were published.
                    let (l0, r0, l1, r1) = unsafe {
                        (
                            *self.buf[idx0].get(),
                            *self.buf[idx0 + 1].get(),
                            *self.buf[idx1].get(),
                            *self.buf[idx1 + 1].get(),
                        )
                    };
                    let t = frac as f32;
                    (l0 + (l1 - l0) * t, r0 + (r1 - r0) * t)
                };

                if fade_rem > 0 {
                    let gain = (FADE_IN_FRAMES - fade_rem + 1) as f32 / (FADE_IN_FRAMES as f32);
                    // Crossfade smoothly from `last_l/last_r` into the new signal (zero click!).
                    l = last_l * (1.0 - gain) + l * gain;
                    rr = last_r * (1.0 - gain) + rr * gain;
                    fade_rem -= 1;
                }
                last_l = l;
                last_r = rr;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;

                frac += step;
                if raw_skew.abs() < 0.000_25 && (frac - 1.0).abs() < 0.005 {
                    frac = 1.0;
                }
                let adv = frac.floor() as usize;
                if adv > 0 {
                    r = r.wrapping_add(adv.min(cur_avail - 1));
                    frac -= adv as f64;
                }
            } else {
                // Smooth fade-to-zero on underrun (no click/pop!).
                had_underrun = true;
                last_l *= 0.94;
                last_r *= 0.94;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;
            }
        }

        self.read_pos.store(r, Ordering::Release);
        self.read_frac_q16.store(
            (frac.clamp(0.0, 0.999_98) * 65536.0) as u32,
            Ordering::Relaxed,
        );
        self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
        self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
        self.fade_in_rem.store(fade_rem, Ordering::Relaxed);
        self.frames_played
            .fetch_add(out_frames as u64, Ordering::Relaxed);

        if had_underrun {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.clean_callbacks.store(0, Ordering::Relaxed);
            self.primed.store(false, Ordering::Relaxed);
            let cur = self.target_frames.load(Ordering::Relaxed).max(floor as u32);
            let next = (cur + AUDIO_FRAME_SAMPLES as u32).min(MAX_TARGET_FILL_FRAMES);
            self.target_frames.store(next, Ordering::Relaxed);
        } else {
            let clean = self.clean_callbacks.fetch_add(1, Ordering::Relaxed) + 1;
            // After ~2.0 s of clean callbacks, relax target gently back toward jitter floor.
            let relax_every = ((AUDIO_SAMPLE_RATE as usize * 2) / out_frames.max(1)) as u32;
            if clean >= relax_every.max(100) {
                self.clean_callbacks.store(0, Ordering::Relaxed);
                let cur = self.target_frames.load(Ordering::Relaxed);
                let fl = floor as u32;
                if cur > fl {
                    self.target_frames
                        .store(cur.saturating_sub(60).max(fl), Ordering::Relaxed);
                }
            }
        }
    }

    pub(crate) fn record_plc_frame(&self) {
        self.plc_frames.fetch_add(1, Ordering::Relaxed);
    }
}

/// Producer-side immediate-PLC Opus decoder + arrival-jitter estimator feeding [`AudioPlayoutBuffer`].
///
/// On a single QUIC datagram path, packet loss happens far more often than reordering; concealing
/// gaps **immediately** upon seeing `seq > expected` eliminates the ~10 ms hold-off stall that
/// otherwise drains tight (< 10 ms) playout buffers into underrun clicks (D1).
pub struct AudioJitterFeeder {
    decoder: OpusLowDelayDecoder,
    playout: Arc<AudioPlayoutBuffer>,
    next_seq: Option<u32>,
    last_arrival: Option<Instant>,
    rx_count: u64,
    jitter_us_ewma: f64,
    peak_late_us: f64,
    pcm_scratch: Vec<f32>,
}

impl AudioJitterFeeder {
    /// Construct a new Opus immediate-PLC feeder attached to `playout`.
    ///
    /// # Errors
    /// Returns an error if the platform Opus decoder fails to initialize.
    pub fn new(playout: Arc<AudioPlayoutBuffer>) -> Result<Self, String> {
        Ok(Self {
            decoder: OpusLowDelayDecoder::new()?,
            playout,
            next_seq: None,
            last_arrival: None,
            rx_count: 0,
            jitter_us_ewma: 0.0,
            peak_late_us: 0.0,
            pcm_scratch: vec![0.0; AUDIO_FRAME_FLOATS],
        })
    }

    /// Feed one incoming `DeskRtDatagram::AudioOpus` packet, updating arrival-jitter telemetry,
    /// concealing any short sequence gap (`1..=3`) immediately via Opus PLC, and pushing decoded
    /// stereo PCM into the lock-free playout ring.
    pub fn on_opus_packet(&mut self, seq: u32, payload: &[u8]) {
        self.on_opus_packet_at(seq, payload, Instant::now());
    }

    /// Deterministic timestamped variant (also used by simulated-time tests).
    pub fn on_opus_packet_at(&mut self, seq: u32, payload: &[u8], now: Instant) {
        if payload.is_empty() || payload.len() > AUDIO_MAX_PACKET_BYTES {
            return;
        }
        self.rx_count += 1;
        let Some(expected) = self.next_seq else {
            self.last_arrival = Some(now);
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        };

        let delta = seq.wrapping_sub(expected) as i32;
        if delta < 0 {
            // Late packet already concealed/played — drop cleanly.
            self.playout.packets_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Update steady-state jitter & positive-lateness envelope after the first 16 startup
        // packets (ignoring initial socket burst drain while OS audio hardware opens).
        if let Some(prev_at) = self.last_arrival {
            if self.rx_count > 16 {
                let expected_us = (u64::from((delta + 1) as u32)) * AUDIO_FRAME_US;
                let actual_us = now.saturating_duration_since(prev_at).as_micros() as u64;
                let diff_us = actual_us.abs_diff(expected_us).min(15_000) as f64;
                self.jitter_us_ewma += (diff_us - self.jitter_us_ewma) / 16.0;

                // Positive lateness (a packet arriving late) is what drains the ring; track it
                // with fast attack and slow decay (~1.5 s half-life) capped at 6.5 ms so steady
                // Wi-Fi p99 bursts stay glitch-free without a single 15 ms outlier pegging the
                // ring at 20+ ms for seconds.
                let late_us = actual_us.saturating_sub(expected_us).min(6_500) as f64;
                if late_us > self.peak_late_us {
                    self.peak_late_us = late_us;
                } else {
                    self.peak_late_us *= 0.996;
                }
                let margin_us = (self.jitter_us_ewma * 2.5).max(self.peak_late_us * 1.1);
                let jitter_frames =
                    (margin_us * f64::from(AUDIO_SAMPLE_RATE) / 1_000_000.0).ceil() as u32;
                let floor =
                    (128 + jitter_frames).clamp(DEFAULT_TARGET_FILL_FRAMES, MAX_TARGET_FILL_FRAMES);
                self.playout.set_jitter_floor_frames(floor);
            }
        }
        self.last_arrival = Some(now);

        if delta == 0 {
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Large jump (e.g. unmute or reconnect) -> resync immediately without PLC flood.
        if delta > 4 {
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Short loss (`1..=4` packets): conceal missing frames IMMEDIATELY with Opus PLC so the
        // tight playout ring NEVER drains waiting on a future packet (fixes D1!).
        let plc_count = (delta as usize).min(3);
        for _ in 0..plc_count {
            self.conceal_and_push();
        }
        self.decode_and_push(payload);
        self.next_seq = Some(seq.wrapping_add(1));
    }

    fn decode_and_push(&mut self, payload: &[u8]) {
        if let Ok(frames) = self.decoder.decode_frame(payload, &mut self.pcm_scratch) {
            if frames > 0 {
                self.playout
                    .push_interleaved(&self.pcm_scratch[..frames * 2]);
            }
        }
    }

    fn conceal_and_push(&mut self) {
        if let Ok(frames) = self.decoder.decode_plc(&mut self.pcm_scratch) {
            if frames > 0 {
                self.playout
                    .push_interleaved(&self.pcm_scratch[..frames * 2]);
                self.playout.record_plc_frame();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::audio::{OpusLowDelayEncoder, AUDIO_DEFAULT_BITRATE_BPS};

    /// D1 fix-proving simulated-time test: drives `AudioJitterFeeder` + `AudioPlayoutBuffer`
    /// with 2.5 ms Opus packets (440 Hz @ 0.5 amp) and 128-frame CoreAudio-sized output callbacks,
    /// drops seq 300, and asserts ZERO underruns, exactly 1 PLC frame, and zero audible clicks
    /// (`max_sample_step < 0.06` across the entire run).
    #[test]
    fn single_lost_packet_causes_zero_underruns_and_zero_clicks_in_simulation() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        let mut next_pkt_sample: u64 = 0;
        let mut next_cb_sample: u64 = 128;
        let mut seq: u32 = 0;
        let mut sample_idx: usize = 0;
        let mut prev_l: f32 = 0.0;
        let mut max_step_after_warmup: f32 = 0.0;

        while seq < 500 {
            if next_pkt_sample <= next_cb_sample {
                for i in 0..AUDIO_FRAME_SAMPLES {
                    let t = (sample_idx as f32) / (AUDIO_SAMPLE_RATE as f32);
                    let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    pcm_in[i * 2] = s;
                    pcm_in[i * 2 + 1] = s;
                    sample_idx += 1;
                }
                let n = enc.encode_frame(&pcm_in, &mut pkt).expect("encode");
                let now = t0 + Duration::from_micros(next_pkt_sample * 1_000_000 / 48_000);
                // Drop exactly one packet (seq 300)!
                if seq != 300 {
                    feeder.on_opus_packet_at(seq, &pkt[..n], now);
                }
                seq += 1;
                next_pkt_sample += AUDIO_FRAME_SAMPLES as u64;
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if seq > 40 {
                        let step = (l - prev_l).abs();
                        if step > max_step_after_warmup {
                            max_step_after_warmup = step;
                        }
                    }
                    prev_l = l;
                }
                next_cb_sample += 128;
            }
        }

        let st = playout.stats();
        assert_eq!(
            st.underruns, 0,
            "single lost packet caused underrun! stats={st:?}"
        );
        assert_eq!(st.plc_frames, 1, "expected 1 PLC frame for seq 300");
        assert!(
            max_step_after_warmup < 0.06,
            "audible click step {max_step_after_warmup:.4} exceeded 0.06 threshold"
        );
    }

    #[test]
    fn playout_buffer_underrun_and_resume_fade_prevents_hard_clicks_and_mute_does_not_ratchet() {
        let buf = AudioPlayoutBuffer::new();
        let block = vec![0.4f32; AUDIO_FRAME_FLOATS];
        let mut out = vec![0.0f32; 128 * 2];

        for _ in 0..4 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);

        // Muting and draining empty callbacks must NOT count as underruns or ratchet target.
        let before_target = buf.stats().target_frames;
        buf.set_muted(true);
        for _ in 0..10 {
            buf.read_interleaved_rt(&mut out);
        }
        assert_eq!(buf.stats().underruns, 0);
        assert_eq!(buf.stats().target_frames, before_target);
        buf.set_muted(false);

        // Force a real underrun while unmuted, then resume: verify smooth fade-out AND fade-in
        // without any sudden step > 0.06!
        for _ in 0..5 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        let mut prev = out[127 * 2];
        let mut max_step = 0.0f32;
        for _ in 0..8 {
            buf.read_interleaved_rt(&mut out);
            for f in 0..128 {
                let s = out[f * 2];
                max_step = max_step.max((s - prev).abs());
                prev = s;
            }
        }
        assert!(buf.stats().underruns > 0);
        // Push fresh frames to resume playback and verify fade-in has no hard jump.
        for _ in 0..6 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        for f in 0..128 {
            let s = out[f * 2];
            max_step = max_step.max((s - prev).abs());
            prev = s;
        }
        assert!(
            max_step < 0.06,
            "underrun/resume produced click step {max_step:.4}"
        );

        // Startup socket backlog (> 1000 frames queued while audio device opens) must trim
        // immediately down to `target` on prime rather than lingering at 20+ ms for seconds.
        let fresh = AudioPlayoutBuffer::new();
        for _ in 0..12 {
            fresh.push_interleaved(&block);
        }
        assert_eq!(fresh.stats().queued_frames, 12 * AUDIO_FRAME_SAMPLES);
        fresh.read_interleaved_rt(&mut out);
        assert!(
            fresh.stats().queued_frames <= DEFAULT_TARGET_FILL_FRAMES as usize,
            "prime must trim startup backlog to target, got {} queued",
            fresh.stats().queued_frames
        );
    }
}
