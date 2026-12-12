//! Live runtime metrics & introspection snapshots (frame-time percentiles, RSS memory, provider
//! and GPU surface telemetry) exposed over `ControlCommand::Inspect`.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use glyph_wm::OutputId;

use serde::Serialize;

use crate::providers::ProviderCounts;

/// Fixed ring-buffer capacity for rolling per-frame render duration samples.
pub const FRAME_WINDOW_CAPACITY: usize = 120;

/// Rolling window duration used to compute live frames-per-second cadence.
const FPS_WINDOW: Duration = Duration::from_secs(1);

/// Upper bound on retained tick timestamps so uncapped frame rates stay O(1) memory.
const MAX_FRAME_TICKS: usize = 1024;

/// Summary statistics over the rolling render-duration ring buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RenderStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub avg_ms: f64,
    pub sample_count: usize,
}

/// Host-supplied counts and flags folded into [`InspectSnapshot`].
#[derive(Clone, Debug, Default)]
pub struct InspectInputs {
    pub window_count: usize,
    pub output_count: usize,
    pub workspace_count: usize,
    pub providers: ProviderCounts,
    pub gpu_textures: usize,
    pub dmabuf_enabled: bool,
    pub dmabuf_frames: u64,
    pub shm_frames: u64,
    pub tracked_apps: usize,
    pub cached_apps: usize,
    pub adapters: Vec<String>,
}

/// Serializable runtime telemetry snapshot returned for `ControlCommand::Inspect`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InspectSnapshot {
    pub uptime_secs: f64,
    pub total_frames: u64,
    pub fps: f64,
    pub render_ms_p50: f64,
    pub render_ms_p95: f64,
    pub render_ms_max: f64,
    pub render_ms_avg: f64,
    pub rss_kib: Option<u64>,
    pub window_count: usize,
    pub output_count: usize,
    pub workspace_count: usize,
    pub providers: ProviderCounts,
    pub gpu_textures: usize,
    pub dmabuf_enabled: bool,
    pub dmabuf_frames: u64,
    pub shm_frames: u64,
    pub tracked_apps: usize,
    pub cached_apps: usize,
    pub adapters: Vec<String>,
}

/// Lightweight, lock-free main-thread runtime telemetry tracker for `glyph-host`.
#[derive(Clone, Debug)]
pub struct StageMetrics {
    started_at: Instant,
    render_samples: [f64; FRAME_WINDOW_CAPACITY],
    render_cursor: usize,
    render_len: usize,
    frame_ticks: VecDeque<Instant>,
    output_ticks: HashMap<OutputId, VecDeque<Instant>>,
    total_frames: u64,
}

impl Default for StageMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl StageMetrics {
    /// Create a fresh metrics tracker anchored at `Instant::now()`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_start(Instant::now())
    }

    /// Create a metrics tracker anchored at an explicit start instant (deterministic tests).
    #[must_use]
    pub fn with_start(started_at: Instant) -> Self {
        Self {
            started_at,
            render_samples: [0.0; FRAME_WINDOW_CAPACITY],
            render_cursor: 0,
            render_len: 0,
            frame_ticks: VecDeque::with_capacity(128),
            output_ticks: HashMap::new(),
            total_frames: 0,
        }
    }

    /// Record one frame's CPU render/encode/submit duration in milliseconds (measured after
    /// swapchain acquire so vsync wait does not inflate render percentiles).
    ///
    /// Non-finite (`NaN`, `+/-inf`) and negative durations are ignored so bad inputs never
    /// poison percentiles or averages.
    pub fn record_render_ms(&mut self, render_ms: f64) {
        if !render_ms.is_finite() || render_ms < 0.0 {
            return;
        }
        self.render_samples[self.render_cursor] = render_ms;
        self.render_cursor = (self.render_cursor + 1) % FRAME_WINDOW_CAPACITY;
        self.render_len = (self.render_len + 1).min(FRAME_WINDOW_CAPACITY);
    }

    /// Convenience wrapper recording a [`Duration`] in milliseconds into the render-time window.
    pub fn record_frame(&mut self, frame_duration: Duration) {
        self.record_render_ms(frame_duration.as_secs_f64() * 1000.0);
    }

    /// Record a frame presentation timestamp for total frame count and rolling 1-second FPS.
    pub fn record_frame_tick(&mut self, now: Instant) {
        self.total_frames = self.total_frames.saturating_add(1);
        push_tick(&mut self.frame_ticks, now);
    }

    /// Record both a frame presentation tick and its CPU render duration in one call.
    pub fn record_rendered_frame(&mut self, now: Instant, render_duration: Duration) {
        self.record_frame(render_duration);
        self.record_frame_tick(now);
    }

    /// Record a frame rendered on a specific output so multi-output setups report per-output
    /// refresh FPS (the max across active outputs) instead of summing outputs together.
    pub fn record_output_frame(
        &mut self,
        output_id: OutputId,
        now: Instant,
        render_duration: Duration,
    ) {
        self.record_frame(render_duration);
        self.total_frames = self.total_frames.saturating_add(1);
        let ticks = self
            .output_ticks
            .entry(output_id)
            .or_insert_with(|| VecDeque::with_capacity(128));
        push_tick(ticks, now);
    }

    /// Drop tick history for a closed output.
    pub fn remove_output(&mut self, output_id: OutputId) {
        self.output_ticks.remove(&output_id);
    }

    /// Total frames rendered across all outputs since startup.
    #[must_use]
    pub const fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Number of render-time samples currently held in the rolling ring buffer (`0..=120`).
    #[must_use]
    pub const fn sample_count(&self) -> usize {
        self.render_len
    }

    /// Elapsed host uptime in seconds as of `now`.
    #[must_use]
    pub fn uptime_secs_at(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.started_at).as_secs_f64()
    }

    /// Rolling frames-per-second over the last 1 second ending at `now`.
    ///
    /// When per-output ticks are recorded via [`Self::record_output_frame`], returns the maximum
    /// single-output FPS so multi-monitor rendering does not double-count refresh rate.
    /// Returns `0.0` when fewer than 2 ticks fall in the last second or when span is zero.
    #[must_use]
    pub fn fps_at(&self, now: Instant) -> f64 {
        if !self.output_ticks.is_empty() {
            return self
                .output_ticks
                .values()
                .map(|ticks| ticks_fps_at(ticks, now))
                .fold(0.0_f64, f64::max);
        }
        ticks_fps_at(&self.frame_ticks, now)
    }

    /// Compute nearest-rank p50, p95, max, and average render duration over buffered samples.
    #[must_use]
    pub fn render_stats(&self) -> RenderStats {
        if self.render_len == 0 {
            return RenderStats::default();
        }
        let mut sorted = [0.0_f64; FRAME_WINDOW_CAPACITY];
        let slice = &mut sorted[..self.render_len];
        slice.copy_from_slice(&self.render_samples[..self.render_len]);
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

    /// Build a complete [`InspectSnapshot`] as of `Instant::now()`.
    #[must_use]
    pub fn snapshot(&self, inputs: InspectInputs) -> InspectSnapshot {
        self.snapshot_at(Instant::now(), inputs)
    }

    /// Build a complete [`InspectSnapshot`] evaluated at an explicit `now` instant.
    #[must_use]
    pub fn snapshot_at(&self, now: Instant, inputs: InspectInputs) -> InspectSnapshot {
        let stats = self.render_stats();
        InspectSnapshot {
            uptime_secs: self.uptime_secs_at(now),
            total_frames: self.total_frames,
            fps: self.fps_at(now),
            render_ms_p50: stats.p50_ms,
            render_ms_p95: stats.p95_ms,
            render_ms_max: stats.max_ms,
            render_ms_avg: stats.avg_ms,
            rss_kib: read_process_rss_kib(),
            window_count: inputs.window_count,
            output_count: inputs.output_count,
            workspace_count: inputs.workspace_count,
            providers: inputs.providers,
            gpu_textures: inputs.gpu_textures,
            dmabuf_enabled: inputs.dmabuf_enabled,
            dmabuf_frames: inputs.dmabuf_frames,
            shm_frames: inputs.shm_frames,
            tracked_apps: inputs.tracked_apps,
            cached_apps: inputs.cached_apps,
            adapters: inputs.adapters,
        }
    }
}

/// Push a monotonically ordered frame timestamp into a bounded 1-second tick deque.
fn push_tick(ticks: &mut VecDeque<Instant>, now: Instant) {
    if ticks.back().is_some_and(|&last| now < last) {
        return;
    }
    while let Some(&oldest) = ticks.front() {
        if now.saturating_duration_since(oldest) > FPS_WINDOW {
            ticks.pop_front();
        } else {
            break;
        }
    }
    if ticks.len() >= MAX_FRAME_TICKS {
        ticks.pop_front();
    }
    ticks.push_back(now);
}

fn ticks_fps_at(ticks: &VecDeque<Instant>, now: Instant) -> f64 {
    let mut count = 0usize;
    let mut oldest: Option<Instant> = None;
    for &ts in ticks {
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

/// Nearest-rank percentile for a non-empty sorted slice using exact integer ceiling arithmetic.
#[inline]
fn nearest_rank_percentile(sorted: &[f64], num: usize, den: usize) -> f64 {
    let rank = (sorted.len() * num).div_ceil(den);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

/// Parse Linux `/proc/self/statm` text into resident set size in KiB.
///
/// Field layout of `statm` is `size resident shared text lib data dt` (all in pages); field 1
/// is resident pages.
#[must_use]
pub fn parse_proc_statm_rss_kib(statm: &str, page_size_bytes: u64) -> Option<u64> {
    if page_size_bytes == 0 {
        return None;
    }
    let resident_pages: u64 = statm.split_ascii_whitespace().nth(1)?.parse().ok()?;
    let bytes = u128::from(resident_pages).checked_mul(u128::from(page_size_bytes))?;
    u64::try_from(bytes / 1024).ok()
}

/// Read the current process's resident set size (RSS) in KiB.
#[cfg(target_os = "linux")]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    // SAFETY: `libc::sysconf(_SC_PAGESIZE)` takes no pointers, is thread-safe, and returns the
    // OS memory page size in bytes (or -1 on error).
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).ok()?;
    parse_proc_statm_rss_kib(&statm, page_size)
}

/// Read the current process's resident set size (RSS) in KiB via `proc_pidinfo`.
#[cfg(target_os = "macos")]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    let pid = libc::c_int::try_from(std::process::id()).ok()?;
    // SAFETY: `info` points to a valid writable `proc_taskinfo` buffer of exact size `size`;
    // `proc_pidinfo` with `PROC_PIDTASKINFO` writes at most `size` bytes and returns the exact
    // byte count written on success.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            size,
        )
    };
    if written == size {
        // SAFETY: `proc_pidinfo` returned `size`, confirming the kernel initialized every field
        // of `proc_taskinfo`.
        let info = unsafe { info.assume_init() };
        return Some(info.pti_resident_size / 1024);
    }
    None
}

/// Fallback RSS reader on platforms without Linux `/proc` or macOS `proc_pidinfo`.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[must_use]
pub fn read_process_rss_kib() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_empty_and_single_sample() {
        let mut metrics = StageMetrics::new();
        assert_eq!(metrics.sample_count(), 0);
        let empty = metrics.render_stats();
        assert_eq!(empty, RenderStats::default());

        metrics.record_render_ms(4.25);
        assert_eq!(metrics.sample_count(), 1);
        let single = metrics.render_stats();
        assert!((single.p50_ms - 4.25).abs() < 1e-9);
        assert!((single.p95_ms - 4.25).abs() < 1e-9);
        assert!((single.max_ms - 4.25).abs() < 1e-9);
        assert!((single.avg_ms - 4.25).abs() < 1e-9);
        assert_eq!(single.sample_count, 1);
    }

    #[test]
    fn percentiles_full_window_and_ring_wraparound() {
        let mut metrics = StageMetrics::new();
        // Fill all 120 slots with 1.0..=120.0 in scrambled order.
        for i in (1..=FRAME_WINDOW_CAPACITY).rev() {
            metrics.record_render_ms(i as f64);
        }
        assert_eq!(metrics.sample_count(), FRAME_WINDOW_CAPACITY);
        let full = metrics.render_stats();
        assert!((full.p50_ms - 60.0).abs() < 1e-9);
        assert!((full.p95_ms - 114.0).abs() < 1e-9);
        assert!((full.max_ms - 120.0).abs() < 1e-9);
        assert!((full.avg_ms - 60.5).abs() < 1e-9);

        // Overwrite the entire ring buffer with 120 samples of 2.5ms (via Duration helper).
        for _ in 0..FRAME_WINDOW_CAPACITY {
            metrics.record_frame(Duration::from_micros(2500));
        }
        assert_eq!(metrics.sample_count(), FRAME_WINDOW_CAPACITY);
        let wrapped = metrics.render_stats();
        assert!((wrapped.p50_ms - 2.5).abs() < 1e-9);
        assert!((wrapped.p95_ms - 2.5).abs() < 1e-9);
        assert!((wrapped.max_ms - 2.5).abs() < 1e-9);
        assert!((wrapped.avg_ms - 2.5).abs() < 1e-9);
    }

    #[test]
    fn non_finite_and_negative_samples_are_ignored() {
        let mut metrics = StageMetrics::new();
        metrics.record_render_ms(f64::NAN);
        metrics.record_render_ms(f64::INFINITY);
        metrics.record_render_ms(f64::NEG_INFINITY);
        metrics.record_render_ms(-1.0);
        assert_eq!(metrics.sample_count(), 0);

        metrics.record_render_ms(0.0);
        metrics.record_render_ms(10.0);
        metrics.record_render_ms(f64::NAN);
        metrics.record_render_ms(f64::INFINITY);
        metrics.record_render_ms(-0.001);
        assert_eq!(metrics.sample_count(), 2);
        let stats = metrics.render_stats();
        assert!((stats.avg_ms - 5.0).abs() < 1e-9);
        assert!((stats.max_ms - 10.0).abs() < 1e-9);
    }

    #[test]
    fn rolling_fps_tracks_cadence_and_decays_to_zero_when_idle() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);
        assert_eq!(metrics.fps_at(t0), 0.0);
        assert_eq!(metrics.total_frames(), 0);

        // Single tick inside the 1s window cannot establish a rate (0.0 FPS).
        metrics.record_frame_tick(t0);
        assert_eq!(metrics.total_frames(), 1);
        assert_eq!(metrics.fps_at(t0 + Duration::from_millis(200)), 0.0);
        assert_eq!(metrics.fps_at(t0 + Duration::from_millis(1200)), 0.0);

        // Simulate 120 frames at 16ms intervals (62.5 FPS) over ~1.9s.
        let mut t = t0 + Duration::from_secs(2);
        for _ in 0..120 {
            metrics.record_rendered_frame(t, Duration::from_micros(3200));
            t += Duration::from_millis(16);
        }
        let last_frame = t - Duration::from_millis(16);
        assert_eq!(metrics.total_frames(), 121);
        let fps = metrics.fps_at(last_frame);
        assert!((fps - 62.5).abs() < 0.01, "expected ~62.5 FPS, got {fps}");

        // Idle past 1 second drops FPS back to 0.0.
        assert_eq!(
            metrics.fps_at(last_frame + Duration::from_millis(1001)),
            0.0
        );

        // Multi-output FPS reports per-output rate (~62.5 FPS), NOT 2x summed (~125 FPS).
        let mut multi = StageMetrics::with_start(t0);
        let mut mt = t0;
        for _ in 0..60 {
            multi.record_output_frame(OutputId(1), mt, Duration::from_micros(1500));
            multi.record_output_frame(OutputId(2), mt, Duration::from_micros(1500));
            mt += Duration::from_millis(16);
        }
        let mlast = mt - Duration::from_millis(16);
        let mfps = multi.fps_at(mlast);
        assert!(
            (mfps - 62.5).abs() < 0.1,
            "two 62.5 Hz outputs must report ~62.5 FPS, got {mfps}"
        );
    }

    #[test]
    fn rolling_fps_handles_zero_span_and_out_of_order_ticks_safely() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);
        metrics.record_frame_tick(t0 + Duration::from_millis(100));
        metrics.record_frame_tick(t0 + Duration::from_millis(100));
        // Zero span must stay finite (0.0), never infinity or NaN.
        let fps = metrics.fps_at(t0 + Duration::from_millis(100));
        assert!(fps.is_finite() && fps == 0.0);

        // Earlier timestamp still increments total_frames without breaking ordering.
        metrics.record_frame_tick(t0);
        assert_eq!(metrics.total_frames(), 3);
    }

    #[test]
    fn parse_proc_statm_handles_valid_and_invalid_inputs() {
        // 4 KiB pages: 2560 resident pages = 10,240 KiB (10 MiB).
        assert_eq!(
            parse_proc_statm_rss_kib("10000 2560 1200 100 0 800 0\n", 4096),
            Some(10_240)
        );
        // 16 KiB pages (Apple/ARM64 kernels): 100 resident pages = 1,600 KiB.
        assert_eq!(
            parse_proc_statm_rss_kib("500 100 50 10 0 40 0", 16_384),
            Some(1_600)
        );
        // Zero pages is valid.
        assert_eq!(parse_proc_statm_rss_kib("10 0 0 0 0 0 0", 4096), Some(0));
        // Invalid/truncated strings and zero page size return None.
        assert_eq!(parse_proc_statm_rss_kib("", 4096), None);
        assert_eq!(parse_proc_statm_rss_kib("12345", 4096), None);
        assert_eq!(parse_proc_statm_rss_kib("12345 not_a_num 0", 4096), None);
        assert_eq!(parse_proc_statm_rss_kib("12345 100 0", 0), None);
    }

    #[test]
    fn real_process_rss_kib_is_positive_on_linux_and_macos() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let rss = read_process_rss_kib().expect("RSS should be readable on Linux/macOS");
            assert!(rss > 0, "expected positive RSS KiB, got {rss}");
        }
    }

    #[test]
    fn inspect_snapshot_serializes_expected_schema() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);
        metrics.record_rendered_frame(t0 + Duration::from_millis(100), Duration::from_millis(2));
        metrics.record_rendered_frame(t0 + Duration::from_millis(120), Duration::from_millis(4));

        let snap = metrics.snapshot_at(
            t0 + Duration::from_millis(120),
            InspectInputs {
                window_count: 3,
                output_count: 1,
                workspace_count: 2,
                providers: ProviderCounts {
                    terminal: 2,
                    scene3d: 0,
                    wayland: 1,
                    external_ring: 0,
                    remote_stream: 0,
                },
                gpu_textures: 4,
                dmabuf_enabled: true,
                dmabuf_frames: 42,
                shm_frames: 7,
                tracked_apps: 1,
                cached_apps: 128,
                adapters: vec!["fleet".to_owned()],
            },
        );

        let val = serde_json::to_value(&snap).expect("serialize InspectSnapshot");
        assert!((val["uptime_secs"].as_f64().unwrap() - 0.12).abs() < 1e-6);
        assert_eq!(val["total_frames"].as_u64(), Some(2));
        assert!((val["fps"].as_f64().unwrap() - 50.0).abs() < 0.01);
        assert!((val["render_ms_p50"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        assert!((val["render_ms_p95"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert!((val["render_ms_max"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert!((val["render_ms_avg"].as_f64().unwrap() - 3.0).abs() < 1e-6);
        assert_eq!(val["window_count"].as_u64(), Some(3));
        assert_eq!(val["output_count"].as_u64(), Some(1));
        assert_eq!(val["workspace_count"].as_u64(), Some(2));
        assert_eq!(val["providers"]["terminal"].as_u64(), Some(2));
        assert_eq!(val["providers"]["wayland"].as_u64(), Some(1));
        assert_eq!(val["gpu_textures"].as_u64(), Some(4));
        assert_eq!(val["dmabuf_enabled"].as_bool(), Some(true));
        assert_eq!(val["dmabuf_frames"].as_u64(), Some(42));
        assert_eq!(val["shm_frames"].as_u64(), Some(7));
        assert_eq!(val["tracked_apps"].as_u64(), Some(1));
        assert_eq!(val["cached_apps"].as_u64(), Some(128));
        assert_eq!(val["adapters"], serde_json::json!(["fleet"]));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(val["rss_kib"].as_u64().unwrap_or(0) > 0);
    }
}
