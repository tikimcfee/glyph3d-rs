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
/// Maximum clock-drift micro-resample skew (`±0.2%` = `±3.46 cents`, below dynamic pitch-glide JND
/// while still refilling a post-burst Wi-Fi deficit in ~5 s).
const MAX_DRIFT_SKEW: f64 = 0.002;
/// One-pole LPF divisor on callback-entry ring fill (`tau ≈ 341 ms` at 128-frame callbacks) so the
/// 25 Hz 120-vs-128 frame beat sawtooth and 25 ms Wi-Fi cushion drains never excite the resampler.
const AVAIL_EWMA_DIVISOR: f64 = 128.0;
/// Hysteresis threshold (`96` frames = `2.0 ms`) above which filtered fill error engages resampling.
const DRIFT_ENGAGE_FRAMES: f64 = 96.0;
/// Hysteresis threshold (`24` frames = `0.5 ms`) below which resampling disengages back to 1:1.
const DRIFT_DISENGAGE_FRAMES: f64 = 24.0;
/// Maximum gentle phase-return skew (`±0.05%` = `±0.87 cents`) when gliding `frac -> 0` after
/// disengaging the resampler.
const DRIFT_SNAP_MAX_SKEW: f64 = 0.000_5;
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
/// Maximum short-loss sequence gap (`8` packets = `20 ms`) classified as concealable short loss
/// before treating larger jumps as resync/unmute.
const MAX_PLC_GAP: i32 = 8;
/// Upper bound on consecutive Opus PLC frames synthesized per short-loss burst (`5` frames = `12.5 ms`):
/// stops right before Apple `AudioToolbox` Opus's `loss_count == 5` MDCT noise-fill cliff while
/// matching `libopus` bit-for-bit across `1..=5` lost frames.
const MAX_PLC_FRAMES: usize = 5;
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
    pub red_recovered: u64,
    pub packets_dropped: u64,
    /// Current producer-observed one-way RF queuing excess in microseconds (`0..=100_000`),
    /// updated lock-free by [`AudioJitterFeeder`] and cleared on burst drain / pause re-anchor.
    pub transit_excess_us: u32,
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
    /// Fixed stereo crossfade anchor latched when arming `fade_in_rem` so crossfades are truly
    /// linear across all `FADE_IN_FRAMES` samples rather than recursive IIR (consumer only).
    fade_from_l_bits: AtomicU32,
    fade_from_r_bits: AtomicU32,
    /// Cached raw ring input sample at `read_pos - 1` for race-free 4-point Catmull-Rom cubic
    /// Hermite interpolation without reading behind released `read_pos` (consumer only).
    prev_in_l_bits: AtomicU32,
    prev_in_r_bits: AtomicU32,
    /// Low-pass filtered callback-entry fill in frames (`< 0.0` until initialized; consumer only).
    avail_ewma_bits: AtomicU32,
    /// Hysteresis latch indicating whether clock-drift resampling is currently engaged (consumer only).
    resampling_active: AtomicBool,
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
    red_recovered: AtomicU64,
    packets_dropped: AtomicU64,
    /// Current one-way RF queuing excess (`us`, `0..=100_000`) written exclusively by the
    /// producer (`AudioJitterFeeder`, `Ordering::Relaxed`); never touched by `read_interleaved_rt`.
    transit_excess_us: AtomicU32,
    /// Peak one-way RF queuing excess (`us`) observed since the last [`Self::take_rf_queue_excess_us`]
    /// poll, latched via `fetch_max` on the producer so slower readers (e.g. 60 Hz frame ticks)
    /// do not miss sub-millisecond post-stall burst drains.
    transit_excess_peak_us: AtomicU32,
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
            fade_from_l_bits: AtomicU32::new(0),
            fade_from_r_bits: AtomicU32::new(0),
            prev_in_l_bits: AtomicU32::new(0),
            prev_in_r_bits: AtomicU32::new(0),
            avail_ewma_bits: AtomicU32::new((-1.0f32).to_bits()),
            resampling_active: AtomicBool::new(false),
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
            red_recovered: AtomicU64::new(0),
            packets_dropped: AtomicU64::new(0),
            transit_excess_us: AtomicU32::new(0),
            transit_excess_peak_us: AtomicU32::new(0),
        })
    }

    /// Enable or disable local mute (drains cleanly at 0.0 amplitude without ratcheting target).
    pub fn set_muted(&self, muted: bool) {
        if muted {
            self.transit_excess_us.store(0, Ordering::Relaxed);
            self.transit_excess_peak_us.store(0, Ordering::Relaxed);
            self.muted.store(true, Ordering::Release);
        } else if self.muted.load(Ordering::Acquire) {
            // Re-prime cleanly and clear any stale pre-mute RF queuing telemetry BEFORE clearing
            // `muted` so neither the RT callback nor ABR observes stale state across unmute RTT.
            self.transit_excess_us.store(0, Ordering::Relaxed);
            self.transit_excess_peak_us.store(0, Ordering::Relaxed);
            self.primed.store(false, Ordering::Release);
            self.muted.store(false, Ordering::Release);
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

    /// Producer hint: publish the current one-way RF queuing excess (`us`, clamped to `100_000`)
    /// and latch the inter-poll peak without touching the real-time audio callback path.
    pub fn set_transit_excess_us(&self, excess_us: u32) {
        let clamped = excess_us.min(MAX_TRANSIT_EXCESS_US as u32);
        self.transit_excess_us.store(clamped, Ordering::Relaxed);
        self.transit_excess_peak_us
            .fetch_max(clamped, Ordering::Relaxed);
    }

    /// Producer hint: clear both active and inter-poll peak RF queuing excess (e.g. on pause
    /// re-anchor or large sequence resync).
    pub fn reset_transit_excess_us(&self) {
        self.transit_excess_us.store(0, Ordering::Relaxed);
        self.transit_excess_peak_us.store(0, Ordering::Relaxed);
    }

    /// Consume and return the peak one-way RF queuing excess (`us`) observed since the previous
    /// call (floored at the currently active `transit_excess_us`), resetting the inter-poll peak
    /// latch to `0`. Lock-free (`Relaxed` atomics only; zero RT audio callback impact).
    #[must_use]
    pub fn take_rf_queue_excess_us(&self) -> u32 {
        let peak = self.transit_excess_peak_us.swap(0, Ordering::Relaxed);
        let active = self.transit_excess_us.load(Ordering::Relaxed);
        peak.max(active)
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
            red_recovered: self.red_recovered.load(Ordering::Relaxed),
            packets_dropped: self.packets_dropped.load(Ordering::Relaxed),
            transit_excess_us: self.transit_excess_us.load(Ordering::Relaxed),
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
                let drain = avail.min(out_frames);
                r = r.wrapping_add(drain);
                self.read_pos.store(r, Ordering::Release);
            }
            if avail <= out_frames {
                self.primed.store(false, Ordering::Relaxed);
            }
            self.starved.store(false, Ordering::Relaxed);
            self.starved_frames.store(0, Ordering::Relaxed);
            self.resampling_active.store(false, Ordering::Relaxed);
            self.read_frac_q16.store(0, Ordering::Relaxed);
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
            self.fade_from_l_bits
                .store(last_l.to_bits(), Ordering::Relaxed);
            self.fade_from_r_bits
                .store(last_r.to_bits(), Ordering::Relaxed);
            self.frames_played
                .fetch_add(out_frames as u64, Ordering::Relaxed);
            return;
        }

        let mut fade_from_l = f32::from_bits(self.fade_from_l_bits.load(Ordering::Relaxed));
        let mut fade_from_r = f32::from_bits(self.fade_from_r_bits.load(Ordering::Relaxed));
        let mut fade_rem = self.fade_in_rem.load(Ordering::Relaxed);
        let mut prev_in_l = f32::from_bits(self.prev_in_l_bits.load(Ordering::Relaxed));
        let mut prev_in_r = f32::from_bits(self.prev_in_r_bits.load(Ordering::Relaxed));
        let mut reanchor_ewma = false;

        if !self.primed.load(Ordering::Acquire) {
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
                self.fade_from_l_bits
                    .store(last_l.to_bits(), Ordering::Relaxed);
                self.fade_from_r_bits
                    .store(last_r.to_bits(), Ordering::Relaxed);
                return;
            }
            self.primed.store(true, Ordering::Relaxed);
            self.starved.store(false, Ordering::Relaxed);
            self.starved_frames.store(0, Ordering::Relaxed);
            self.resampling_active.store(false, Ordering::Relaxed);
            self.read_frac_q16.store(0, Ordering::Relaxed);
            // Trim any initial startup/unmute socket backlog directly to `target` BEFORE audio
            // starts fading in so sessions never sit at 20-30 ms waiting seconds for drift skew.
            if avail > target {
                let skip = avail - target;
                r = r.wrapping_add(skip);
                avail = target;
                let prev_slot = (r.wrapping_sub(1) & RING_MASK) * 2;
                // SAFETY: `skip >= 1`, so `r - 1` lies inside `[old_r .. w)` before `read_pos` Release.
                unsafe {
                    prev_in_l = *self.buf[prev_slot].get();
                    prev_in_r = *self.buf[prev_slot + 1].get();
                }
            } else {
                prev_in_l = 0.0;
                prev_in_r = 0.0;
            }
            fade_from_l = last_l;
            fade_from_r = last_r;
            fade_rem = FADE_IN_FRAMES;
            reanchor_ewma = true;
        }

        // While recovering from mid-stream starvation, hold smooth fade-out until at least one
        // full callback (`>= out_frames`, e.g. 2 packets on 128-frame callbacks — NOT full
        // `target`!) is queued so non-burst 1-packet-at-a-time resumes never chug on 120-vs-128
        // frame tails.
        let was_starved_entry = self.starved.load(Ordering::Relaxed);
        if was_starved_entry && avail < out_frames {
            let mid_avail = avail.saturating_sub(out_frames / 2);
            self.queued_sum
                .fetch_add(mid_avail as u64, Ordering::Relaxed);
            self.callback_count.fetch_add(1, Ordering::Relaxed);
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
            self.fade_from_l_bits
                .store(last_l.to_bits(), Ordering::Relaxed);
            self.fade_from_r_bits
                .store(last_r.to_bits(), Ordering::Relaxed);
            self.fade_in_rem.store(FADE_IN_FRAMES, Ordering::Relaxed);
            self.read_frac_q16.store(0, Ordering::Relaxed);
            self.frames_played
                .fetch_add(out_frames as u64, Ordering::Relaxed);
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.clean_callbacks.store(0, Ordering::Relaxed);
            let starved_total = self
                .starved_frames
                .fetch_add(out_frames as u32, Ordering::Relaxed)
                .saturating_add(out_frames as u32);
            if starved_total >= REPRIME_SILENCE_FRAMES {
                self.primed.store(false, Ordering::Relaxed);
                self.starved.store(false, Ordering::Relaxed);
                self.starved_frames.store(0, Ordering::Relaxed);
                self.resampling_active.store(false, Ordering::Relaxed);
            }
            return;
        }
        if was_starved_entry {
            reanchor_ewma = true;
            prev_in_l = 0.0;
            prev_in_r = 0.0;
        }

        // Hard overflow trim (e.g. sleep-wake backlog) with smooth linear fade-in. Margin scales
        // with `target` (at least `45 ms`) so legitimate 25-40 ms Wi-Fi bursts arriving at target
        // drain gently via clock-drift resampling instead of chopping audio.
        let trim_margin = target.max(OVERFLOW_TRIM_MARGIN_FRAMES);
        let trim_threshold = (target + trim_margin).min(RING_CAPACITY_FRAMES - 1024);
        if avail > trim_threshold {
            let skip = avail.saturating_sub(target);
            r = r.wrapping_add(skip);
            avail = w.wrapping_sub(r);
            if skip > 0 {
                let prev_slot = (r.wrapping_sub(1) & RING_MASK) * 2;
                // SAFETY: `skip >= 1`, so `r - 1` lies inside `[old_r .. w)` before `read_pos` Release.
                unsafe {
                    prev_in_l = *self.buf[prev_slot].get();
                    prev_in_r = *self.buf[prev_slot + 1].get();
                }
            }
            self.overflow_trims.fetch_add(1, Ordering::Relaxed);
            self.resampling_active.store(false, Ordering::Relaxed);
            fade_from_l = last_l;
            fade_from_r = last_r;
            fade_rem = FADE_IN_FRAMES;
            reanchor_ewma = true;
        }

        // True midpoint ring depth across this callback (`avail` at entry -> `avail - out_frames` at exit).
        let mid_avail = avail.saturating_sub(out_frames / 2);
        self.queued_sum
            .fetch_add(mid_avail as u64, Ordering::Relaxed);
        self.callback_count.fetch_add(1, Ordering::Relaxed);

        // Low-pass filter callback-entry fill (`tau ≈ 341 ms`) with engage/disengage hysteresis
        // (`96 f` / `24 f`) so neither the 25 Hz 120-vs-128 sawtooth nor adapted 25 ms Wi-Fi
        // cushion drains disturb bit-exact 1:1 passthrough. When resampling IS needed, cap skew
        // at `±0.2%` (`±3.46 cents`) and interpolate with 4-point Catmull-Rom cubic Hermite.
        let prev_ewma = f32::from_bits(self.avail_ewma_bits.load(Ordering::Relaxed));
        let avail_ewma = if reanchor_ewma || prev_ewma < 0.0 {
            avail as f64
        } else {
            f64::from(prev_ewma) + ((avail as f64) - f64::from(prev_ewma)) / AVAIL_EWMA_DIVISOR
        };
        self.avail_ewma_bits
            .store((avail_ewma as f32).to_bits(), Ordering::Relaxed);

        let ewma_err = avail_ewma - (target as f64);
        let mut active = self.resampling_active.load(Ordering::Relaxed);
        if active {
            if ewma_err.abs() < DRIFT_DISENGAGE_FRAMES {
                active = false;
                self.resampling_active.store(false, Ordering::Relaxed);
            }
        } else if ewma_err.abs() > DRIFT_ENGAGE_FRAMES {
            active = true;
            self.resampling_active.store(true, Ordering::Relaxed);
        }

        let mut frac = f64::from(self.read_frac_q16.load(Ordering::Relaxed)) / 65536.0;
        let out_f = out_frames as f64;
        let step = if active {
            1.0 + (ewma_err * 0.000_015).clamp(-MAX_DRIFT_SKEW, MAX_DRIFT_SKEW)
        } else if frac < 1e-4 {
            1.0
        } else if frac < 0.5 {
            // Walk smoothly down to `0.0` at <= ±0.05% (±0.87 cents) without overshooting zero.
            1.0 - (frac / out_f).min(DRIFT_SNAP_MAX_SKEW)
        } else {
            // Walk smoothly up to `1.0` at <= ±0.05% (±0.87 cents) without overshooting `1.0`.
            1.0 + ((1.0 - frac) / out_f).min(DRIFT_SNAP_MAX_SKEW)
        };

        let mut had_underrun = false;
        let mut played_any = false;

        for i in 0..out_frames {
            let cur_avail = w.wrapping_sub(r);
            // Exact 1:1 passthrough (`frac < 1e-4`) only reads `idx0`, so a single final frame
            // (`cur_avail == 1`) plays cleanly without triggering a false underrun. Once an
            // underrun begins inside a callback, stay in smooth fade-out for the remainder.
            let can_read = !had_underrun && (cur_avail >= 2 || (cur_avail == 1 && frac < 1e-4));
            if can_read {
                played_any = true;
                let idx0 = (r & RING_MASK) * 2;
                let (mut l, mut rr) = if frac < 1e-4 {
                    // Exact 1:1 passthrough — bit-exact, zero treble roll-off!
                    // SAFETY: `can_read` guarantees `cur_avail >= 1`, so `r` was published before `w`.
                    unsafe { (*self.buf[idx0].get(), *self.buf[idx0 + 1].get()) }
                } else if cur_avail >= 3 {
                    let idx1 = (r.wrapping_add(1) & RING_MASK) * 2;
                    let idx2 = (r.wrapping_add(2) & RING_MASK) * 2;
                    // SAFETY: `cur_avail >= 3` guarantees `r`, `r + 1`, and `r + 2` are all
                    // published before `w`; `prev_in_*` is consumer-cached (`r - 1`).
                    let (l0, r0, l1, r1, l2, r2) = unsafe {
                        (
                            *self.buf[idx0].get(),
                            *self.buf[idx0 + 1].get(),
                            *self.buf[idx1].get(),
                            *self.buf[idx1 + 1].get(),
                            *self.buf[idx2].get(),
                            *self.buf[idx2 + 1].get(),
                        )
                    };
                    let t = frac as f32;
                    (
                        catmull_rom(prev_in_l, l0, l1, l2, t),
                        catmull_rom(prev_in_r, r0, r1, r2, t),
                    )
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
                    // True linear crossfade from the fixed `fade_from` anchor into the new signal.
                    l = fade_from_l * (1.0 - gain) + l * gain;
                    rr = fade_from_r * (1.0 - gain) + rr * gain;
                    fade_rem -= 1;
                }
                last_l = l;
                last_r = rr;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;

                frac += step;
                let adv = frac.floor() as usize;
                let mut step_adv = 0usize;
                if adv > 0 {
                    step_adv = adv.min(cur_avail);
                    let prev_slot = (r.wrapping_add(step_adv - 1) & RING_MASK) * 2;
                    // SAFETY: `step_adv` is in `1..=cur_avail`, so `r + step_adv - 1 < w`.
                    unsafe {
                        prev_in_l = *self.buf[prev_slot].get();
                        prev_in_r = *self.buf[prev_slot + 1].get();
                    }
                    r = r.wrapping_add(step_adv);
                    frac = (frac - step_adv as f64).clamp(0.0, 0.999_98);
                }
                if !active {
                    if frac < 1e-4 {
                        frac = 0.0;
                    } else if frac > 1.0 - 1e-4 && cur_avail > step_adv {
                        let snap_slot = (r & RING_MASK) * 2;
                        // SAFETY: `cur_avail > step_adv` guarantees the updated `r` is still `< w`.
                        unsafe {
                            prev_in_l = *self.buf[snap_slot].get();
                            prev_in_r = *self.buf[snap_slot + 1].get();
                        }
                        r = r.wrapping_add(1);
                        frac = 0.0;
                    }
                }
            } else {
                // Smooth fade-to-zero on underrun (no click/pop!) and arm linear crossfade anchor
                // so resuming once `>= out_frames` arrives never clicks.
                had_underrun = true;
                fade_rem = FADE_IN_FRAMES;
                last_l *= 0.94;
                last_r *= 0.94;
                if last_l.abs() < 1e-6 {
                    last_l = 0.0;
                }
                if last_r.abs() < 1e-6 {
                    last_r = 0.0;
                }
                fade_from_l = last_l;
                fade_from_r = last_r;
                out_interleaved[i * 2] = last_l;
                out_interleaved[i * 2 + 1] = last_r;
            }
        }

        // Reset fractional phase whenever `!can_read` was hit (even if `cur_avail == 1` with
        // nonzero `frac`) so a single trailing frame is never stranded across starvation.
        if had_underrun {
            frac = 0.0;
        }

        self.read_pos.store(r, Ordering::Release);
        self.read_frac_q16.store(
            (frac.clamp(0.0, 0.999_98) * 65536.0) as u32,
            Ordering::Relaxed,
        );
        self.last_l_bits.store(last_l.to_bits(), Ordering::Relaxed);
        self.last_r_bits.store(last_r.to_bits(), Ordering::Relaxed);
        self.fade_from_l_bits
            .store(fade_from_l.to_bits(), Ordering::Relaxed);
        self.fade_from_r_bits
            .store(fade_from_r.to_bits(), Ordering::Relaxed);
        self.prev_in_l_bits
            .store(prev_in_l.to_bits(), Ordering::Relaxed);
        self.prev_in_r_bits
            .store(prev_in_r.to_bits(), Ordering::Relaxed);
        self.fade_in_rem.store(fade_rem, Ordering::Relaxed);
        self.frames_played
            .fetch_add(out_frames as u64, Ordering::Relaxed);

        if had_underrun {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.clean_callbacks.store(0, Ordering::Relaxed);
            // Ratchet target once per starvation episode (+5 ms) rather than on every empty
            // callback, and stay `primed` across brief mid-stream stalls so arriving audio
            // resumes promptly without re-prime silence lockout or burst discard.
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
                    self.resampling_active.store(false, Ordering::Relaxed);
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

    pub(crate) fn record_red_recovered(&self) {
        self.red_recovered.fetch_add(1, Ordering::Relaxed);
    }
}

/// 4-point Catmull-Rom cubic Hermite interpolation at `t in [0, 1]` between `y0` and `y1`.
#[inline]
fn catmull_rom(ym1: f32, y0: f32, y1: f32, y2: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * y0)
        + (-ym1 + y1) * t
        + (2.0 * ym1 - 5.0 * y0 + 4.0 * y1 - y2) * t2
        + (-ym1 + 3.0 * y0 - 3.0 * y1 + y2) * t3)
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
    /// concealing any short sequence gap (`1..=8`, bounded at `5` PLC frames / `12.5 ms`)
    /// immediately via Opus PLC, and pushing decoded stereo PCM into the lock-free playout ring.
    pub fn on_opus_packet(&mut self, seq: u32, payload: &[u8]) {
        self.on_opus_packet_with_red_at(seq, payload, &[], Instant::now());
    }

    /// Deterministic timestamped variant (also used by simulated-time tests).
    pub fn on_opus_packet_at(&mut self, seq: u32, payload: &[u8], now: Instant) {
        self.on_opus_packet_with_red_at(seq, payload, &[], now);
    }

    /// Feed one incoming `DeskRtDatagram::AudioOpusRed` packet with up to `3` piggybacked prior
    /// Opus frames ordered newest-first (`[seq-1, seq-2, ..., seq-k]`). On clean arrivals
    /// (`delta == 0`) redundant frames are ignored at zero latency and zero extra decode CPU; on
    /// short gaps (`1..=8`) missing frames covered by `redundant` are decoded losslessly instead
    /// of invoking Opus PLC.
    pub fn on_opus_packet_with_red(&mut self, seq: u32, payload: &[u8], redundant: &[&[u8]]) {
        self.on_opus_packet_with_red_at(seq, payload, redundant, Instant::now());
    }

    /// Deterministic timestamped variant of [`Self::on_opus_packet_with_red`] (also used by
    /// simulated-time tests).
    pub fn on_opus_packet_with_red_at(
        &mut self,
        seq: u32,
        payload: &[u8],
        redundant: &[&[u8]],
        now: Instant,
    ) {
        if payload.is_empty() || payload.len() > AUDIO_MAX_PACKET_BYTES {
            return;
        }
        self.rx_count += 1;
        let Some(expected) = self.next_seq else {
            self.transit_excess_us = 0.0;
            self.playout.reset_transit_excess_us();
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
            self.playout.reset_transit_excess_us();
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
                    self.playout.reset_transit_excess_us();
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
                    self.playout
                        .set_transit_excess_us(self.transit_excess_us.round() as u32);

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

        // Short loss (`1..=8` packets = up to 20 ms): walk missing sequence numbers oldest-to-newest.
        // Any missing frame present in `redundant` (`back = seq - m`, `1`-indexed) is decoded
        // losslessly (restoring exact MDCT state with 0 PLC); uncovered gaps fall back to bounded
        // Opus PLC (capped at `MAX_PLC_FRAMES = 5` consecutive calls so macOS AudioToolbox's
        // `loss_count == 5` MDCT noise-fill cliff is never hit).
        let missing = delta as u32;
        let mut consecutive_plc = 0usize;
        for step in 0..missing {
            let m = expected.wrapping_add(step);
            let back = seq.wrapping_sub(m) as usize;
            let recovered = if back >= 1 && back <= redundant.len() {
                self.try_decode_and_push(redundant[back - 1])
            } else {
                false
            };
            if recovered {
                self.playout.record_red_recovered();
                consecutive_plc = 0;
            } else if consecutive_plc < MAX_PLC_FRAMES {
                self.conceal_and_push();
                consecutive_plc += 1;
            }
        }
        self.decode_and_push(payload);
        self.next_seq = Some(seq.wrapping_add(1));
    }

    fn try_decode_and_push(&mut self, payload: &[u8]) -> bool {
        if payload.is_empty() || payload.len() > AUDIO_MAX_PACKET_BYTES {
            return false;
        }
        if let Ok(frames) = self.decoder.decode_frame(payload, &mut self.pcm_scratch) {
            if frames > 0 {
                self.playout
                    .push_interleaved(&self.pcm_scratch[..frames * 2]);
                return true;
            }
        }
        false
    }

    fn decode_and_push(&mut self, payload: &[u8]) {
        let _ = self.try_decode_and_push(payload);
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
        // Track whether resampling ever engages once Stall #1 has fully refilled (t >= 12 s,
        // spanning Stalls #2, #3, #4): the LPF + 96-frame hysteresis must hold 0% interpolation!
        let mut adapted_interp_callbacks: u64 = 0;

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
                if seq >= 4_800
                    && (playout.read_frac_q16.load(Ordering::Relaxed) != 0
                        || playout.resampling_active.load(Ordering::Relaxed))
                {
                    adapted_interp_callbacks += 1;
                }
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
        assert_eq!(
            adapted_interp_callbacks, 0,
            "adapted 25 ms Wi-Fi stall ride-through excited resampler on {adapted_interp_callbacks} callbacks"
        );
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
        let mut interp_callbacks_after_warmup: u64 = 0;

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
                if seq > 60
                    && (playout.read_frac_q16.load(Ordering::Relaxed) != 0
                        || playout.resampling_active.load(Ordering::Relaxed))
                {
                    interp_callbacks_after_warmup += 1;
                }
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
        assert_eq!(
            interp_callbacks_after_warmup, 0,
            "clean LAN 120->128 beat excited resampler on {interp_callbacks_after_warmup} callbacks (must be 0% interp!)"
        );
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
        let queued_before_single = buf.stats().queued_frames;

        // Push 1 single 2.5 ms packet (120 frames < out_frames = 128): must hold fade-out for
        // that ~2.5 ms rather than playing 120 frames and chugging on samples 120..127.
        buf.push_interleaved(&block);
        buf.read_interleaved_rt(&mut out);
        assert_eq!(
            buf.stats().queued_frames,
            queued_before_single + AUDIO_FRAME_SAMPLES,
            "partial <out_frames packet during starvation must wait for 2nd packet to avoid chugging"
        );
        let mut prev = out[127 * 2];

        // Push the 2nd 2.5 ms packet (240 frames >= 128, still 5x below 1200-frame target!):
        // must crossfade into real audio immediately (NO re-prime silence lockout!) and sustain
        // a 1-packet-at-a-time stream (120 f / 2.5 ms vs 128 f / 2.667 ms) with ZERO chugging!
        buf.push_interleaved(&block);
        let underruns_before_resume = buf.stats().underruns;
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
            "mid-stream starvation locked out in re-prime silence instead of resuming at 240 f (peak={peak:.4})"
        );
        assert!(
            max_step < 0.06,
            "immediate mid-stream resume produced click step {max_step:.4}"
        );
        // Continue 20 callbacks of 1-packet-at-a-time arrival (exact 48 kHz 120f vs 128f cadence):
        // must incur ZERO additional underruns (no 375 Hz chugging buzz!).
        let mut pkt_s = 240u64;
        let mut cb_s = 128u64;
        for _ in 0..20 {
            cb_s += 128;
            while pkt_s < cb_s {
                buf.push_interleaved(&block);
                pkt_s += AUDIO_FRAME_SAMPLES as u64;
            }
            buf.read_interleaved_rt(&mut out);
            for f in 0..128 {
                let s = out[f * 2];
                max_step = max_step.max((s - prev).abs());
                prev = s;
            }
        }
        assert_eq!(
            buf.stats().underruns,
            underruns_before_resume,
            "non-burst 1-packet-at-a-time resume chugged with extra underruns"
        );
        assert!(
            max_step < 0.06,
            "non-burst resume produced click step {max_step:.4}"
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

    /// Requirement 6(d) + ear-audit #2: A 6-packet (`delta == 6`, 15 ms) and 8-packet
    /// (`delta == 8`, 20 ms) loss burst must invoke Opus PLC instead of dropping silently, capped
    /// at `MAX_PLC_FRAMES = 5` (`12.5 ms`) to stay clear of Apple AudioToolbox's `loss_count == 5`
    /// MDCT noise-fill cliff, while larger jumps (`delta > 8`) resync cleanly without PLC flood.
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
        // (seq 100..110), let it stabilize until t = 6.0 s (seq 2400), then test:
        // - 6-packet loss burst (seq 2400..2406 -> delta == 6 -> 5 PLC frames)
        // - 8-packet loss burst (seq 2800..2808 -> delta == 8 -> 5 PLC frames, <= 5 cap!)
        // - 9-packet loss jump  (seq 3200..3209 -> delta == 9 > MAX_PLC_GAP -> 0 PLC frames)
        const TOTAL_PKTS: u32 = 3_400;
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
        let mut plc_after_delta6: Option<u64> = None;
        let mut plc_after_delta8: Option<u64> = None;

        while seq < TOTAL_PKTS {
            let next_pkt_us = arrival_times_us[seq as usize];
            let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
            if next_pkt_us <= next_cb_us {
                let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
                if seq == 2_350 {
                    underruns_before_loss = Some(playout.stats().underruns);
                }
                let dropped_d6 = (2_400..2_406).contains(&seq);
                let dropped_d8 = (2_800..2_808).contains(&seq);
                let dropped_d9 = (3_200..3_209).contains(&seq);
                if !dropped_d6 && !dropped_d8 && !dropped_d9 {
                    feeder.on_opus_packet_at(
                        seq,
                        &pkt[..n],
                        t0 + Duration::from_micros(next_pkt_us),
                    );
                }
                if seq == 2_410 {
                    plc_after_delta6 = Some(playout.stats().plc_frames);
                } else if seq == 2_812 {
                    plc_after_delta8 = Some(playout.stats().plc_frames);
                }
                seq += 1;
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if (2_350..2_750).contains(&seq) {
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
            plc_after_delta6,
            Some(MAX_PLC_FRAMES as u64),
            "delta==6 must invoke PLC capped at MAX_PLC_FRAMES={MAX_PLC_FRAMES}"
        );
        assert_eq!(
            plc_after_delta8,
            Some((MAX_PLC_FRAMES * 2) as u64),
            "delta==8 must synthesize <= {MAX_PLC_FRAMES} PLC frames (avoiding macOS PLC #6 cliff)"
        );
        assert_eq!(
            st.plc_frames,
            (MAX_PLC_FRAMES * 2) as u64,
            "delta==9 (> MAX_PLC_GAP) must resync with 0 additional PLC frames: stats={st:?}"
        );
        assert_eq!(
            st.underruns, u_before,
            "adapted Wi-Fi ring should ride through 6- and 8-packet PLC bursts with 0 new underruns: stats={st:?}"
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

    /// Counterfactual tests for all 4 `ear-audit` (#19 / #22) DSP refinements:
    /// (a) Opposite-phase `+0.9 -> -0.9` hard overflow trim uses true fixed-anchor linear
    ///     crossfade (`max_step <= 0.035`, vs old recursive-IIR `0.1427`);
    /// (b) Mute -> unmute across realistic 25 ms remote-host RTT causes 0 fake underruns and
    ///     0 target ratchet (D-lat-4);
    /// (c) Hitting `!can_read` with `cur_avail == 1` and nonzero `frac` resets `frac = 0.0`
    ///     instead of stranding the frame;
    /// (d) 4-point Catmull-Rom cubic Hermite preserves 10 kHz treble (`>= 0.94` vs 2-point
    ///     linear's `0.79`) both standalone and inside active `read_interleaved_rt` resampling.
    #[test]
    fn dsp_audit_fixes_linear_crossfade_mute_rtt_stranded_frame_and_catmull_rom() {
        let mut out = vec![0.0f32; 128 * 2];

        // (a) Opposite-phase +0.9 -> -0.9 overflow trim: true 64-frame linear crossfade has
        // constant step 1.8 / 64 = 0.028125 (<= 0.035; old recursive IIR hit 0.1427!).
        let xfade_buf = AudioPlayoutBuffer::new();
        let pos_block = vec![0.9f32; AUDIO_FRAME_FLOATS];
        let neg_block = vec![-0.9f32; AUDIO_FRAME_FLOATS];
        for _ in 0..4 {
            xfade_buf.push_interleaved(&pos_block);
        }
        // Play past the initial 64-frame startup fade so output settles solidly at +0.9.
        xfade_buf.read_interleaved_rt(&mut out);
        assert!((out[127 * 2] - 0.9).abs() < 1e-4);
        let mut prev = out[127 * 2];

        // Push a large -0.9 backlog exceeding `trim_threshold` so hard overflow trim fires.
        for _ in 0..25 {
            xfade_buf.push_interleaved(&neg_block);
        }
        xfade_buf.read_interleaved_rt(&mut out);
        assert_eq!(xfade_buf.stats().overflow_trims, 1);
        let mut max_step = 0.0f32;
        for f in 0..128 {
            let s = out[f * 2];
            max_step = max_step.max((s - prev).abs());
            prev = s;
        }
        assert!(
            max_step <= 0.035,
            "opposite-phase +0.9->-0.9 crossfade step {max_step:.4} exceeded linear 0.035 bound (recursive IIR regression?)"
        );
        assert!((out[127 * 2] - (-0.9)).abs() < 1e-4);

        // (b) Mute -> unmute RTT: 10 empty callbacks (~26.7 ms RTT) after `set_muted(false)` must
        // record 0 underruns and 0 target ratchet, then re-prime cleanly on arriving packets.
        let mute_buf = AudioPlayoutBuffer::new();
        let sig_block = vec![0.5f32; AUDIO_FRAME_FLOATS];
        for _ in 0..4 {
            mute_buf.push_interleaved(&sig_block);
        }
        mute_buf.read_interleaved_rt(&mut out);
        let target_before = mute_buf.stats().target_frames;
        mute_buf.set_muted(true);
        for _ in 0..8 {
            mute_buf.read_interleaved_rt(&mut out);
        }
        mute_buf.set_muted(false);
        // Simulate ~26.7 ms remote-host unmute RTT before Opus packets resume arriving.
        for _ in 0..10 {
            mute_buf.read_interleaved_rt(&mut out);
        }
        assert_eq!(
            mute_buf.stats().underruns,
            0,
            "unmute RTT caused fake underruns: {:?}",
            mute_buf.stats()
        );
        assert_eq!(
            mute_buf.stats().target_frames,
            target_before,
            "unmute RTT ratcheted target_frames (violates D-lat-4)"
        );
        // Resume packets arriving -> re-primes cleanly without clicks.
        prev = out[127 * 2];
        for _ in 0..4 {
            mute_buf.push_interleaved(&sig_block);
        }
        mute_buf.read_interleaved_rt(&mut out);
        let mut resume_peak = 0.0f32;
        let mut resume_step = 0.0f32;
        for f in 0..128 {
            let s = out[f * 2];
            resume_peak = resume_peak.max(s.abs());
            resume_step = resume_step.max((s - prev).abs());
            prev = s;
        }
        assert!(resume_peak > 0.3, "unmute failed to resume audio");
        assert!(
            resume_step < 0.06,
            "unmute resume click step {resume_step:.4}"
        );

        // (c) Stranded 1-frame + nonzero `frac` reset on `!can_read`:
        let strand = AudioPlayoutBuffer::new();
        let exact_n = MAX_TARGET_FILL_FRAMES as usize;
        strand.push_interleaved(&vec![0.3f32; exact_n * 2]);
        strand.read_interleaved_rt(&mut vec![0.0f32; exact_n * 2]);
        // Push 1 frame and inject nonzero `frac = 0.5` so `!can_read` triggers with `cur_avail == 1`.
        strand.push_interleaved(&[0.5f32, 0.5f32]);
        strand.read_frac_q16.store(32_768, Ordering::Relaxed);
        assert_eq!(strand.stats().queued_frames, 1);
        strand.read_interleaved_rt(&mut out);
        assert_eq!(
            strand.read_frac_q16.load(Ordering::Relaxed),
            0,
            "frac must reset to 0.0 on !can_read even when cur_avail == 1"
        );
        // Once 2 packets arrive, playback resumes cleanly with that frame included (not stranded).
        strand.push_interleaved(&sig_block);
        strand.push_interleaved(&sig_block);
        let u_before_unstrand = strand.stats().underruns;
        strand.read_interleaved_rt(&mut out);
        assert_eq!(strand.stats().underruns, u_before_unstrand);

        // (d) 4-point Catmull-Rom cubic Hermite 10 kHz treble preservation:
        // At 10 kHz / 48 kHz and t = 0.5, 2-point linear attenuates by cos(pi*10/48) = 0.793 (-2.0 dB),
        // whereas Catmull-Rom achieves ~0.955 (-0.4 dB).
        let omega = 2.0 * std::f32::consts::PI * 10_000.0 / (AUDIO_SAMPLE_RATE as f32);
        let sample_at = |x: f32| (omega * x).sin();
        let y_cr = catmull_rom(
            sample_at(-1.0),
            sample_at(0.0),
            sample_at(1.0),
            sample_at(2.0),
            0.5,
        );
        let y_exact = sample_at(0.5);
        let ratio = (y_cr / y_exact).abs();
        assert!(
            ratio > 0.94,
            "Catmull-Rom 10 kHz response ratio {ratio:.4} too low (expected >0.94 vs linear 0.793)"
        );

        // Also exercise live Catmull-Rom resampling inside `read_interleaved_rt` on a 10 kHz sine:
        let cr_buf = AudioPlayoutBuffer::new();
        let total_in = 1600usize;
        let mut sine_in = vec![0.0f32; total_in * 2];
        for i in 0..total_in {
            let s = (omega * (i as f32)).sin();
            sine_in[i * 2] = s;
            sine_in[i * 2 + 1] = s;
        }
        // Prime cleanly with first 336 frames, then raise target by +600 frames to engage active
        // `-0.2%` resampling (`step = 0.998`), and verify peak amplitude around `t ≈ 0.5` stays >= 0.94!
        cr_buf.push_interleaved(&sine_in[..336 * 2]);
        cr_buf.read_interleaved_rt(&mut out);
        cr_buf.set_jitter_floor_frames(1200);
        cr_buf.push_interleaved(&sine_in[336 * 2..]);
        let mut min_cb_peak = f32::MAX;
        let mut saw_active_frac = false;
        for _ in 0..8 {
            cr_buf.read_interleaved_rt(&mut out);
            let f_q16 = cr_buf.read_frac_q16.load(Ordering::Relaxed);
            if cr_buf.resampling_active.load(Ordering::Relaxed)
                && (16_384..=49_152).contains(&f_q16)
            {
                saw_active_frac = true;
                let pk = out
                    .iter()
                    .step_by(2)
                    .map(|x| x.abs())
                    .fold(0.0f32, f32::max);
                min_cb_peak = min_cb_peak.min(pk);
            }
        }
        assert!(
            saw_active_frac,
            "live Catmull-Rom test did not reach mid-sample active resampling phase"
        );
        assert!(
            min_cb_peak >= 0.93,
            "active 10 kHz resampling peak dropped to {min_cb_peak:.4} (expected >= 0.93 with Catmull-Rom)"
        );
    }

    /// Counterfactual Phase 2.5 test: with `K = 2` piggybacked redundancy, both 1-packet drops
    /// (at clean-LAN 7 ms baseline) and 2-packet burst drops (at 10 ms cushion) recover losslessly
    /// with `plc_frames == 0`, exact `red_recovered` counts, `underruns == 0`, and smooth 440 Hz
    /// waveform continuity (`max_step < 0.05`) — plus wraparound across `u32::MAX -> 0`.
    #[test]
    fn opus_red_recovers_one_and_two_packet_drops_losslessly_with_zero_plc() {
        // Pre-encode 1,400 contiguous 2.5 ms frames (3.5 s) of a 440 Hz stereo sine wave.
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt_buf = vec![0u8; 256];
        let mut sample_idx = 0usize;
        let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(1_400);
        for _ in 0..1_400 {
            let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt_buf);
            encoded.push(pkt_buf[..n].to_vec());
        }

        // Helper driving simulated time with `K = 2` redundant slices `[seq-1, seq-2]`.
        // `warmup_jitter_us` optionally injects a realistic sub-buffer Wi-Fi arrival jitter bump
        // early in the run so `AudioJitterFeeder` naturally adapts and refills to a ~11 ms Wi-Fi
        // floor before a 2-packet burst (whose 7.5 ms inter-arrival gap physically exceeds the
        // 7.0 ms clean-LAN baseline buffer).
        let run_case = |drop_range: std::ops::Range<u32>,
                        record_window: std::ops::Range<u32>,
                        warmup_jitter_us: u64,
                        use_red: bool|
         -> (AudioPlayoutStats, f32, Vec<f32>) {
            let playout = AudioPlayoutBuffer::new();
            let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
            let t0 = Instant::now();
            let mut out_cb = vec![0.0f32; 128 * 2];
            let mut next_cb_sample: u64 = 128;
            let mut seq: u32 = 0;
            let mut prev_l: f32 = 0.0;
            let mut max_step_after_warmup: f32 = 0.0;
            let mut recorded_left = Vec::new();

            while (seq as usize) < encoded.len() {
                let nominal_us = u64::from(seq) * AUDIO_FRAME_US;
                // A single early Wi-Fi arrival stall at seq 40..42 (released at
                // `40 * 2.5 ms + warmup_jitter_us`) adapts the jitter floor cleanly with 0 underruns.
                let pkt_us = if warmup_jitter_us > 0 && (40..43).contains(&seq) {
                    (40 * AUDIO_FRAME_US + warmup_jitter_us).max(nominal_us)
                } else {
                    nominal_us
                };
                let cb_us = next_cb_sample * 1_000_000 / u64::from(AUDIO_SAMPLE_RATE);
                if pkt_us <= cb_us {
                    let now = t0 + Duration::from_micros(pkt_us);
                    if !drop_range.contains(&seq) {
                        let s = seq as usize;
                        if use_red {
                            let mut red_buf: [&[u8]; 2] = [&[], &[]];
                            let mut red_len = 0;
                            if s >= 1 {
                                red_buf[red_len] = &encoded[s - 1];
                                red_len += 1;
                            }
                            if s >= 2 {
                                red_buf[red_len] = &encoded[s - 2];
                                red_len += 1;
                            }
                            feeder.on_opus_packet_with_red_at(
                                seq,
                                &encoded[s],
                                &red_buf[..red_len],
                                now,
                            );
                        } else {
                            feeder.on_opus_packet_at(seq, &encoded[s], now);
                        }
                    }
                    seq += 1;
                } else {
                    playout.read_interleaved_rt(&mut out_cb);
                    for f in 0..128 {
                        let l = out_cb[f * 2];
                        if seq > 60 {
                            max_step_after_warmup = max_step_after_warmup.max((l - prev_l).abs());
                        }
                        if record_window.contains(&seq) {
                            recorded_left.push(l);
                        }
                        prev_l = l;
                    }
                    next_cb_sample += 128;
                }
            }
            (playout.stats(), max_step_after_warmup, recorded_left)
        };

        // 1-packet drop at clean-LAN 7 ms baseline: 0 PLC, 1 RED recovery, 0 underruns, < 0.05 step.
        let (st_1pkt, step_1pkt, _) = run_case(300..301, 290..320, 0, true);
        assert_eq!(
            st_1pkt.plc_frames, 0,
            "1-pkt drop with K=2 used PLC: {st_1pkt:?}"
        );
        assert_eq!(
            st_1pkt.red_recovered, 1,
            "expected 1 RED recovery: {st_1pkt:?}"
        );
        assert_eq!(
            st_1pkt.underruns, 0,
            "1-pkt drop caused underrun: {st_1pkt:?}"
        );
        assert!(
            step_1pkt < 0.05,
            "1-pkt RED recovery waveform step {step_1pkt:.4} exceeded 0.05"
        );

        // 2-packet drop on a light-jitter Wi-Fi link (natural ~9.2 ms floor refilled by t = 3.0 s):
        // 0 PLC, 2 RED recoveries, 0 underruns, < 0.05 step, and decoded PCM matches 0-loss!
        let (st_ref, _, pcm_ref) = run_case(0..0, 1_190..1_220, 3_500, true);
        assert_eq!(st_ref.red_recovered, 0);
        assert_eq!(st_ref.underruns, 0);
        let (st_2pkt, step_2pkt, pcm_2pkt) = run_case(1_200..1_202, 1_190..1_220, 3_500, true);
        assert_eq!(
            st_2pkt.plc_frames, 0,
            "2-pkt drop with K=2 used PLC: {st_2pkt:?}"
        );
        assert_eq!(
            st_2pkt.red_recovered, 2,
            "expected 2 RED recoveries: {st_2pkt:?}"
        );
        assert_eq!(
            st_2pkt.underruns, 0,
            "2-pkt drop caused underrun: {st_2pkt:?}"
        );
        assert!(
            step_2pkt < 0.05,
            "2-pkt RED recovery waveform step {step_2pkt:.4} exceeded 0.05"
        );
        // Exact Opus packet sequence was decoded -> waveform matches 0-loss reference bit-for-bit!
        assert_eq!(pcm_2pkt.len(), pcm_ref.len());
        let max_pcm_diff = pcm_2pkt
            .iter()
            .zip(pcm_ref.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_pcm_diff < 1e-5,
            "2-pkt RED recovery diverged from 0-loss reference by {max_pcm_diff}"
        );

        // Counterfactual: same 2-packet drop WITHOUT RED triggers 2 PLC frames and 0 RED.
        let (st_no_red, _, _) = run_case(1_200..1_202, 1_190..1_220, 3_500, false);
        assert_eq!(st_no_red.plc_frames, 2);
        assert_eq!(st_no_red.red_recovered, 0);

        // Sequence wraparound across `u32::MAX -> 0` with a 2-packet drop (`u32::MAX`, `0`).
        let wrap_playout = AudioPlayoutBuffer::new();
        let mut wrap_feeder = AudioJitterFeeder::new(Arc::clone(&wrap_playout)).expect("wrap");
        let t0 = Instant::now();
        let base = u32::MAX.wrapping_sub(2);
        wrap_feeder.on_opus_packet_with_red_at(base, &encoded[0], &[], t0);
        wrap_feeder.on_opus_packet_with_red_at(
            base.wrapping_add(1),
            &encoded[1],
            &[&encoded[0]],
            t0 + Duration::from_micros(AUDIO_FRAME_US),
        );
        // Drop `base + 2` (`u32::MAX`) and `base + 3` (`0`); deliver `base + 4` (`1`) with `[0, u32::MAX]`.
        wrap_feeder.on_opus_packet_with_red_at(
            base.wrapping_add(4),
            &encoded[4],
            &[&encoded[3], &encoded[2]],
            t0 + Duration::from_micros(4 * AUDIO_FRAME_US),
        );
        let wst = wrap_playout.stats();
        assert_eq!(wst.plc_frames, 0, "wraparound 2-pkt drop used PLC: {wst:?}");
        assert_eq!(
            wst.red_recovered, 2,
            "wraparound 2-pkt drop failed to recover both frames: {wst:?}"
        );
        assert_eq!(wst.frames_pushed, (5 * AUDIO_FRAME_SAMPLES) as u64);
    }

    /// Counterfactual Phase 2.5 test: a 6-packet drop burst with `K = 2` recovers the last 2
    /// missing frames losslessly (`red_recovered == 2`) and synthesizes only 4 PLC frames
    /// (`<= 4`, strictly below Apple AudioToolbox's PLC `#6` cliff), while an 8-packet burst
    /// stays capped at 5 PLC + 2 RED and a 9-packet jump resyncs cleanly.
    #[test]
    fn opus_red_six_packet_burst_recovers_last_two_and_stays_below_plc_cliff() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");

        let t0 = Instant::now();
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut out_cb = vec![0.0f32; 128 * 2];

        const TOTAL_PKTS: u32 = 3_400;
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
        let mut max_step_around_burst: f32 = 0.0;
        let mut prev_pkt_1: Vec<u8> = Vec::new();
        let mut prev_pkt_2: Vec<u8> = Vec::new();
        let mut underruns_before_loss: Option<u64> = None;
        let mut stats_after_d6: Option<AudioPlayoutStats> = None;
        let mut stats_after_d8: Option<AudioPlayoutStats> = None;

        while seq < TOTAL_PKTS {
            let next_pkt_us = arrival_times_us[seq as usize];
            let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
            if next_pkt_us <= next_cb_us {
                let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
                let cur = pkt[..n].to_vec();
                if seq == 2_350 {
                    underruns_before_loss = Some(playout.stats().underruns);
                }
                let dropped_d6 = (2_400..2_406).contains(&seq);
                let dropped_d8 = (2_800..2_808).contains(&seq);
                let dropped_d9 = (3_200..3_209).contains(&seq);
                if !dropped_d6 && !dropped_d8 && !dropped_d9 {
                    let mut red_buf: [&[u8]; 2] = [&[], &[]];
                    let mut red_len = 0;
                    if !prev_pkt_1.is_empty() {
                        red_buf[red_len] = &prev_pkt_1;
                        red_len += 1;
                    }
                    if !prev_pkt_2.is_empty() {
                        red_buf[red_len] = &prev_pkt_2;
                        red_len += 1;
                    }
                    feeder.on_opus_packet_with_red_at(
                        seq,
                        &cur,
                        &red_buf[..red_len],
                        t0 + Duration::from_micros(next_pkt_us),
                    );
                }
                prev_pkt_2 = prev_pkt_1;
                prev_pkt_1 = cur;

                if seq == 2_410 {
                    stats_after_d6 = Some(playout.stats());
                } else if seq == 2_812 {
                    stats_after_d8 = Some(playout.stats());
                }
                seq += 1;
            } else {
                playout.read_interleaved_rt(&mut out_cb);
                for f in 0..128 {
                    let l = out_cb[f * 2];
                    if (2_350..2_750).contains(&seq) {
                        max_step_around_burst = max_step_around_burst.max((l - prev_l).abs());
                    }
                    prev_l = l;
                }
                cb_idx += 1;
            }
        }

        let u_before = underruns_before_loss.expect("pre-loss checkpoint reached");
        let st6 = stats_after_d6.expect("d6 checkpoint");
        assert_eq!(
            st6.red_recovered, 2,
            "6-pkt burst with K=2 must recover last 2 packets losslessly: {st6:?}"
        );
        assert_eq!(
            st6.plc_frames, 4,
            "6-pkt burst with K=2 must use exactly 4 PLC frames (<= 4, below Apple PLC #6 cliff): {st6:?}"
        );

        let st8 = stats_after_d8.expect("d8 checkpoint");
        assert_eq!(
            st8.red_recovered, 4,
            "8-pkt burst with K=2 must recover last 2 packets (+2 -> 4): {st8:?}"
        );
        assert_eq!(
            st8.plc_frames,
            4 + MAX_PLC_FRAMES as u64,
            "8-pkt burst with K=2 must cap PLC at MAX_PLC_FRAMES={MAX_PLC_FRAMES}: {st8:?}"
        );

        let st = playout.stats();
        assert_eq!(
            st.plc_frames, st8.plc_frames,
            "9-pkt jump (> MAX_PLC_GAP) must resync with 0 extra PLC: {st:?}"
        );
        assert_eq!(
            st.red_recovered, st8.red_recovered,
            "9-pkt jump (> MAX_PLC_GAP) must resync with 0 extra RED: {st:?}"
        );
        assert_eq!(
            st.underruns, u_before,
            "adapted Wi-Fi ring should ride through 6- and 8-pkt RED+PLC bursts with 0 new underruns: {st:?}"
        );
        assert!(
            max_step_around_burst < 0.06,
            "6-packet RED+PLC burst produced click step {max_step_around_burst:.4}"
        );
    }

    /// Counterfactual Phase 2.5 test: on a clean (0% loss) stream, `K = 2` piggybacked redundancy
    /// adds exact `0.0 ms` extra latency (`mean_queued_frames`, `target_frames`, `frames_pushed`,
    /// and `frames_played` identical to `K = 0`, with `red_recovered == 0`).
    #[test]
    fn opus_red_clean_stream_adds_zero_latency_identical_to_k0() {
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut sample_idx = 0usize;
        const TOTAL_PKTS: usize = 2_000; // 5 seconds
        let mut encoded = Vec::with_capacity(TOTAL_PKTS);
        for _ in 0..TOTAL_PKTS {
            let n = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);
            encoded.push(pkt[..n].to_vec());
        }

        let mut rng: u64 = 0x1a00_beef_4242_9999;
        let mut arrivals_us = Vec::with_capacity(TOTAL_PKTS);
        let mut prev_arr = 0u64;
        for seq in 0..TOTAL_PKTS {
            let nominal = (seq as u64) * AUDIO_FRAME_US;
            let jitter = (next_u64(&mut rng) % 801) as i64 - 400;
            let arr = nominal.saturating_add_signed(jitter).max(prev_arr);
            prev_arr = arr;
            arrivals_us.push(arr);
        }

        let run_clean = |with_red: bool| -> AudioPlayoutStats {
            let playout = AudioPlayoutBuffer::new();
            let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
            let t0 = Instant::now();
            let mut out_cb = vec![0.0f32; 128 * 2];
            let mut seq = 0usize;
            let mut cb_idx = 1u64;
            while seq < TOTAL_PKTS {
                let next_cb_us = (cb_idx * 128 * 1_000_000) / u64::from(AUDIO_SAMPLE_RATE);
                if arrivals_us[seq] <= next_cb_us {
                    let now = t0 + Duration::from_micros(arrivals_us[seq]);
                    if with_red {
                        let mut red_buf: [&[u8]; 2] = [&[], &[]];
                        let mut red_len = 0;
                        if seq >= 1 {
                            red_buf[red_len] = &encoded[seq - 1];
                            red_len += 1;
                        }
                        if seq >= 2 {
                            red_buf[red_len] = &encoded[seq - 2];
                            red_len += 1;
                        }
                        feeder.on_opus_packet_with_red_at(
                            seq as u32,
                            &encoded[seq],
                            &red_buf[..red_len],
                            now,
                        );
                    } else {
                        feeder.on_opus_packet_at(seq as u32, &encoded[seq], now);
                    }
                    seq += 1;
                } else {
                    playout.read_interleaved_rt(&mut out_cb);
                    cb_idx += 1;
                }
            }
            playout.stats()
        };

        let st_k0 = run_clean(false);
        let st_k2 = run_clean(true);
        assert_eq!(st_k2.red_recovered, 0);
        assert_eq!(st_k2.plc_frames, 0);
        assert_eq!(st_k2.underruns, 0);
        assert_eq!(
            st_k2.mean_queued_frames, st_k0.mean_queued_frames,
            "K=2 clean stream must add 0.0 ms latency vs K=0 (k0={st_k0:?}, k2={st_k2:?})"
        );
        assert_eq!(st_k2.target_frames, st_k0.target_frames);
        assert_eq!(st_k2.frames_pushed, st_k0.frames_pushed);
        assert_eq!(st_k2.frames_played, st_k0.frames_played);
    }

    /// Counterfactual P2-3 test: verifies `AudioJitterFeeder` publishes active RF queuing
    /// (`stats().transit_excess_us`) accurately on queuing, clears it cleanly on back-to-back
    /// burst drain (while `take_rf_queue_excess_us()` latches the inter-poll peak once so 60 Hz
    /// Stage does not alias past sub-ms burst drains), and resets both cleanly on pause re-anchor,
    /// large sequence jump, and mute.
    #[test]
    fn jitter_feeder_publishes_transit_excess_us_and_clears_on_burst_drain_and_pause_reanchor() {
        let playout = AudioPlayoutBuffer::new();
        let mut feeder = AudioJitterFeeder::new(Arc::clone(&playout)).expect("feeder");
        let mut enc = OpusLowDelayEncoder::new(AUDIO_DEFAULT_BITRATE_BPS).expect("enc");
        let mut pcm_in = vec![0.0f32; AUDIO_FRAME_FLOATS];
        let mut pkt = vec![0u8; 256];
        let mut sample_idx = 0usize;
        let pkt_len = encode_sine_frame(&mut enc, &mut sample_idx, &mut pcm_in, &mut pkt);

        let t0 = Instant::now();
        let mut seq = 0u32;
        let mut now_us = 0u64;

        // 1. Clean warmup & steady packets stay at 0 us excess.
        for _ in 0..24 {
            feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
            seq += 1;
            now_us += AUDIO_FRAME_US;
        }
        assert_eq!(playout.stats().transit_excess_us, 0);
        assert_eq!(playout.take_rf_queue_excess_us(), 0);

        // 2. Inject a +20 ms RF queuing stall: `stats().transit_excess_us` reflects ~20_000 us.
        now_us += 20_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        let during_queue = playout.stats().transit_excess_us;
        assert!(
            (19_500..=20_000).contains(&during_queue),
            "expected ~20 ms transit_excess_us after stall, got {during_queue} us"
        );

        // 3. Deliver 8 back-to-back burst-drain packets (`actual_us == 0`):
        // active `stats().transit_excess_us` clears cleanly to 0, while `take_rf_queue_excess_us()`
        // still returns the ~20 ms inter-poll peak once and then clears to 0.
        for _ in 0..8 {
            feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
            seq += 1;
        }
        assert_eq!(
            playout.stats().transit_excess_us,
            0,
            "burst drain must clear active stats().transit_excess_us to 0"
        );
        let latched_peak = playout.take_rf_queue_excess_us();
        assert_eq!(
            latched_peak, during_queue,
            "inter-poll peak latch must preserve burst-drained spike for 60 Hz consumers"
        );
        assert_eq!(
            playout.take_rf_queue_excess_us(),
            0,
            "subsequent poll after burst drain must return 0"
        );

        // 4. Multi-step queuing buildup (+8 ms then +9 ms -> ~17 ms) followed by a `>= 250 ms`
        // pause re-anchor (`delta == 0`) clears BOTH active and peak excess cleanly to 0.
        now_us += AUDIO_FRAME_US + 8_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        now_us += AUDIO_FRAME_US + 9_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        let multi_step = playout.stats().transit_excess_us;
        assert!(
            (16_500..=17_200).contains(&multi_step),
            "expected ~17 ms cumulative transit_excess_us, got {multi_step} us"
        );
        // Pause re-anchor (500 ms gap, delta == 0).
        now_us += 500_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        assert_eq!(
            playout.stats().transit_excess_us,
            0,
            "pause re-anchor must clear stats().transit_excess_us"
        );
        assert_eq!(
            playout.take_rf_queue_excess_us(),
            0,
            "pause re-anchor must clear inter-poll peak latch"
        );

        // 5. Large sequence jump (`delta > MAX_PLC_GAP`) also clears both active and peak excess.
        now_us += AUDIO_FRAME_US + 15_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        seq += 1;
        assert!(playout.stats().transit_excess_us >= 14_500);
        seq += (MAX_PLC_GAP as u32) + 2;
        now_us += AUDIO_FRAME_US * u64::from((MAX_PLC_GAP as u32) + 2);
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        assert_eq!(playout.stats().transit_excess_us, 0);
        assert_eq!(playout.take_rf_queue_excess_us(), 0);

        // 6. Muting clears active and peak excess cleanly.
        seq += 1;
        now_us += AUDIO_FRAME_US + 16_000;
        feeder.on_opus_packet_at(seq, &pkt[..pkt_len], t0 + Duration::from_micros(now_us));
        assert!(playout.stats().transit_excess_us >= 15_500);
        playout.set_muted(true);
        assert_eq!(playout.stats().transit_excess_us, 0);
        assert_eq!(playout.take_rf_queue_excess_us(), 0);
    }
}
