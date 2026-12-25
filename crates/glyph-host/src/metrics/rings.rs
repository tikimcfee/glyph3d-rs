//! Bounded rolling windows, pacing counters, and exact nearest-rank percentile helpers.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use super::types::{
    FramePhases, LatencyStats, PhaseStats, RenderStats, FRAME_WINDOW_CAPACITY, JANK_THRESHOLD_MS,
    LATENCY_CAPACITY,
};

/// Rolling window duration used to compute live FPS and wake frequency.
const FPS_WINDOW: Duration = Duration::from_secs(1);

/// Upper bound on retained tick timestamps so uncapped frame rates stay O(1) memory.
pub(super) const MAX_FRAME_TICKS: usize = 1024;

/// Upper bound on retained wake timestamps in the 1-second rolling window.
pub(super) const MAX_WAKE_TICKS: usize = 4096;

/// Fixed-size ring buffer tracking legacy per-frame CPU render durations.
#[derive(Clone, Debug)]
pub(super) struct RenderWindow {
    samples: [f64; FRAME_WINDOW_CAPACITY],
    cursor: usize,
    len: usize,
}

impl RenderWindow {
    pub(super) const fn new() -> Self {
        Self {
            samples: [0.0; FRAME_WINDOW_CAPACITY],
            cursor: 0,
            len: 0,
        }
    }

    /// Record a finite non-negative render duration (milliseconds).
    pub(super) fn record_ms(&mut self, render_ms: f64) {
        if !render_ms.is_finite() || render_ms < 0.0 {
            return;
        }
        self.samples[self.cursor] = render_ms;
        self.cursor = (self.cursor + 1) % FRAME_WINDOW_CAPACITY;
        self.len = (self.len + 1).min(FRAME_WINDOW_CAPACITY);
    }

    pub(super) fn stats(&self) -> RenderStats {
        if self.len == 0 {
            return RenderStats::default();
        }
        let mut sorted = [0.0_f64; FRAME_WINDOW_CAPACITY];
        let slice = &mut sorted[..self.len];
        slice.copy_from_slice(&self.samples[..self.len]);
        slice.sort_by(f64::total_cmp);

        let sum: f64 = slice.iter().sum();
        let len = slice.len();
        RenderStats {
            p50_ms: nearest_rank_percentile(slice, 50, 100),
            p95_ms: nearest_rank_percentile(slice, 95, 100),
            max_ms: slice[len - 1],
            avg_ms: sum / (len as f64),
            sample_count: len,
        }
    }

    #[cfg(test)]
    pub(super) const fn len(&self) -> usize {
        self.len
    }
}

/// Bounded ring buffer tracking queue/present latency samples (milliseconds).
#[derive(Clone, Debug)]
pub(super) struct LatencyRing {
    samples: VecDeque<f64>,
}

impl LatencyRing {
    pub(super) fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(LATENCY_CAPACITY),
        }
    }

    pub(super) fn record_ms(&mut self, ms: f64) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if self.samples.len() >= LATENCY_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    pub(super) fn stats(&self) -> LatencyStats {
        if self.samples.is_empty() {
            return LatencyStats::default();
        }
        let mut values: Vec<f64> = self.samples.iter().copied().collect();
        values.sort_by(f64::total_cmp);
        let len = values.len();
        LatencyStats {
            p50_ms: nearest_rank_percentile(&values, 50, 100),
            p95_ms: nearest_rank_percentile(&values, 95, 100),
            max_ms: values[len - 1],
            sample_count: len,
        }
    }

    pub(super) fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Monotonically ordered 1-second timestamp window for rolling FPS and wake-rate calculations.
#[derive(Clone, Debug)]
pub(super) struct TickWindow {
    ticks: VecDeque<Instant>,
    max_len: usize,
}

impl TickWindow {
    pub(super) fn new(initial_capacity: usize, max_len: usize) -> Self {
        Self {
            ticks: VecDeque::with_capacity(initial_capacity),
            max_len,
        }
    }

    pub(super) fn push(&mut self, now: Instant) {
        if self.ticks.back().is_some_and(|&last| now < last) {
            return;
        }
        while let Some(&oldest) = self.ticks.front() {
            if now.saturating_duration_since(oldest) > FPS_WINDOW {
                self.ticks.pop_front();
            } else {
                break;
            }
        }
        if self.ticks.len() >= self.max_len {
            self.ticks.pop_front();
        }
        self.ticks.push_back(now);
    }

    pub(super) fn fps_at(&self, now: Instant) -> f64 {
        let mut count = 0usize;
        let mut oldest: Option<Instant> = None;
        for &ts in &self.ticks {
            if ts > now {
                continue;
            }
            if now.duration_since(ts) <= FPS_WINDOW {
                if oldest.is_none() {
                    oldest = Some(ts);
                }
                count += 1;
            }
        }
        match (count, oldest) {
            (0 | 1, _) => 0.0,
            (n, Some(first)) => {
                let span = now.duration_since(first).as_secs_f64();
                if span <= 1e-6 {
                    0.0
                } else {
                    ((n - 1) as f64) / span
                }
            }
            (_, None) => 0.0,
        }
    }

    pub(super) fn wake_hz_at(&self, now: Instant) -> f64 {
        let mut count = 0usize;
        let mut oldest: Option<Instant> = None;
        for &ts in &self.ticks {
            if ts > now {
                continue;
            }
            if now.duration_since(ts) <= FPS_WINDOW {
                if oldest.is_none() {
                    oldest = Some(ts);
                }
                count += 1;
            }
        }
        if count == 0 {
            return 0.0;
        }
        // When the bounded wake buffer is saturated inside <1s, extrapolate from its observed span.
        if count >= self.max_len {
            if let Some(first) = oldest {
                let span = now.duration_since(first).as_secs_f64();
                if span > 1e-6 {
                    return ((count - 1) as f64) / span;
                }
            }
        }
        count as f64
    }
}

/// Cumulative jank, overpacing, swapchain acquire-block, and redraw-gating counters.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PacingCounters {
    pub(super) jank20: u64,
    pub(super) overpaced: u64,
    pub(super) acquire_blocked: u64,
    pub(super) gated: u64,
}

impl PacingCounters {
    pub(super) fn record_frame(&mut self, clean: &FramePhases) {
        let is_jank = if clean.after_idle {
            clean_ms(clean.wall_ms()) > JANK_THRESHOLD_MS
        } else {
            clean.dt_ms > JANK_THRESHOLD_MS
        };
        if is_jank {
            self.jank20 = self.jank20.saturating_add(1);
        }
        let refresh_ms = clean.effective_refresh_ms();
        if clean.dt_ms > 0.0 && clean.dt_ms < 0.5 * refresh_ms {
            self.overpaced = self.overpaced.saturating_add(1);
        }
        if clean.acquire_ms > 0.25 * refresh_ms {
            self.acquire_blocked = self.acquire_blocked.saturating_add(1);
        }
    }

    pub(super) fn record_gated(&mut self, count: u64) {
        self.gated = self.gated.saturating_add(count);
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[inline]
pub(super) fn clean_ms(v: f64) -> f64 {
    if v.is_finite() && v >= 0.0 {
        v
    } else {
        0.0
    }
}

pub(super) fn sanitize_pass_map(raw: BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    raw.into_iter().map(|(k, v)| (k, clean_ms(v))).collect()
}

pub(super) fn compute_phase_stats(values: &mut [f64]) -> PhaseStats {
    if values.is_empty() {
        return PhaseStats::default();
    }
    values.sort_by(f64::total_cmp);
    let len = values.len();
    let sum: f64 = values.iter().sum();
    PhaseStats {
        p50_ms: nearest_rank_percentile(values, 50, 100),
        p95_ms: nearest_rank_percentile(values, 95, 100),
        max_ms: values[len - 1],
        avg_ms: sum / (len as f64),
    }
}

/// Nearest-rank percentile for a non-empty sorted slice using exact integer ceiling arithmetic.
#[inline]
pub(super) fn nearest_rank_percentile(sorted: &[f64], num: usize, den: usize) -> f64 {
    let rank = (sorted.len() * num).div_ceil(den);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}
