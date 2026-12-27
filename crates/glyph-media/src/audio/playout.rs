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
/// Maximum adaptive target fill under heavy Wi-Fi jitter (`2400` stereo frames = `50 ms`).
const MAX_TARGET_FILL_FRAMES: u32 = 2400;
/// Base extra slack above `target` before hard-trimming runaway backlog (`2160` frames = `45 ms`),
/// scaled with `target` so legitimate 25-40 ms Wi-Fi bursts arriving at target never trigger
/// spurious overflow trims while sleep/wake backlogs still trim promptly.
const OVERFLOW_TRIM_MARGIN_FRAMES: usize = 2160;
/// Maximum clock-drift micro-resample skew (`±0.4%`, pitch-imperceptible).
const MAX_DRIFT_SKEW: f64 = 0.004;
/// Fade-in duration in stereo frames (`64` frames = `1.33 ms`) on resume/trim so steps never click.
const FADE_IN_FRAMES: u32 = 64;
/// Adaptive target ratchet step on entering a mid-stream underrun episode (`240` frames = `5.0 ms`).
const UNDERRUN_RATCHET_FRAMES: u32 = 240;
/// Adaptive target relaxation step after sustained clean audio (`60` frames = `1.25 ms`).
const TARGET_RELAX_STEP_FRAMES: u32 = 60;
/// Uninterrupted clean audio duration (`12 s`) required before relaxing the underrun ratchet.
const TARGET_RELAX_CLEAN_SECS: usize = 12;
/// Continuous dead-air empty callback duration (`1.0 s`) before dropping back to initial `!primed`
/// startup mode (distinguishes brief mid-stream Wi-Fi stalls from long disconnects/restarts).
const REPRIME_SILENCE_FRAMES: u32 = AUDIO_SAMPLE_RATE;
/// Maximum short-loss sequence gap (`8` packets = `20 ms`) concealed via Opus PLC before treating
/// larger jumps as resync/unmute.
const MAX_PLC_GAP: i32 = 8;
/// Upper bound on Opus PLC frames synthesized for a single short-loss burst (`8` frames = `20 ms`).
const MAX_PLC_FRAMES: usize = 8;
/// Maximum per-packet positive lateness tracked by the Wi-Fi jitter envelope (`40 ms`).
const MAX_LATE_US: f64 = 40_000.0;
/// Cap on cumulative one-way transit excess tracked for post-stall burst-drain detection (`100 ms`).
const MAX_TRANSIT_EXCESS_US: f64 = 100_000.0;
/// Arrival gap above nominal (`250 ms`) treated as a stream pause (e.g. mute/unmute or PipeWire
/// idle-suspend where `seq` stops advancing, yielding `delta == 0` on resume) rather than a
/// network jitter stall: re-anchors transit delay without polluting the jitter envelope.
const PAUSE_REANCHOR_US: u64 = 250_000;
/// Upward baseline bleed (`5 ms/s` = `0.5%`, capped at `500 us` per packet) to absorb crystal
/// clock skew and clear permanent route latency shifts within seconds without masking real
/// single- or multi-step Wi-Fi stalls.
const BASELINE_BLEED_RATE: f64 = 0.005;
/// Peak-lateness hold window (`30 s`) so periodic Wi-Fi stalls spaced 10-30 s apart do not
/// collapse back to the 7 ms baseline between bursts.
const PEAK_HOLD_US: f64 = 30_000_000.0;
/// Slow exponential decay half-life (`20 s`) of `peak_late_us` after the hold window elapses.
const PEAK_DECAY_HALF_LIFE_US: f64 = 20_000_000.0;
/// Minimum observed lateness (`2 ms`) eligible to refresh the peak-hold window on repeat bursts.
const PEAK_REFRESH_MIN_US: f64 = 2_000.0;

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
    /// Current adaptive target buffer depth in stereo frames (`336..=2400`).
    target_frames: AtomicU32,
    /// Dynamic jitter floor updated by producer (`AudioJitterFeeder`) from measured packet jitter.
    jitter_floor_frames: AtomicU32,
    /// Smooth clean-callback counter to relax adaptive target back toward `jitter_floor_frames`.
    clean_callbacks: AtomicU32,
    /// Mute flag (`true` outputs silence without counting underruns or ratcheting target).
    muted: AtomicBool,
    /// Primed flag (`false` during initial stream startup or after `>= 1.0 s` dead-air silence).
    primed: AtomicBool,
    /// Consumer-only starvation episode flag so `target_frames` ratchets once per underrun
    /// episode rather than slamming to max across consecutive empty callbacks.
    starved: AtomicBool,
    /// Consumer-only counter of consecutive completely-empty callback frames (`0..=REPRIME_SILENCE_FRAMES`).
    starved_frames: AtomicU32,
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
            starved: AtomicBool::new(false),
            starved_frames: AtomicU32::new(0),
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
        let effective_target = self
            .target_frames
            .load(Ordering::Relaxed)
            .max(self.jitter_floor_frames.load(Ordering::Relaxed));
        AudioPlayoutStats {
            queued_frames: w.wrapping_sub(r),
            mean_queued_frames: mean_q,
            target_frames: effective_target,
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
            self.starved.store(false, Ordering::Relaxed);
            self.starved_frames.store(0, Ordering::Relaxed);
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
            self.starved.store(false, Ordering::Relaxed);
            self.starved_frames.store(0, Ordering::Relaxed);
            // Trim any initial startup socket backlog directly to `target` BEFORE audio starts
            // fading in so sessions never sit at 20-30 ms waiting seconds for 0.4% drift skew!
            if avail > target {
                let skip = avail - target;
                r = r.wrapping_add(skip);
                avail = target;
            }
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
        }

        // Hard overflow trim (e.g. sleep-wake backlog) with smooth fade-in. Margin scales with
        // `target` (at least `45 ms`) so legitimate 25-40 ms Wi-Fi bursts arriving at target
        // drain gently via clock-drift resampling instead of chopping audio.
        let trim_margin = target.max(OVERFLOW_TRIM_MARGIN_FRAMES);
        let trim_threshold = (target + trim_margin).min(RING_CAPACITY_FRAMES - 1024);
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
        let mut played_any = false;

        for i in 0..out_frames {
            let cur_avail = w.wrapping_sub(r);
            // Exact 1:1 passthrough (`frac < 1e-4`) only reads `idx0`, so a single final frame
            // (`cur_avail == 1`) must play cleanly without triggering a false underrun.
            let can_read = cur_avail >= 2 || (cur_avail == 1 && frac < 1e-4);
            if can_read {
                played_any = true;
                let idx0 = (r & RING_MASK) * 2;
                let (mut l, mut rr) = if frac < 1e-4 {
                    // Exact 1:1 passthrough — zero treble roll-off!
                    // SAFETY: `can_read` guarantees `cur_avail >= 1`, so `r` was published before `w`.
                    unsafe { (*self.buf[idx0].get(), *self.buf[idx0 + 1].get()) }
                } else {
                    let idx1 = (r.wrapping_add(1) & RING_MASK) * 2;
                    // SAFETY: `can_read` with `frac >= 1e-4` guarantees `cur_avail >= 2`, so both
                    // `r` and `r + 1` were published before `w`.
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
                    let step_adv = adv.min(cur_avail);
                    r = r.wrapping_add(step_adv);
                    frac = (frac - step_adv as f64).clamp(0.0, 0.999_98);
                }
            } else {
                // Smooth fade-to-zero on underrun (no click/pop!) and arm crossfade so the very
                // next arriving packet resumes immediately without dead-air re-prime lockout.
                had_underrun = true;
                fade_rem = FADE_IN_FRAMES;
                if cur_avail == 0 {
                    frac = 0.0;
                }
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
            // Ratchet target once per starvation episode (+5 ms) rather than on every empty
            // callback, and stay `primed` across brief mid-stream stalls so arriving audio
            // resumes immediately without re-prime silence lockout or burst discard.
            let was_starved = self.starved.swap(true, Ordering::Relaxed);
            if !was_starved {
                let cur = self.target_frames.load(Ordering::Relaxed).max(floor as u32);
                let next = (cur + UNDERRUN_RATCHET_FRAMES).min(MAX_TARGET_FILL_FRAMES);
                self.target_frames.store(next, Ordering::Relaxed);
            }
            if played_any {
                self.starved_frames.store(0, Ordering::Relaxed);
            } else {
                let starved_total = self
                    .starved_frames
                    .fetch_add(out_frames as u32, Ordering::Relaxed)
                    .saturating_add(out_frames as u32);
                if starved_total >= REPRIME_SILENCE_FRAMES {
                    self.primed.store(false, Ordering::Relaxed);
                    self.starved.store(false, Ordering::Relaxed);
                    self.starved_frames.store(0, Ordering::Relaxed);
                }
            }
        } else {
            self.starved.store(false, Ordering::Relaxed);
            self.starved_frames.store(0, Ordering::Relaxed);
            let clean = self.clean_callbacks.fetch_add(1, Ordering::Relaxed) + 1;
            // After ~12 s of uninterrupted clean callbacks, relax target gently back toward jitter floor.
            let relax_every =
                ((AUDIO_SAMPLE_RATE as usize * TARGET_RELAX_CLEAN_SECS) / out_frames.max(1)) as u32;
            if clean >= relax_every.max(100) {
                self.clean_callbacks.store(0, Ordering::Relaxed);
                let cur = self.target_frames.load(Ordering::Relaxed);
                let fl = floor as u32;
                if cur > fl {
                    self.target_frames.store(
                        cur.saturating_sub(TARGET_RELAX_STEP_FRAMES).max(fl),
                        Ordering::Relaxed,
                    );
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
    peak_hold_rem_us: f64,
    transit_excess_us: f64,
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
            peak_hold_rem_us: 0.0,
            transit_excess_us: 0.0,
            pcm_scratch: vec![0.0; AUDIO_FRAME_FLOATS],
        })
    }

    /// Feed one incoming `DeskRtDatagram::AudioOpus` packet, updating arrival-jitter telemetry,
    /// concealing any short sequence gap (`1..=8`, up to 20 ms) immediately via Opus PLC, and
    /// pushing decoded stereo PCM into the lock-free playout ring.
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

        // Large jump (> 20 ms, e.g. unmute or reconnect) -> resync immediately without PLC flood
        // and re-anchor the delay baseline so pauses are never mistaken for jitter bursts.
        if delta > MAX_PLC_GAP {
            self.transit_excess_us = 0.0;
            self.last_arrival = Some(now);
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Update steady-state jitter & attack-hold-decay positive-lateness envelope after the
        // first 16 startup packets (ignoring initial socket burst drain while OS audio opens).
        if let Some(prev_at) = self.last_arrival {
            if self.rx_count > 16 {
                let expected_us = (u64::from((delta + 1) as u32)) * AUDIO_FRAME_US;
                let actual_us = now.saturating_duration_since(prev_at).as_micros() as u64;
                if actual_us.saturating_sub(expected_us) >= PAUSE_REANCHOR_US {
                    // Stream pause (e.g. mute/unmute or PipeWire idle-suspend with `delta == 0`):
                    // re-anchor transit baseline without mistaking silence for a 40 ms stall.
                    self.transit_excess_us = 0.0;
                } else {
                    let actual_f = actual_us as f64;
                    let expected_f = expected_us as f64;

                    // Track cumulative one-way transit excess above the rolling minimum-delay
                    // baseline so both single-packet stalls and multi-step stalls are captured,
                    // while a 0.5% upward baseline bleed absorbs clock skew and route shifts.
                    let prev_excess = self.transit_excess_us;
                    let delta_delay_us = actual_f - expected_f;
                    let baseline_bleed_us = (actual_f * BASELINE_BLEED_RATE).min(500.0);
                    self.transit_excess_us = (prev_excess + delta_delay_us - baseline_bleed_us)
                        .clamp(0.0, MAX_TRANSIT_EXCESS_US);

                    // Back-to-back burst drain right after a stall (`actual_us ~ 0`, or catching
                    // up an existing positive transit backlog) is NOT fresh jitter and must
                    // neither inflate `jitter_us_ewma` nor prematurely decay the peak envelope.
                    let is_burst_drain = actual_us < expected_us / 2
                        || (actual_us < expected_us && prev_excess > expected_f);

                    if !is_burst_drain {
                        let diff_us =
                            actual_us.abs_diff(expected_us).min(MAX_LATE_US as u64) as f64;
                        self.jitter_us_ewma += (diff_us - self.jitter_us_ewma) / 16.0;
                    }

                    // Only incorporate cumulative `transit_excess_us` on genuinely late packets
                    // (`instant_late_us >= PEAK_REFRESH_MIN_US`) so multi-step stalls still
                    // accumulate while normal packets after a permanent route latency shift do
                    // not spuriously re-trigger the 30 s peak-hold window.
                    let instant_late_us = actual_us.saturating_sub(expected_us) as f64;
                    let observed_late_us = if is_burst_drain {
                        0.0
                    } else if instant_late_us >= PEAK_REFRESH_MIN_US {
                        instant_late_us.max(self.transit_excess_us)
                    } else {
                        instant_late_us
                    }
                    .min(MAX_LATE_US);

                    if observed_late_us > self.peak_late_us {
                        // Fast attack on real late bursts (up to 40 ms).
                        self.peak_late_us = observed_late_us;
                        self.peak_hold_rem_us = PEAK_HOLD_US;
                    } else if observed_late_us >= PEAK_REFRESH_MIN_US
                        && observed_late_us >= self.peak_late_us * 0.75
                    {
                        // Repeat burst near current peak: refresh hold window so periodic Wi-Fi
                        // stalls spaced 10-30 s apart never collapse back toward 7 ms.
                        self.peak_hold_rem_us = PEAK_HOLD_US;
                    } else if !is_burst_drain {
                        // Wall-time driven hold + slow exponential decay (20 s half-life after
                        // 30 s hold) so clean LAN stays tight near 7 ms while periodic Wi-Fi
                        // stays stable.
                        let dt_us = actual_f.min(1_000_000.0);
                        if self.peak_hold_rem_us > 0.0 {
                            self.peak_hold_rem_us = (self.peak_hold_rem_us - dt_us).max(0.0);
                        } else if self.peak_late_us > 0.0 {
                            let decay =
                                (-dt_us * std::f64::consts::LN_2 / PEAK_DECAY_HALF_LIFE_US).exp();
                            self.peak_late_us *= decay;
                            if self.peak_late_us < 1.0 {
                                self.peak_late_us = 0.0;
                            }
                        }
                    }

                    let margin_us = (self.jitter_us_ewma * 2.5).max(self.peak_late_us * 1.15);
                    let jitter_frames =
                        (margin_us * f64::from(AUDIO_SAMPLE_RATE) / 1_000_000.0).ceil() as u32;
                    let base_cushion = (128 + AUDIO_FRAME_SAMPLES) as u32;
                    let floor = (base_cushion + jitter_frames)
                        .clamp(DEFAULT_TARGET_FILL_FRAMES, MAX_TARGET_FILL_FRAMES);
                    self.playout.set_jitter_floor_frames(floor);
                }
            }
        }
        self.last_arrival = Some(now);

        if delta == 0 {
            self.decode_and_push(payload);
            self.next_seq = Some(seq.wrapping_add(1));
            return;
        }

        // Short loss (`1..=8` packets = up to 20 ms): conceal missing frames IMMEDIATELY with
        // bounded Opus PLC so the playout ring neither drains nor drops short Wi-Fi loss bursts.
        let plc_count = (delta as usize).min(MAX_PLC_FRAMES);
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

    fn encode_sine_frame(
        enc: &mut OpusLowDelayEncoder,
        sample_idx: &mut usize,
        pcm_in: &mut [f32],
        pkt: &mut [u8],
    ) -> usize {
        for i in 0..AUDIO_FRAME_SAMPLES {
            let t = (*sample_idx as f32) / (AUDIO_SAMPLE_RATE as f32);
            let s = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm_in[i * 2] = s;
            pcm_in[i * 2 + 1] = s;
            *sample_idx += 1;
        }
        enc.encode_frame(pcm_in, pkt).expect("encode")
    }

    /// Deterministic lightweight PRNG (xorshift64) for reproducible simulated network traces.
    fn next_u64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// Requirement 6(a): Realistic Wi-Fi trace with periodic 25 ms arrival stalls spaced 12-14 s
    /// apart (0% loss, 128-frame OS callbacks, burst drain after each stall) proving the buffer
    /// adapts past the old 9.83 ms cap and rides through all subsequent 25 ms stalls with
    /// 0 underruns, 0 overflow trims, and smooth audio (`max_step < 0.06`).
    #[test]
    fn wifi_periodic_25ms_stalls_adapt_and_ride_through_cleanly() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        // 42 seconds = 16,800 packets (2.5 ms each) with 25 ms arrival stalls at 2s, 14s, 28s, 40s.
        const TOTAL_PKTS: u32 = 16_800;
        const STALL_STARTS_US: [u64; 4] = [2_000_000, 14_000_000, 28_000_000, 40_000_000];
        const STALL_DUR_US: u64 = 25_000;
        const CHECKPOINT_SEQ: u32 = 2_000; // t = 5.0 s (after Stall #1 has adapted and refilled)

        let mut rng: u64 = 0x51a1_cafe_1234_5678;
        let mut arrival_times_us = Vec::with_capacity(TOTAL_PKTS as usize);
        let mut prev_arr_us: u64 = 0;
        for seq in 0..TOTAL_PKTS {
            let nominal_us = u64::from(seq) * AUDIO_FRAME_US;
            // Light background Wi-Fi jitter (-250..+250 us) plus 25 ms radio stalls with
            // realistic 50 us back-to-back burst drains when each stall clears.
            let jitter_us = (next_u64(&mut rng) % 501) as i64 - 250;
            let mut arr_us = nominal_us.saturating_add_signed(jitter_us);
            for &stall_start in &STALL_STARTS_US {
                let stall_end = stall_start + STALL_DUR_US;
                if nominal_us >= stall_start && nominal_us < stall_end {
                    arr_us = stall_end;
                    break;
                }
            }
            if seq > 0 && arr_us < prev_arr_us + 50 {
                arr_us = prev_arr_us + 50;
            }
            prev_arr_us = arr_us;
            arrival_times_us.push(arr_us);
        }

        let mut seq: u32 = 0;
        let mut cb_idx: u64 = 1;
        let mut sample_idx: usize = 0;
        let mut prev_l: f32 = 0.0;
        let mut max_step_after_warmup: f32 = 0.0;
        let mut underruns_at_checkpoint: Option<u64> = None;

        while seq < TOTAL_PKTS {
            let next_pkt_us = arrival_times_us[seq as usize];
            // Exact 48 kHz monotonic callback schedule: cb_idx * 128 / 48_000 s.
            let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);

            if next_pkt_us <= next_cb_us {
                let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
                feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(next_pkt_us));
                seq += 1;
                if seq == CHECKPOINT_SEQ {
                    let mid = playout.stats();
                    assert!(
                        mid.target_frames >= 1300,
                        "buffer failed to adapt past 25 ms stall: target_frames={} ({:.2} ms)",
                        mid.target_frames,
                        f64::from(mid.target_frames) / 48.0
                    );
                    underruns_at_checkpoint = Some(mid.underruns);
                }
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if seq > 60 {
                        let step = (l - prev_l).abs();
                        if step > max_step_after_warmup {
                            max_step_after_warmup = step;
                        }
                    }
                    prev_l = l;
                }
                cb_idx += 1;
            }
        }

        let st = playout.stats();
        let u_cp = underruns_at_checkpoint.expect("checkpoint reached");
        assert_eq!(
            st.underruns, u_cp,
            "subsequent 25 ms Wi-Fi stalls caused underruns (before={u_cp}, after={}): stats={st:?}",
            st.underruns
        );
        assert_eq!(
            st.overflow_trims, 0,
            "25 ms Wi-Fi bursts must not trigger overflow trims: stats={st:?}"
        );
        assert_eq!(st.packets_dropped, 0);
        assert!(
            max_step_after_warmup < 0.06,
            "audible click step {max_step_after_warmup:.4} exceeded 0.06 threshold"
        );
    }

    /// Requirement 6(b): Clean wired LAN trace (< 1 ms jitter, 0% loss) must stay tight near the
    /// 7 ms baseline (~5.7-10 ms mean ring depth) with zero latency bloat, zero underruns, and
    /// zero overflow trims.
    #[test]
    fn clean_lan_trace_stays_tight_near_baseline() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        const TOTAL_PKTS: u32 = 4_000; // 10 seconds
        let mut rng: u64 = 0x1a00_beef_4242_9999;
        let mut seq: u32 = 0;
        let mut cb_idx: u64 = 1;
        let mut sample_idx: usize = 0;
        let mut prev_l: f32 = 0.0;
        let mut max_step_after_warmup: f32 = 0.0;
        let mut prev_arr_us: u64 = 0;

        let mut next_pkt_us_for = |s: u32, prev: &mut u64| -> u64 {
            let nominal = u64::from(s) * AUDIO_FRAME_US;
            // Deterministic ±400 us jitter (< 1 ms peak-to-peak).
            let jitter = (next_u64(&mut rng) % 801) as i64 - 400;
            let arr = nominal.saturating_add_signed(jitter).max(*prev);
            *prev = arr;
            arr
        };
        let mut next_pkt_us = next_pkt_us_for(0, &mut prev_arr_us);

        while seq < TOTAL_PKTS {
            let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
            if next_pkt_us <= next_cb_us {
                let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
                feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(next_pkt_us));
                seq += 1;
                if seq < TOTAL_PKTS {
                    next_pkt_us = next_pkt_us_for(seq, &mut prev_arr_us);
                }
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if seq > 60 {
                        max_step_after_warmup = max_step_after_warmup.max((l - prev_l).abs());
                    }
                    prev_l = l;
                }
                cb_idx += 1;
            }
        }

        let st = playout.stats();
        assert_eq!(st.underruns, 0, "clean LAN underrun: stats={st:?}");
        assert_eq!(
            st.overflow_trims, 0,
            "clean LAN overflow trim: stats={st:?}"
        );
        assert_eq!(st.packets_dropped, 0);
        assert!(
            st.target_frames <= 480,
            "clean LAN target bloated to {} frames ({:.2} ms)",
            st.target_frames,
            f64::from(st.target_frames) / 48.0
        );
        assert!(
            (200..=480).contains(&st.mean_queued_frames),
            "clean LAN mean ring depth out of tight baseline range: {} frames ({:.2} ms)",
            st.mean_queued_frames,
            f64::from(st.mean_queued_frames) / 48.0
        );
        assert!(
            max_step_after_warmup < 0.06,
            "clean LAN click step {max_step_after_warmup:.4} exceeded 0.06"
        );
    }

    /// Requirement 6(c): Mid-stream starvation must resume immediately on the very next arriving
    /// packet without re-prime silence lockout or discarding arriving bursts, and `cur_avail == 1`
    /// at exact 1:1 passthrough (`frac < 1e-4`) must not falsely trigger an underrun.
    #[test]
    fn mid_stream_starvation_resumes_immediately_without_lockout_or_burst_discard() {
        let buf = AudioPlayoutBuffer::new();
        let block = vec![0.4f32; AUDIO_FRAME_FLOATS];
        let mut out = vec![0.0f32; 128 * 2];

        // Prime buffer cleanly, then simulate a Wi-Fi target of 25 ms (1200 frames).
        for _ in 0..4 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        buf.set_jitter_floor_frames(1200);

        // Drain the ring completely dry to trigger mid-stream starvation.
        for _ in 0..8 {
            buf.read_interleaved_rt(&mut out);
        }
        assert!(buf.stats().underruns > 0);
        let mut prev = out[127 * 2];

        // Push a SINGLE 2.5 ms packet (120 frames << 1200-frame target) and read immediately:
        // must crossfade into real audio immediately instead of outputting dead re-prime silence!
        buf.push_interleaved(&block);
        buf.read_interleaved_rt(&mut out);
        let mut peak = 0.0f32;
        let mut max_step = 0.0f32;
        for f in 0..128 {
            let s = out[f * 2];
            peak = peak.max(s.abs());
            max_step = max_step.max((s - prev).abs());
            prev = s;
        }
        assert!(
            peak > 0.2,
            "mid-stream starvation locked out in re-prime silence instead of resuming on next packet (peak={peak:.4})"
        );
        assert!(
            max_step < 0.06,
            "immediate mid-stream resume produced click step {max_step:.4}"
        );

        // Drain dry again, then deliver a 14-packet (35 ms = 1680 frames) Wi-Fi burst (> 1200 target):
        // must resume immediately WITHOUT discarding `avail - target` frames of the arriving burst.
        for _ in 0..6 {
            buf.read_interleaved_rt(&mut out);
        }
        prev = out[127 * 2];
        for _ in 0..14 {
            buf.push_interleaved(&block);
        }
        buf.read_interleaved_rt(&mut out);
        let st_after_burst = buf.stats();
        let mut burst_peak = 0.0f32;
        let mut burst_max_step = 0.0f32;
        for f in 0..128 {
            let s = out[f * 2];
            burst_peak = burst_peak.max(s.abs());
            burst_max_step = burst_max_step.max((s - prev).abs());
            prev = s;
        }
        assert!(burst_peak > 0.2, "burst resume failed to output audio");
        assert!(
            burst_max_step < 0.06,
            "burst resume produced click step {burst_max_step:.4}"
        );
        assert_eq!(st_after_burst.overflow_trims, 0);
        assert!(
            st_after_burst.queued_frames >= 1500,
            "mid-stream burst was discarded by re-prime skip: expected >=1500 queued, got {}",
            st_after_burst.queued_frames
        );

        // Exact 1:1 passthrough (`frac < 1e-4`) reading down to the exact final frame
        // (`cur_avail == 1`) must NOT falsely trigger an underrun or strand that last frame.
        // Case 1: full drain at exact `step == 1.0` (`avail == target == MAX_TARGET_FILL_FRAMES`).
        let exact = AudioPlayoutBuffer::new();
        let exact_frames = MAX_TARGET_FILL_FRAMES as usize;
        let exact_in = vec![0.35f32; exact_frames * 2];
        let mut exact_out = vec![0.0f32; exact_frames * 2];
        exact.push_interleaved(&exact_in);
        exact.read_interleaved_rt(&mut exact_out);
        let st_exact = exact.stats();
        assert_eq!(
            st_exact.underruns, 0,
            "exact 1:1 read down to cur_avail==1 triggered false underrun: {st_exact:?}"
        );
        assert_eq!(
            st_exact.queued_frames, 0,
            "exact 1:1 read left final frame stranded: {st_exact:?}"
        );

        // Case 2: primed buffer (`exact`, currently at `queued_frames == 0` and `frac == 0.0`)
        // with exactly 1 frame pushed (`cur_avail == 1`, `frac < 1e-4`) produces that sample
        // cleanly on a 1-frame callback with 0 underruns.
        let single_in = [0.42f32, 0.42f32];
        let mut single_out = [0.0f32; 2];
        exact.push_interleaved(&single_in);
        assert_eq!(exact.stats().queued_frames, 1);
        exact.read_interleaved_rt(&mut single_out);
        assert_eq!(
            exact.stats().underruns,
            0,
            "cur_avail==1 with frac<1e-4 must not falsely underrun"
        );
        assert!(
            (single_out[0] - 0.42).abs() < 1e-4,
            "cur_avail==1 with frac<1e-4 must output the exact sample, got {}",
            single_out[0]
        );

        // True long dead-air silence (>= 1.0 s continuous empty callbacks) drops back to `!primed`
        // so disconnected sessions stop accruing unbounded underruns and re-prime cleanly.
        let long_gap = AudioPlayoutBuffer::new();
        for _ in 0..4 {
            long_gap.push_interleaved(&block);
        }
        long_gap.read_interleaved_rt(&mut out);
        for _ in 0..400 {
            long_gap.read_interleaved_rt(&mut out);
        }
        let underruns_after_1s = long_gap.stats().underruns;
        for _ in 0..50 {
            long_gap.read_interleaved_rt(&mut out);
        }
        assert_eq!(
            long_gap.stats().underruns,
            underruns_after_1s,
            "long >=1s disconnect should re-enter !primed and stop racking up underruns"
        );
    }

    /// Requirement 6(d): A 6-packet loss burst (`delta == 6`, 15 ms) must invoke Opus PLC instead
    /// of dropping silently, while larger jumps (`delta > 8`, > 20 ms) resync cleanly without
    /// a PLC flood.
    #[test]
    fn six_packet_loss_burst_invokes_plc_and_large_jump_resyncs() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        // First adapt the jitter buffer via a realistic 25 ms Wi-Fi stall at t = 0.25 s
        // (seq 100..110), let it stabilize until t = 4.0 s (seq 1600), then drop 6 consecutive
        // packets (seq 1600..1606 -> delta == 6) and later 9 consecutive packets (seq 1900..1909
        // -> delta == 9 > MAX_PLC_GAP).
        const TOTAL_PKTS: u32 = 2_100;
        let mut arrival_times_us = Vec::with_capacity(TOTAL_PKTS as usize);
        let mut prev_arr_us = 0u64;
        for seq in 0..TOTAL_PKTS {
            let nominal_us = u64::from(seq) * AUDIO_FRAME_US;
            let mut arr_us = if (250_000..275_000).contains(&nominal_us) {
                275_000
            } else {
                nominal_us
            };
            if seq > 0 && arr_us < prev_arr_us + 50 {
                arr_us = prev_arr_us + 50;
            }
            prev_arr_us = arr_us;
            arrival_times_us.push(arr_us);
        }

        let mut seq: u32 = 0;
        let mut cb_idx: u64 = 1;
        let mut sample_idx: usize = 0;
        let mut prev_l: f32 = 0.0;
        let mut max_step_around_plc: f32 = 0.0;
        let mut underruns_before_loss: Option<u64> = None;

        while seq < TOTAL_PKTS {
            let next_pkt_us = arrival_times_us[seq as usize];
            let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
            if next_pkt_us <= next_cb_us {
                let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
                if seq == 1_550 {
                    underruns_before_loss = Some(playout.stats().underruns);
                }
                let dropped_short = (1_600..1_606).contains(&seq);
                let dropped_large = (1_900..1_909).contains(&seq);
                if !dropped_short && !dropped_large {
                    feeder.on_opus_packet_at(
                        seq,
                        &pkt[..n],
                        t0 + Duration::from_micros(next_pkt_us),
                    );
                }
                seq += 1;
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if (1_550..1_850).contains(&seq) {
                        max_step_around_plc = max_step_around_plc.max((l - prev_l).abs());
                    }
                    prev_l = l;
                }
                cb_idx += 1;
            }
        }

        let st = playout.stats();
        let u_before = underruns_before_loss.expect("pre-loss checkpoint reached");
        assert_eq!(
            st.plc_frames, 6,
            "expected exactly 6 PLC frames for delta==6 and 0 for delta==9 resync: stats={st:?}"
        );
        assert_eq!(
            st.underruns, u_before,
            "adapted Wi-Fi ring should ride through 6-packet PLC burst with 0 new underruns: stats={st:?}"
        );
        assert!(
            max_step_around_plc < 0.06,
            "6-packet PLC burst produced click step {max_step_around_plc:.4}"
        );
    }

    /// Direct verification of: (1) back-to-back burst drain packets (`actual_us == 0`) neither
    /// inflating `jitter_us_ewma` nor prematurely decaying `peak_late_us`; (2) 30 s peak-hold
    /// followed by smooth clean-path decay back to baseline; (3) underrun ratchet stepping +240
    /// frames once per episode and relaxing slowly after 12 s (not 2 s).
    #[test]
    fn burst_drain_preserves_envelope_and_ratchet_relaxes_slowly() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut sample_idx = 0usize;
        let mut seq = 0u32;
        let mut now_us = 0u64;

        // Warm up past the 16-packet startup window cleanly.
        for _ in 0..24 {
            let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
            feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(now_us));
            seq += 1;
            now_us += AUDIO_FRAME_US;
        }

        // Inject a 25 ms stall (`actual_us = 27_500`, `late_us = 25_000`).
        now_us += 25_000;
        let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
        feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(now_us));
        seq += 1;

        let peak_after_stall = feeder.peak_late_us;
        let ewma_after_stall = feeder.jitter_us_ewma;
        assert!(
            (peak_after_stall - 25_000.0).abs() < 1.0,
            "expected 25 ms peak attack, got {peak_after_stall}"
        );

        // Deliver 10 back-to-back burst-drain packets at `actual_us == 0`:
        // neither `peak_late_us` nor `jitter_us_ewma` may be perturbed!
        for _ in 0..10 {
            let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
            feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(now_us));
            seq += 1;
        }
        assert_eq!(
            feeder.peak_late_us, peak_after_stall,
            "burst-drain packets prematurely decayed peak_late_us"
        );
        assert_eq!(
            feeder.jitter_us_ewma, ewma_after_stall,
            "burst-drain packets falsely inflated jitter_us_ewma"
        );

        // Advance 25 s of clean packets (within the 30 s peak-hold window): peak must stay held.
        for _ in 0..10_000 {
            now_us += AUDIO_FRAME_US;
            let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
            feeder.on_opus_packet_at(seq, &pkt[..n], t0 + Duration::from_micros(now_us));
            seq += 1;
        }
        assert_eq!(
            feeder.peak_late_us, peak_after_stall,
            "peak_late_us collapsed before 30 s hold window elapsed"
        );
        assert!(playout.stats().target_frames >= 1500);

        // Advance another 95 s of clean packets (total 120 s quiet -> 90 s past hold = 4.5 half-lives):
        // envelope must smoothly relax back down to clean-LAN baseline (`336` frames).
        let quiet_pkt_len = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
        for _ in 0..38_000 {
            now_us += AUDIO_FRAME_US;
            feeder.on_opus_packet_at(
                seq,
                &pkt[..quiet_pkt_len],
                t0 + Duration::from_micros(now_us),
            );
            seq += 1;
        }
        assert_eq!(
            playout.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES,
            "jitter floor failed to relax back to baseline after sustained clean audio: peak={}",
            feeder.peak_late_us
        );

        // Verify underrun ratchet steps +240 frames ONCE per episode and relaxes after ~12 s.
        let rbuf = AudioPlayoutBuffer::new();
        let block = vec![0.25f32; AUDIO_FRAME_FLOATS];
        let mut out = vec![0.0f32; 128 * 2];
        for _ in 0..4 {
            rbuf.push_interleaved(&block);
        }
        rbuf.read_interleaved_rt(&mut out);
        // Trigger 6 consecutive empty callbacks (one starvation episode).
        for _ in 0..8 {
            rbuf.read_interleaved_rt(&mut out);
        }
        assert_eq!(
            rbuf.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES + UNDERRUN_RATCHET_FRAMES,
            "expected single +240 ratchet for one starvation episode"
        );
        // Feed 3 seconds of clean callbacks (1125 callbacks @ 128 frames): must NOT relax yet!
        for _ in 0..1125 {
            while rbuf.stats().queued_frames < 800 {
                rbuf.push_interleaved(&block);
            }
            rbuf.read_interleaved_rt(&mut out);
        }
        assert_eq!(
            rbuf.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES + UNDERRUN_RATCHET_FRAMES,
            "ratchet relaxed too early (before 12 s)"
        );
        // Feed another 10 seconds of clean callbacks (crossing 12 s total): must relax by -60.
        for _ in 0..3750 {
            while rbuf.stats().queued_frames < 800 {
                rbuf.push_interleaved(&block);
            }
            rbuf.read_interleaved_rt(&mut out);
        }
        assert_eq!(
            rbuf.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES + UNDERRUN_RATCHET_FRAMES - TARGET_RELAX_STEP_FRAMES,
            "ratchet should relax by -60 frames after 12 s of clean callbacks"
        );
    }

    /// Counterfactual test for verifier review #7:
    /// (a) A `delta == 0` 2 s mute/unmute or PipeWire idle-suspend pause on a clean LAN must
    ///     re-anchor transit delay instead of slamming `target_frames` to 50 ms;
    /// (b) A permanent +20 ms route latency shift followed by steady `±400 us` clean packets must
    ///     let `peak_hold_rem_us` expire cleanly in ~30 s (not endlessly refreshed by stale
    ///     `transit_excess_us`) and decay back to baseline;
    /// (c) Consecutive multi-step late packets (`+12 ms` then `+13 ms`) still accumulate via
    ///     `transit_excess_us` to capture the full ~25 ms stall.
    #[test]
    fn pause_reanchor_and_route_shift_do_not_lock_latency_high() {
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut sample_idx = 0usize;
        let pkt_len = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);

        // (a) Clean LAN + 2 s `delta == 0` mute/unmute pause keeps target at baseline (336 frames).
        let playout_a = AudioPlayoutBuffer::new();
        let mut feeder_a = AudioJitterFeeder::new(Arc::clone(&playout_a)).expect("feeder_a");
        let t0 = Instant::now();
        let mut seq = 0u32;
        let mut now_us = 0u64;
        for _ in 0..40 {
            feeder_a.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
            seq += 1;
            now_us += AUDIO_FRAME_US;
        }
        // 2.0 s idle pause with `seq` NOT advancing (`delta == 0` on resume).
        now_us += 2_000_000;
        for _ in 0..40 {
            feeder_a.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
            seq += 1;
            now_us += AUDIO_FRAME_US;
        }
        assert_eq!(
            playout_a.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES,
            "2 s delta==0 pause slammed clean-LAN target to {} frames (peak_late_us={})",
            playout_a.stats().target_frames,
            feeder_a.peak_late_us
        );
        assert!(
            feeder_a.peak_late_us < 1_000.0,
            "2 s delta==0 pause polluted peak_late_us={}",
            feeder_a.peak_late_us
        );

        // (b) Permanent +20 ms route latency shift followed by steady ±400 us clean packets must
        // let the 30 s hold expire right on schedule and decay cleanly back to baseline.
        let playout_b = AudioPlayoutBuffer::new();
        let mut feeder_b = AudioJitterFeeder::new(Arc::clone(&playout_b)).expect("feeder_b");
        let mut rng = 0x7777_abcd_1234_ef01u64;
        seq = 0;
        for _ in 0..40 {
            let arr = u64::from(seq) * AUDIO_FRAME_US;
            feeder_b.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(arr));
            seq += 1;
        }
        // Permanent +20 ms shift: every packet from here on arrives at `nominal + 20_000 ± 400 us`.
        let shift_us = 20_000u64;
        // First shifted packet attacks peak_late_us to ~20 ms and sets hold = 30 s.
        let first_shift_arr = u64::from(seq) * AUDIO_FRAME_US + shift_us;
        feeder_b.on_opus_packet_at(
            seq,
            &pkt[..pkt_len],
            t0 + Duration::from_micros(first_shift_arr),
        );
        let mut prev_arr_us = first_shift_arr;
        seq += 1;
        assert!(
            (feeder_b.peak_late_us - 20_000.0).abs() < 100.0,
            "expected ~20 ms initial attack on route shift, got {}",
            feeder_b.peak_late_us
        );

        // Feed 15 s (6,000 packets) of steady ±400 us jitter on the shifted baseline:
        // `peak_hold_rem_us` must have counted down by ~15 s (NOT stayed pinned near 30 s!).
        for _ in 0..6_000 {
            let nominal = u64::from(seq) * AUDIO_FRAME_US + shift_us;
            let jitter = (next_u64(&mut rng) % 801) as i64 - 400;
            let arr = nominal.saturating_add_signed(jitter).max(prev_arr_us);
            feeder_b.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(arr));
            prev_arr_us = arr;
            seq += 1;
        }
        assert!(
            feeder_b.peak_hold_rem_us < 17_000_000.0,
            "stale transit_excess_us spuriously refreshed peak_hold_rem_us={:.0} us after 15 s",
            feeder_b.peak_hold_rem_us
        );

        // Feed another 25 s (total 40 s = 10 s past 30 s hold): peak must have decayed noticeably
        // (by ~2^(-10/20) = 0.707 -> ~14 ms) instead of staying locked at 20 ms!
        for _ in 0..10_000 {
            let nominal = u64::from(seq) * AUDIO_FRAME_US + shift_us;
            let jitter = (next_u64(&mut rng) % 801) as i64 - 400;
            let arr = nominal.saturating_add_signed(jitter).max(prev_arr_us);
            feeder_b.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(arr));
            prev_arr_us = arr;
            seq += 1;
        }
        assert!(
            feeder_b.peak_late_us < 16_000.0,
            "route-shifted peak failed to decay after 40 s (peak_late_us={})",
            feeder_b.peak_late_us
        );

        // Feed another 80 s (total 120 s): must relax all the way back to clean-LAN baseline!
        for _ in 0..32_000 {
            let nominal = u64::from(seq) * AUDIO_FRAME_US + shift_us;
            let jitter = (next_u64(&mut rng) % 801) as i64 - 400;
            let arr = nominal.saturating_add_signed(jitter).max(prev_arr_us);
            feeder_b.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(arr));
            prev_arr_us = arr;
            seq += 1;
        }
        assert_eq!(
            playout_b.stats().target_frames,
            DEFAULT_TARGET_FILL_FRAMES,
            "route-shifted target failed to return to baseline after 120 s: peak={}",
            feeder_b.peak_late_us
        );

        // (c) Multi-step stall (+12 ms followed immediately by +13 ms) still accumulates to ~25 ms.
        let playout_c = AudioPlayoutBuffer::new();
        let mut feeder_c = AudioJitterFeeder::new(Arc::clone(&playout_c)).expect("feeder_c");
        seq = 0;
        now_us = 0;
        for _ in 0..24 {
            feeder_c.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
            seq += 1;
            now_us += AUDIO_FRAME_US;
        }
        now_us += 12_000;
        feeder_c.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        now_us += AUDIO_FRAME_US + 13_000;
        feeder_c.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        assert!(
            feeder_c.peak_late_us >= 24_500.0,
            "multi-step stall failed to accumulate full ~25 ms excess: peak={}",
            feeder_c.peak_late_us
        );
    }
}
