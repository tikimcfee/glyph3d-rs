//! Live runtime metrics & introspection snapshots (7-phase frame timings, percentiles, jank/wake
//! telemetry, RSS/CPU/VRAM memory, provider and GPU surface telemetry) exposed over
//! `ControlCommand::Inspect`, `ControlCommand::SampleFrames`, and the native `PerfHud` overlay.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glyph_compose::{ComposeStats, GpuMemoryStats};
use glyph_gpu::budget::{self, DeviceMemory};
use glyph_port::StageDiagnosticEvent;
use glyph_ui::{PerfHudModel, ProbeSeverity, ProbeStatus};
use glyph_wm::OutputId;
use serde::{Deserialize, Serialize};

use crate::plugin::MAX_GENERATIONS_WARN;
use crate::providers::ProviderCounts;

/// Fixed ring-buffer capacity for legacy rolling per-frame render duration samples.
pub const FRAME_WINDOW_CAPACITY: usize = 120;

/// Rolling ring-buffer capacity for 7-phase [`FrameSample`] telemetry (`ControlCommand::SampleFrames`).
pub const SAMPLE_CAPACITY: usize = 512;

/// Bounded ring-buffer capacity for recent [`StageDiagnosticEvent`] entries exposed via `Inspect`.
pub const DIAGNOSTIC_EVENT_CAPACITY: usize = 64;

/// Bounded ring-buffer capacity for `key_to_present` and `cells_to_present` latency samples.
pub const LATENCY_CAPACITY: usize = 64;

/// Default output refresh interval in milliseconds (60 Hz) when a [`FramePhases`] sample does not
/// carry an explicit positive `refresh_ms`.
pub const DEFAULT_REFRESH_MS: f64 = 1000.0 / 60.0;

/// Human-readable basis label explaining that `key_to_present` and `cells_to_present` measure to
/// `gpu.queue.present()` submission (queue/present time), not physical display scanout.
pub const LATENCY_BASIS_QUEUE_PRESENT: &str = "queue.present (not scanout)";

/// Maximum displayed character count for a transient dock/HUD notice pill before ellipsis truncation.
const MAX_TRANSIENT_NOTICE_CHARS: usize = 28;

/// Accent sRGB colors for event-driven transient HUD notice pills.
pub const NOTICE_ACTION_ERROR_COLOR: [f32; 4] = [0.96, 0.34, 0.28, 1.0];
pub const NOTICE_ACTION_WARN_COLOR: [f32; 4] = [0.96, 0.68, 0.24, 1.0];

/// Inter-frame delta threshold (milliseconds) above which a frame is counted as jank (`> 20 ms`).
pub const JANK_THRESHOLD_MS: f64 = 20.0;

/// Canonical ordered names of the 7 measured frame phases.
pub const PHASE_NAMES: [&str; 7] = [
    "tick",
    "providers",
    "hud_build",
    "acquire",
    "compose",
    "present",
    "gpu_release",
];

/// Rolling window duration used to compute live FPS and wake frequency.
const FPS_WINDOW: Duration = Duration::from_secs(1);

/// Upper bound on retained tick timestamps so uncapped frame rates stay O(1) memory.
const MAX_FRAME_TICKS: usize = 1024;

/// Upper bound on retained wake timestamps in the 1-second rolling window.
const MAX_WAKE_TICKS: usize = 4096;

/// Accent sRGB colors for `PerfHudModel::notices`.
const NOTICE_ERROR_COLOR: [f32; 4] = [1.0, 0.42, 0.28, 1.0];
const NOTICE_WARN_COLOR: [f32; 4] = [0.98, 0.72, 0.36, 1.0];
const NOTICE_INFO_COLOR: [f32; 4] = [0.42, 0.74, 1.0, 1.0];

/// Most active probes listed in `PerfHudModel::notices` before the rest collapse into one line.
const MAX_PROBE_NOTICES: usize = 4;

/// Summary statistics over the rolling render-duration ring buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RenderStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub avg_ms: f64,
    pub sample_count: usize,
}

/// Summary percentiles for a single timed phase across the rolling [`SAMPLE_CAPACITY`] window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PhaseStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub avg_ms: f64,
}

/// Queue/present latency percentiles (milliseconds, measured to `gpu.queue.present()`, NOT
/// physical display scanout) across a rolling [`LATENCY_CAPACITY`]-sample ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub sample_count: usize,
}

/// Seven-phase per-frame timing breakdown (milliseconds) plus inter-frame `dt_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FramePhases {
    pub tick_ms: f64,
    pub providers_ms: f64,
    pub hud_build_ms: f64,
    pub acquire_ms: f64,
    pub compose_ms: f64,
    pub present_ms: f64,
    pub gpu_release_ms: f64,
    pub dt_ms: f64,
    /// True when this frame woke from an idle `ControlFlow::Wait`/`WaitUntil` pause rather than
    /// continuous `ControlFlow::Poll` pacing, so `dt_ms` reflects an idle gap rather than jank.
    #[serde(default)]
    pub after_idle: bool,
    /// Target refresh interval (milliseconds) of the output that rendered this frame; `0.0` falls
    /// back to [`DEFAULT_REFRESH_MS`] (60 Hz).
    #[serde(default)]
    pub refresh_ms: f64,
}

impl FramePhases {
    /// Output refresh interval in milliseconds used for burst/overpace/acquire-block thresholds.
    #[must_use]
    pub fn effective_refresh_ms(&self) -> f64 {
        if self.refresh_ms.is_finite() && self.refresh_ms > 0.0 {
            self.refresh_ms
        } else {
            DEFAULT_REFRESH_MS
        }
    }

    /// Sum of the 6 CPU-work phases, **excluding** swapchain `acquire_ms` so vsync wait does not
    /// inflate active CPU frame cost.
    #[must_use]
    pub fn cpu_work_ms(&self) -> f64 {
        self.tick_ms
            + self.providers_ms
            + self.hud_build_ms
            + self.compose_ms
            + self.present_ms
            + self.gpu_release_ms
    }

    /// Sum of all 7 timed phases, **including** swapchain `acquire_ms`.
    #[must_use]
    pub fn wall_ms(&self) -> f64 {
        self.cpu_work_ms() + self.acquire_ms
    }

    /// Replace any non-finite or negative timing field with `0.0`.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            tick_ms: clean_ms(self.tick_ms),
            providers_ms: clean_ms(self.providers_ms),
            hud_build_ms: clean_ms(self.hud_build_ms),
            acquire_ms: clean_ms(self.acquire_ms),
            compose_ms: clean_ms(self.compose_ms),
            present_ms: clean_ms(self.present_ms),
            gpu_release_ms: clean_ms(self.gpu_release_ms),
            dt_ms: clean_ms(self.dt_ms),
            after_idle: self.after_idle,
            refresh_ms: clean_ms(self.refresh_ms),
        }
    }

    fn value_for(&self, phase: &str) -> f64 {
        match phase {
            "tick" => self.tick_ms,
            "providers" => self.providers_ms,
            "hud_build" => self.hud_build_ms,
            "acquire" => self.acquire_ms,
            "compose" => self.compose_ms,
            "present" => self.present_ms,
            "gpu_release" => self.gpu_release_ms,
            _ => 0.0,
        }
    }
}

/// One indexed 7-phase frame sample retained in the [`SAMPLE_CAPACITY`] rolling ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameSample {
    pub frame_index: u64,
    pub phases: FramePhases,
}

/// Attribution record for the highest-`cpu_work_ms` frame observed since startup or last reset.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorstFrame {
    pub frame_index: u64,
    pub cpu_work_ms: f64,
    pub phases: FramePhases,
}

/// Serializable payload returned for `ControlCommand::SampleFrames`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SampleFramesPayload {
    pub total_frames: u64,
    pub sample_count: usize,
    pub capacity: usize,
    pub jank20_count: u64,
    pub phases: BTreeMap<String, PhaseStats>,
    pub cpu_work: PhaseStats,
    pub wall_time: PhaseStats,
    pub dt: PhaseStats,
    /// Burst inter-frame delta percentiles over frames with `0 < dt_ms <= 2.0 * refresh_ms`,
    /// including event-driven `after_idle` streaming and typing bursts.
    #[serde(default)]
    pub dt_burst: PhaseStats,
    /// Count of frames with `0 < dt_ms < 0.5 * refresh_ms` (2+ presents inside one refresh).
    #[serde(default)]
    pub overpaced: u64,
    /// Count of frames whose swapchain `acquire_ms` exceeded `0.25 * refresh_ms`.
    #[serde(default)]
    pub acquire_blocked: u64,
    /// Count of event-driven redraws deferred by the per-output frame limiter.
    #[serde(default)]
    pub gated: u64,
    /// Key/paste/input to `gpu.queue.present()` latency (ms, queue/present time — not scanout).
    #[serde(default)]
    pub key_to_present: LatencyStats,
    /// First unpresented terminal `CELLS` commit to `gpu.queue.present()` latency (ms,
    /// queue/present time — not scanout).
    #[serde(default)]
    pub cells_to_present: LatencyStats,
    /// Basis note clarifying that `key_to_present` and `cells_to_present` stop at
    /// `gpu.queue.present()` submission rather than physical glass scanout.
    #[serde(default)]
    pub latency_basis: String,
    pub worst_frame: Option<WorstFrame>,
    pub reset: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Vec<FrameSample>>,
}

/// Host-supplied M4 counts and flags folded into [`InspectSnapshot`].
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

/// Bounded ring buffer of recent Stage diagnostic events, active log path, last error, and
/// event-driven transient HUD notice pill (zero wall-clock timers; cleared on next user action).
#[derive(Clone, Debug, Default)]
pub struct StageDiagnostics {
    events: VecDeque<StageDiagnosticEvent>,
    next_seq: u64,
    log_path: Option<String>,
    last_error: Option<String>,
    transient_notice: Option<(String, [f32; 4])>,
}

impl StageDiagnostics {
    /// Create a new diagnostics buffer with optional active session `log_path`.
    #[must_use]
    pub fn new(log_path: Option<String>) -> Self {
        Self {
            events: VecDeque::with_capacity(DIAGNOSTIC_EVENT_CAPACITY),
            next_seq: 0,
            log_path,
            last_error: None,
            transient_notice: None,
        }
    }

    fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    /// Record one diagnostic event using the current wall-clock Unix timestamp (ms).
    pub fn record(&mut self, level: &str, category: &str, message: impl Into<String>) -> u64 {
        self.record_at(Self::now_unix_ms(), level, category, message)
    }

    /// Record one diagnostic event at an explicit `ts_ms` (deterministic tests).
    pub fn record_at(
        &mut self,
        ts_ms: u64,
        level: &str,
        category: &str,
        message: impl Into<String>,
    ) -> u64 {
        let msg = message.into();
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        if level.eq_ignore_ascii_case("error") {
            self.last_error = Some(msg.clone());
        }
        if self.events.len() >= DIAGNOSTIC_EVENT_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(StageDiagnosticEvent {
            seq,
            ts_ms,
            level: level.to_ascii_lowercase(),
            category: category.to_owned(),
            message: msg,
        });
        seq
    }

    /// Record an action/provider error event, update `last_error`, and show a transient HUD notice.
    pub fn record_action_error(
        &mut self,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
    ) -> u64 {
        let seq = self.record("error", category, message);
        self.set_notice(notice_label, NOTICE_ACTION_ERROR_COLOR);
        seq
    }

    /// Record an informational/warning action event and show a transient HUD notice.
    pub fn record_action_notice(
        &mut self,
        level: &str,
        category: &str,
        notice_label: impl Into<String>,
        message: impl Into<String>,
        color: [f32; 4],
    ) -> u64 {
        let seq = self.record(level, category, message);
        self.set_notice(notice_label, color);
        seq
    }

    /// Set (or replace) the active event-driven transient HUD notice pill.
    pub fn set_notice(&mut self, label: impl Into<String>, color: [f32; 4]) {
        let raw = label.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.transient_notice = None;
            return;
        }
        let clipped =
            glyph_ui::truncate_with_ellipsis(trimmed, MAX_TRANSIENT_NOTICE_CHARS).into_owned();
        self.transient_notice = Some((clipped, color));
    }

    /// Dismiss any active transient HUD notice pill (called on the next user action — zero timers).
    /// Returns `true` if a notice was active and cleared.
    pub fn clear_notice(&mut self) -> bool {
        self.transient_notice.take().is_some()
    }

    /// Currently active transient HUD notice pill, if any.
    #[must_use]
    pub fn notice(&self) -> Option<(String, [f32; 4])> {
        self.transient_notice.clone()
    }

    /// Active persistent Stage session log path, if configured and opened.
    #[must_use]
    pub fn log_path(&self) -> Option<&str> {
        self.log_path.as_deref()
    }

    /// Most recent error message recorded in this session, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Snapshot of buffered diagnostic events in chronological order (at most 64).
    #[must_use]
    pub fn recent_events(&self) -> Vec<StageDiagnosticEvent> {
        self.events.iter().cloned().collect()
    }
}

/// Additive M5 compositor, VRAM, GPU timestamp, and live-reload telemetry folded into
/// [`InspectSnapshot`] and [`PerfHudModel`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InspectTelemetry {
    pub compose_stats: ComposeStats,
    pub gpu_memory: GpuMemoryStats,
    /// Driver-reported device-local VRAM metrics (`glyph_gpu::budget::device_memory(adapter)`).
    pub device_memory: Option<DeviceMemory>,
    /// Optional GPU pass timestamp durations in milliseconds (when `TIMESTAMP_QUERY` is enabled).
    pub gpu_passes_ms: BTreeMap<String, f64>,
    pub config_gen: u64,
    pub shader_gen: u64,
    pub shader_errors: BTreeMap<String, String>,
    pub config_error: Option<String>,
    /// UI plugin reload/reset generation.
    pub plugin_gen: u64,
    /// UI plugin libraries loaded (and retained) by this process.
    pub plugin_generations_loaded: u64,
    pub plugin_error: Option<String>,
    pub template_count: usize,
    pub active_probes: Vec<ProbeStatus>,
    /// Active persistent session log file path, if enabled.
    pub log_path: Option<String>,
    /// Whether this Stage instance runs with `--stage-isolated` config & live-store isolation.
    pub isolated: bool,
    /// Active watched `stage.json` path for this instance, if any.
    pub config_path: Option<String>,
    /// Active kept resident-program `live/` directory for this instance, if any.
    pub live_dir: Option<String>,
    /// Most recent action/provider error recorded during this session.
    pub last_error: Option<String>,
    /// Recent structured diagnostic events (bounded to [`DIAGNOSTIC_EVENT_CAPACITY`]).
    pub recent_events: Vec<StageDiagnosticEvent>,
}

impl InspectTelemetry {
    /// Populate [`Self::device_memory`] by querying `glyph_gpu::budget::device_memory(adapter)`.
    #[must_use]
    pub fn with_adapter_memory(mut self, adapter: &wgpu::Adapter) -> Self {
        self.device_memory = budget::device_memory(adapter);
        self
    }
}

/// Serializable runtime telemetry snapshot returned for `ControlCommand::Inspect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    pub phases: BTreeMap<String, PhaseStats>,
    pub jank20_count: u64,
    pub wake_hz: f64,
    pub process_cpu_ms: Option<f64>,
    pub worst_frame: Option<WorstFrame>,
    pub compose_stats: ComposeStats,
    pub gpu_memory: GpuMemoryStats,
    pub vram_budget_bytes: Option<u64>,
    pub vram_usage_bytes: Option<u64>,
    pub vram_heap_bytes: Option<u64>,
    pub host_mem_available_bytes: Option<u64>,
    pub gpu_passes_ms: BTreeMap<String, f64>,
    pub config_gen: u64,
    pub shader_gen: u64,
    pub shader_errors: BTreeMap<String, String>,
    pub config_error: Option<String>,
    pub plugin_gen: u64,
    pub plugin_generations_loaded: u64,
    pub plugin_error: Option<String>,
    pub template_count: usize,
    pub active_probes: Vec<ProbeStatus>,
    #[serde(default)]
    pub log_path: Option<String>,
    #[serde(default)]
    pub isolated: bool,
    #[serde(default)]
    pub config_path: Option<String>,
    #[serde(default)]
    pub live_dir: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub recent_events: Vec<StageDiagnosticEvent>,
    /// Burst inter-frame delta percentiles (`0 < dt_ms <= 2.0 * refresh_ms`).
    #[serde(default)]
    pub dt_burst: PhaseStats,
    /// Frames with `0 < dt_ms < 0.5 * refresh_ms` (2+ presents inside one refresh).
    #[serde(default)]
    pub overpaced: u64,
    /// Frames whose swapchain `acquire_ms` exceeded `0.25 * refresh_ms`.
    #[serde(default)]
    pub acquire_blocked: u64,
    /// Event-driven redraws deferred by the per-output frame limiter.
    #[serde(default)]
    pub gated: u64,
    /// Key/paste/input to `gpu.queue.present()` latency (ms, queue/present time — not scanout).
    #[serde(default)]
    pub key_to_present: LatencyStats,
    /// First unpresented terminal `CELLS` commit to `gpu.queue.present()` latency (ms,
    /// queue/present time — not scanout).
    #[serde(default)]
    pub cells_to_present: LatencyStats,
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
    wake_ticks: VecDeque<Instant>,
    phase_samples: VecDeque<FrameSample>,
    phase_seq: u64,
    jank20_count: u64,
    overpaced_count: u64,
    acquire_blocked_count: u64,
    gated_count: u64,
    key_to_present_samples: VecDeque<f64>,
    cells_to_present_samples: VecDeque<f64>,
    worst_frame: Option<WorstFrame>,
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
            wake_ticks: VecDeque::with_capacity(128),
            phase_samples: VecDeque::with_capacity(SAMPLE_CAPACITY),
            phase_seq: 0,
            jank20_count: 0,
            overpaced_count: 0,
            acquire_blocked_count: 0,
            gated_count: 0,
            key_to_present_samples: VecDeque::with_capacity(LATENCY_CAPACITY),
            cells_to_present_samples: VecDeque::with_capacity(LATENCY_CAPACITY),
            worst_frame: None,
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

    /// Record a 7-phase [`FramePhases`] sample into the rolling [`SAMPLE_CAPACITY`] ring,
    /// updating `jank20_count` and [`WorstFrame`] attribution.
    ///
    /// Non-finite or negative phase timings are clamped to `0.0`.
    pub fn record_frame_phases(&mut self, phases: FramePhases) {
        let clean = phases.sanitized();
        self.phase_seq = self.phase_seq.saturating_add(1);
        let frame_index = self.phase_seq;

        if self.phase_samples.len() >= SAMPLE_CAPACITY {
            self.phase_samples.pop_front();
        }
        self.phase_samples.push_back(FrameSample {
            frame_index,
            phases: clean,
        });

        let cpu_work_ms = clean_ms(clean.cpu_work_ms());
        let is_jank = if clean.after_idle {
            clean_ms(clean.wall_ms()) > JANK_THRESHOLD_MS
        } else {
            clean.dt_ms > JANK_THRESHOLD_MS
        };
        if is_jank {
            self.jank20_count = self.jank20_count.saturating_add(1);
        }
        let refresh_ms = clean.effective_refresh_ms();
        if clean.dt_ms > 0.0 && clean.dt_ms < 0.5 * refresh_ms {
            self.overpaced_count = self.overpaced_count.saturating_add(1);
        }
        if clean.acquire_ms > 0.25 * refresh_ms {
            self.acquire_blocked_count = self.acquire_blocked_count.saturating_add(1);
        }
        let is_new_worst = self
            .worst_frame
            .is_none_or(|prev| cpu_work_ms > prev.cpu_work_ms);
        if is_new_worst {
            self.worst_frame = Some(WorstFrame {
                frame_index,
                cpu_work_ms,
                phases: clean,
            });
        }
    }

    /// Record one event-driven redraw deferred by the per-output frame limiter.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired to per-output frame pacer in Commit 3")
    )]
    pub fn record_gated_redraw(&mut self) {
        self.gated_count = self.gated_count.saturating_add(1);
    }

    /// Record `count` event-driven redraws deferred by the per-output frame limiter.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "wired to per-output frame pacer in Commit 3")
    )]
    pub fn record_gated_redraws(&mut self, count: u64) {
        self.gated_count = self.gated_count.saturating_add(count);
    }

    /// Record one terminal key/paste/input to `gpu.queue.present()` latency sample (milliseconds).
    /// Non-finite and negative values are ignored.
    pub fn record_key_to_present_ms(&mut self, ms: f64) {
        push_latency_sample(&mut self.key_to_present_samples, ms);
    }

    /// Record one first-unpresented `CELLS` commit to `gpu.queue.present()` latency sample
    /// (milliseconds). Non-finite and negative values are ignored.
    pub fn record_cells_to_present_ms(&mut self, ms: f64) {
        push_latency_sample(&mut self.cells_to_present_samples, ms);
    }

    /// Rolling percentiles (`p50`/`p95`/`max`) over the last [`LATENCY_CAPACITY`] key-to-present
    /// samples (queue/present time, not display scanout).
    #[must_use]
    pub fn key_to_present_stats(&self) -> LatencyStats {
        compute_latency_stats(&self.key_to_present_samples)
    }

    /// Rolling percentiles (`p50`/`p95`/`max`) over the last [`LATENCY_CAPACITY`] cells-to-present
    /// samples (queue/present time, not display scanout).
    #[must_use]
    pub fn cells_to_present_stats(&self) -> LatencyStats {
        compute_latency_stats(&self.cells_to_present_samples)
    }

    /// Record a full 7-phase frame rendered on `output_id` in one call, updating per-output FPS,
    /// legacy render-time percentiles (from `cpu_work_ms`), 7-phase percentiles, jank count, and
    /// worst-frame attribution.
    pub fn record_output_frame_phases(
        &mut self,
        output_id: OutputId,
        now: Instant,
        phases: FramePhases,
    ) {
        let clean = phases.sanitized();
        self.record_render_ms(clean_ms(clean.cpu_work_ms()));
        self.total_frames = self.total_frames.saturating_add(1);
        let ticks = self
            .output_ticks
            .entry(output_id)
            .or_insert_with(|| VecDeque::with_capacity(128));
        push_tick(ticks, now, MAX_FRAME_TICKS);
        self.record_frame_phases(clean);
    }

    /// Record one event-loop wakeup timestamp for rolling 1-second `wake_hz` telemetry.
    pub fn record_wake(&mut self, now: Instant) {
        push_tick(&mut self.wake_ticks, now, MAX_WAKE_TICKS);
    }

    /// Drop tick history for a closed output.
    pub fn remove_output(&mut self, output_id: OutputId) {
        self.output_ticks.remove(&output_id);
    }

    /// Elapsed host uptime in seconds as of `now`.
    #[must_use]
    pub fn uptime_secs_at(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.started_at).as_secs_f64()
    }

    /// Rolling frames-per-second over the last 1 second ending at `now`.
    ///
    /// When per-output ticks are recorded via `record_output_frame_phases`, returns the maximum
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

    /// Rolling 1-second event-loop wake frequency (wakes/sec) ending at `now`.
    #[must_use]
    pub fn wake_hz_at(&self, now: Instant) -> f64 {
        let mut count = 0usize;
        let mut oldest: Option<Instant> = None;
        for &ts in &self.wake_ticks {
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
        if count >= MAX_WAKE_TICKS {
            if let Some(first) = oldest {
                let span = now.duration_since(first).as_secs_f64();
                if span > 1e-6 {
                    return ((count - 1) as f64) / span;
                }
            }
        }
        count as f64
    }

    /// Compute nearest-rank p50, p95, max, and average render duration over legacy buffered samples.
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

    /// Compute per-phase `PhaseStats` (`p50`, `p95`, `max`, `avg`) across all 7 canonical phases.
    #[must_use]
    pub fn phase_stats(&self) -> BTreeMap<String, PhaseStats> {
        let mut out = BTreeMap::new();
        let mut scratch = Vec::with_capacity(self.phase_samples.len());
        for &name in &PHASE_NAMES {
            scratch.clear();
            scratch.extend(self.phase_samples.iter().map(|s| s.phases.value_for(name)));
            out.insert(name.to_owned(), compute_phase_stats(&mut scratch));
        }
        out
    }

    /// Compute aggregate `PhaseStats` over `cpu_work_ms`, `wall_ms`, and `dt_ms`.
    fn aggregate_phase_stats(&self) -> (PhaseStats, PhaseStats, PhaseStats) {
        let n = self.phase_samples.len();
        let mut scratch = Vec::with_capacity(n);

        scratch.extend(self.phase_samples.iter().map(|s| s.phases.cpu_work_ms()));
        let cpu = compute_phase_stats(&mut scratch);

        scratch.clear();
        scratch.extend(self.phase_samples.iter().map(|s| s.phases.wall_ms()));
        let wall = compute_phase_stats(&mut scratch);

        scratch.clear();
        scratch.extend(
            self.phase_samples
                .iter()
                .filter(|s| !s.phases.after_idle)
                .map(|s| s.phases.dt_ms),
        );
        let dt = compute_phase_stats(&mut scratch);

        (cpu, wall, dt)
    }

    /// Compute burst inter-frame delta percentiles over frames with
    /// `0 < dt_ms <= 2.0 * output_refresh_ms` (including event-driven `after_idle` bursts).
    #[must_use]
    pub fn dt_burst_stats(&self) -> PhaseStats {
        let mut scratch: Vec<f64> = self
            .phase_samples
            .iter()
            .filter(|s| {
                s.phases.dt_ms > 0.0 && s.phases.dt_ms <= 2.0 * s.phases.effective_refresh_ms()
            })
            .map(|s| s.phases.dt_ms)
            .collect();
        compute_phase_stats(&mut scratch)
    }

    /// Dump (and optionally clear) the rolling 7-phase frame sample ring for
    /// `ControlCommand::SampleFrames`.
    pub fn sample_frames(&mut self, reset: bool, include_raw: bool) -> SampleFramesPayload {
        let phases = self.phase_stats();
        let (cpu_work, wall_time, dt) = self.aggregate_phase_stats();
        let dt_burst = self.dt_burst_stats();
        let key_to_present = self.key_to_present_stats();
        let cells_to_present = self.cells_to_present_stats();
        let raw = include_raw.then(|| self.phase_samples.iter().copied().collect());
        let payload = SampleFramesPayload {
            total_frames: self.total_frames,
            sample_count: self.phase_samples.len(),
            capacity: SAMPLE_CAPACITY,
            jank20_count: self.jank20_count,
            phases,
            cpu_work,
            wall_time,
            dt,
            dt_burst,
            overpaced: self.overpaced_count,
            acquire_blocked: self.acquire_blocked_count,
            gated: self.gated_count,
            key_to_present,
            cells_to_present,
            latency_basis: LATENCY_BASIS_QUEUE_PRESENT.to_owned(),
            worst_frame: self.worst_frame,
            reset,
            raw,
        };
        if reset {
            self.phase_samples.clear();
            self.worst_frame = None;
            self.jank20_count = 0;
            self.overpaced_count = 0;
            self.acquire_blocked_count = 0;
            self.gated_count = 0;
            self.key_to_present_samples.clear();
            self.cells_to_present_samples.clear();
        }
        payload
    }

    /// Build a complete [`InspectSnapshot`] as of `Instant::now()` with full M5 telemetry.
    #[must_use]
    pub fn snapshot_with_telemetry(
        &self,
        inputs: InspectInputs,
        telemetry: InspectTelemetry,
    ) -> InspectSnapshot {
        self.snapshot_at_with_telemetry(Instant::now(), inputs, telemetry)
    }

    /// Build a complete [`InspectSnapshot`] evaluated at `now` with full M5 telemetry.
    #[must_use]
    pub fn snapshot_at_with_telemetry(
        &self,
        now: Instant,
        inputs: InspectInputs,
        telemetry: InspectTelemetry,
    ) -> InspectSnapshot {
        let stats = self.render_stats();
        let gpu_passes_ms = sanitize_pass_map(telemetry.gpu_passes_ms);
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
            phases: self.phase_stats(),
            jank20_count: self.jank20_count,
            wake_hz: self.wake_hz_at(now),
            process_cpu_ms: read_process_cpu_ms(),
            worst_frame: self.worst_frame,
            compose_stats: telemetry.compose_stats,
            gpu_memory: telemetry.gpu_memory,
            vram_budget_bytes: telemetry.device_memory.map(|m| m.budget_bytes),
            vram_usage_bytes: telemetry.device_memory.map(|m| m.usage_bytes),
            vram_heap_bytes: telemetry.device_memory.map(|m| m.heap_bytes),
            host_mem_available_bytes: budget::host_available_bytes(),
            gpu_passes_ms,
            config_gen: telemetry.config_gen,
            shader_gen: telemetry.shader_gen,
            shader_errors: telemetry.shader_errors,
            config_error: telemetry.config_error,
            plugin_gen: telemetry.plugin_gen,
            plugin_generations_loaded: telemetry.plugin_generations_loaded,
            plugin_error: telemetry.plugin_error,
            template_count: telemetry.template_count,
            active_probes: telemetry.active_probes,
            log_path: telemetry.log_path,
            isolated: telemetry.isolated,
            config_path: telemetry.config_path,
            live_dir: telemetry.live_dir,
            last_error: telemetry.last_error,
            recent_events: telemetry.recent_events,
            dt_burst: self.dt_burst_stats(),
            overpaced: self.overpaced_count,
            acquire_blocked: self.acquire_blocked_count,
            gated: self.gated_count,
            key_to_present: self.key_to_present_stats(),
            cells_to_present: self.cells_to_present_stats(),
        }
    }

    /// Map live metrics, VRAM, and config/shader error notices into [`glyph_ui::PerfHudModel`]
    /// as of `Instant::now()`.
    #[must_use]
    pub fn build_perf_hud_model(
        &self,
        inputs: &InspectInputs,
        telemetry: &InspectTelemetry,
    ) -> PerfHudModel {
        self.build_perf_hud_model_at(Instant::now(), inputs, telemetry)
    }

    /// Map live metrics, VRAM, and config/shader error notices into [`glyph_ui::PerfHudModel`]
    /// evaluated at an explicit `now` instant (deterministic tests).
    #[must_use]
    pub fn build_perf_hud_model_at(
        &self,
        now: Instant,
        inputs: &InspectInputs,
        telemetry: &InspectTelemetry,
    ) -> PerfHudModel {
        let phase_map = self.phase_stats();
        let (frame_p50_ms, frame_p95_ms, frame_max_ms) = if !self.phase_samples.is_empty() {
            let (cpu, _, _) = self.aggregate_phase_stats();
            (cpu.p50_ms, cpu.p95_ms, cpu.max_ms)
        } else {
            let r = self.render_stats();
            (r.p50_ms, r.p95_ms, r.max_ms)
        };

        let phase_ms: Vec<(String, f64)> = PHASE_NAMES
            .iter()
            .map(|&name| {
                let p50 = phase_map.get(name).map_or(0.0, |s| s.p50_ms);
                (name.to_owned(), p50)
            })
            .collect();

        let gpu_passes_ms: Vec<(String, f64)> = telemetry
            .gpu_passes_ms
            .iter()
            .map(|(name, &ms)| (name.clone(), clean_ms(ms)))
            .collect();

        let rss_mib = read_process_rss_kib().map_or(0.0, |kib| kib as f64 / 1024.0);
        let vram_used_mib = telemetry
            .device_memory
            .map(|m| m.usage_bytes as f64 / (1024.0 * 1024.0));
        let vram_budget_mib = telemetry
            .device_memory
            .map(|m| m.budget_bytes as f64 / (1024.0 * 1024.0));

        let mut notices: Vec<(String, [f32; 4])> = Vec::new();
        if let Some(ref cfg_err) = telemetry.config_error {
            if !cfg_err.trim().is_empty() {
                notices.push((compact_notice("config", cfg_err), NOTICE_ERROR_COLOR));
            }
        }
        for (shader, err) in &telemetry.shader_errors {
            if !err.trim().is_empty() {
                notices.push((
                    compact_notice(&format!("shader {shader}"), err),
                    NOTICE_ERROR_COLOR,
                ));
            }
        }
        if let Some(ref err) = telemetry.plugin_error {
            if !err.trim().is_empty() {
                notices.push((compact_notice("plugin", err), NOTICE_ERROR_COLOR));
            }
        }
        if telemetry.compose_stats.missing_textures > 0 {
            notices.push((
                format!(
                    "missing textures: {}",
                    telemetry.compose_stats.missing_textures
                ),
                NOTICE_WARN_COLOR,
            ));
        }
        if telemetry.plugin_generations_loaded >= MAX_GENERATIONS_WARN {
            notices.push((
                format!(
                    "plugin reloads: {} (restart soon)",
                    telemetry.plugin_generations_loaded
                ),
                NOTICE_WARN_COLOR,
            ));
        }
        push_probe_notices(&telemetry.active_probes, &mut notices);

        PerfHudModel {
            fps: self.fps_at(now),
            frame_p50_ms,
            frame_p95_ms,
            frame_max_ms,
            jank20: self.jank20_count,
            wake_hz: self.wake_hz_at(now),
            phase_ms,
            gpu_passes_ms,
            rss_mib,
            vram_used_mib,
            vram_budget_mib,
            window_count: inputs.window_count,
            gpu_textures: inputs.gpu_textures,
            dmabuf_frames: inputs.dmabuf_frames,
            shm_frames: inputs.shm_frames,
            config_gen: telemetry.config_gen,
            shader_gen: telemetry.shader_gen,
            notices,
        }
    }
}

#[inline]
fn clean_ms(v: f64) -> f64 {
    if v.is_finite() && v >= 0.0 {
        v
    } else {
        0.0
    }
}

fn sanitize_pass_map(raw: BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    raw.into_iter().map(|(k, v)| (k, clean_ms(v))).collect()
}

fn compute_phase_stats(values: &mut [f64]) -> PhaseStats {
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

fn push_latency_sample(ring: &mut VecDeque<f64>, ms: f64) {
    if !ms.is_finite() || ms < 0.0 {
        return;
    }
    if ring.len() >= LATENCY_CAPACITY {
        ring.pop_front();
    }
    ring.push_back(ms);
}

fn compute_latency_stats(ring: &VecDeque<f64>) -> LatencyStats {
    if ring.is_empty() {
        return LatencyStats::default();
    }
    let mut values: Vec<f64> = ring.iter().copied().collect();
    values.sort_by(f64::total_cmp);
    let len = values.len();
    LatencyStats {
        p50_ms: nearest_rank_percentile(&values, 50, 100),
        p95_ms: nearest_rank_percentile(&values, 95, 100),
        max_ms: values[len - 1],
        sample_count: len,
    }
}

fn compact_notice(prefix: &str, detail: &str) -> String {
    let first_line = detail
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("error");
    let mut out = format!("{prefix}: {first_line}");
    const MAX_BYTES: usize = 120;
    if out.len() > MAX_BYTES {
        let mut end = MAX_BYTES - 3;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str("...");
    }
    out
}

/// Append one notice per active probe, most severe first, capped at [`MAX_PROBE_NOTICES`].
fn push_probe_notices(probes: &[ProbeStatus], notices: &mut Vec<(String, [f32; 4])>) {
    let mut active: Vec<&ProbeStatus> = probes.iter().filter(|p| p.active).collect();
    // Stable sort: registration order is kept within one severity.
    active.sort_by_key(|p| match p.severity {
        ProbeSeverity::Error => 0,
        ProbeSeverity::Warn => 1,
        ProbeSeverity::Info => 2,
    });
    for probe in active.iter().take(MAX_PROBE_NOTICES) {
        let color = match probe.severity {
            ProbeSeverity::Error => NOTICE_ERROR_COLOR,
            ProbeSeverity::Warn => NOTICE_WARN_COLOR,
            ProbeSeverity::Info => NOTICE_INFO_COLOR,
        };
        let text = if probe.label.trim().is_empty() {
            &probe.id
        } else {
            &probe.label
        };
        notices.push((compact_notice("probe", text), color));
    }
    if let Some(hidden) = active.get(MAX_PROBE_NOTICES..).filter(|h| !h.is_empty()) {
        notices.push((format!("+{} more probes", hidden.len()), NOTICE_WARN_COLOR));
    }
}

/// Push a monotonically ordered timestamp into a bounded 1-second tick deque.
fn push_tick(ticks: &mut VecDeque<Instant>, now: Instant, max_len: usize) {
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
    if ticks.len() >= max_len {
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
#[cfg(any(target_os = "linux", test))]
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

/// Read cumulative process CPU time (user + system) in milliseconds via
/// `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)`.
#[cfg(unix)]
#[must_use]
pub fn read_process_cpu_ms() -> Option<f64> {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: `ts` points to a valid writable `libc::timespec`; `clock_gettime` initializes all
    // fields when it returns 0.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, ts.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `clock_gettime` returned 0, confirming `ts` is initialized.
    let ts = unsafe { ts.assume_init() };
    if ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return None;
    }
    let ms = (ts.tv_sec as f64) * 1000.0 + (ts.tv_nsec as f64) / 1_000_000.0;
    ms.is_finite().then_some(ms)
}

/// Fallback process CPU time reader on non-Unix platforms.
#[cfg(not(unix))]
#[must_use]
pub fn read_process_cpu_ms() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    impl FramePhases {
        /// Alias for [`Self::cpu_work_ms`] (sum of all non-acquire CPU work phases; use
        /// [`Self::wall_ms`] when swapchain `acquire_ms` should be included).
        pub(crate) fn total_ms(&self) -> f64 {
            self.cpu_work_ms()
        }
    }

    impl StageDiagnostics {
        /// Number of diagnostic events currently retained in the ring buffer (`0..=64`).
        pub(crate) fn len(&self) -> usize {
            self.events.len()
        }

        /// Whether the diagnostic event ring buffer is empty.
        pub(crate) fn is_empty(&self) -> bool {
            self.events.is_empty()
        }
    }

    impl StageMetrics {
        /// Convenience wrapper recording a [`Duration`] in milliseconds into the render-time window.
        pub(crate) fn record_frame(&mut self, frame_duration: Duration) {
            self.record_render_ms(frame_duration.as_secs_f64() * 1000.0);
        }

        /// Record a frame presentation timestamp for total frame count and rolling 1-second FPS.
        pub(crate) fn record_frame_tick(&mut self, now: Instant) {
            self.total_frames = self.total_frames.saturating_add(1);
            push_tick(&mut self.frame_ticks, now, MAX_FRAME_TICKS);
        }

        /// Record both a frame presentation tick and its CPU render duration in one call.
        pub(crate) fn record_rendered_frame(&mut self, now: Instant, render_duration: Duration) {
            self.record_frame(render_duration);
            self.record_frame_tick(now);
        }

        /// Record a frame rendered on a specific output so multi-output setups report per-output
        /// refresh FPS (the max across active outputs) instead of summing outputs together.
        pub(crate) fn record_output_frame(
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
            push_tick(ticks, now, MAX_FRAME_TICKS);
        }

        /// Total frames rendered across all outputs since startup.
        pub(crate) const fn total_frames(&self) -> u64 {
            self.total_frames
        }

        /// Number of legacy render-time samples currently held in the rolling ring buffer (`0..=120`).
        pub(crate) const fn sample_count(&self) -> usize {
            self.render_len
        }

        /// Number of 7-phase samples currently held in the rolling ring buffer (`0..=512`).
        pub(crate) fn phase_sample_count(&self) -> usize {
            self.phase_samples.len()
        }

        /// Count of frames with `dt_ms > 20.0` since startup or last `sample_frames(reset=true)`.
        pub(crate) const fn jank20_count(&self) -> u64 {
            self.jank20_count
        }

        /// Worst-frame attribution (highest `cpu_work_ms`) since startup or last reset.
        pub(crate) const fn worst_frame(&self) -> Option<WorstFrame> {
            self.worst_frame
        }

        /// Build a complete [`InspectSnapshot`] as of `Instant::now()` with default M5 telemetry.
        pub(crate) fn snapshot(&self, inputs: InspectInputs) -> InspectSnapshot {
            self.snapshot_with_telemetry(inputs, InspectTelemetry::default())
        }

        /// Build a complete [`InspectSnapshot`] evaluated at an explicit `now` instant with default
        /// M5 telemetry.
        pub(crate) fn snapshot_at(&self, now: Instant, inputs: InspectInputs) -> InspectSnapshot {
            self.snapshot_at_with_telemetry(now, inputs, InspectTelemetry::default())
        }
    }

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
    fn real_process_rss_kib_and_cpu_ms_are_readable_on_unix() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let rss = read_process_rss_kib().expect("RSS should be readable on Linux/macOS");
            assert!(rss > 0, "expected positive RSS KiB, got {rss}");
        }
        #[cfg(unix)]
        {
            let cpu = read_process_cpu_ms().expect("process CPU ms should be readable on Unix");
            assert!(cpu.is_finite() && cpu >= 0.0, "got cpu_ms={cpu}");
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
        assert_eq!(val["jank20_count"].as_u64(), Some(0));
        assert!(val["phases"].is_object());
        for phase in PHASE_NAMES {
            assert!(val["phases"][phase].is_object(), "missing phase {phase}");
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(val["rss_kib"].as_u64().unwrap_or(0) > 0);
    }

    #[test]
    fn seven_phase_percentiles_jank_worst_frame_and_reset() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);

        // Record 100 frames with ascending phase durations + 3 jank frames (`dt_ms > 20.0`).
        for i in 1..=100u64 {
            let f = i as f64;
            let phases = FramePhases {
                tick_ms: f * 0.1,
                providers_ms: f * 0.2,
                hud_build_ms: f * 0.05,
                acquire_ms: 8.0, // vsync wait excluded from cpu_work_ms
                compose_ms: f * 0.5,
                present_ms: f * 0.05,
                gpu_release_ms: f * 0.1,
                dt_ms: if i > 97 { 25.0 } else { 16.0 },
                after_idle: false,
                refresh_ms: 0.0,
            };
            // Verify cpu_work_ms excludes acquire_ms while wall_ms includes it.
            assert!((phases.cpu_work_ms() - f).abs() < 1e-9);
            assert!((phases.total_ms() - f).abs() < 1e-9);
            assert!((phases.wall_ms() - (f + 8.0)).abs() < 1e-9);

            metrics.record_output_frame_phases(
                OutputId(1),
                t0 + Duration::from_millis(i * 16),
                phases,
            );
        }

        assert_eq!(metrics.phase_sample_count(), 100);
        assert_eq!(metrics.jank20_count(), 3);

        let phases = metrics.phase_stats();
        assert_eq!(phases.len(), 7);
        let compose = phases["compose"];
        assert!((compose.p50_ms - 25.0).abs() < 1e-9);
        assert!((compose.p95_ms - 47.5).abs() < 1e-9);
        assert!((compose.max_ms - 50.0).abs() < 1e-9);
        assert!((compose.avg_ms - 25.25).abs() < 1e-9);

        let acquire = phases["acquire"];
        assert!((acquire.p50_ms - 8.0).abs() < 1e-9);
        assert!((acquire.max_ms - 8.0).abs() < 1e-9);

        let worst = metrics.worst_frame().expect("worst frame recorded");
        assert_eq!(worst.frame_index, 100);
        assert!((worst.cpu_work_ms - 100.0).abs() < 1e-9);

        // sample_frames(reset=false, include_raw=true) returns full ring without clearing.
        let dump = metrics.sample_frames(false, true);
        assert_eq!(dump.sample_count, 100);
        assert_eq!(dump.capacity, SAMPLE_CAPACITY);
        assert_eq!(dump.jank20_count, 3);
        assert_eq!(dump.raw.as_ref().map(Vec::len), Some(100));
        assert!(!dump.reset);

        // sample_frames(reset=true, include_raw=false) returns summary, omits raw, and clears ring.
        let cleared = metrics.sample_frames(true, false);
        assert_eq!(cleared.sample_count, 100);
        assert!(cleared.reset);
        assert!(cleared.raw.is_none());

        assert_eq!(metrics.phase_sample_count(), 0);
        assert_eq!(metrics.jank20_count(), 0);
        assert_eq!(metrics.worst_frame(), None);
        let after = metrics.sample_frames(false, true);
        assert_eq!(after.sample_count, 0);
        assert_eq!(after.raw, Some(Vec::new()));
        assert_eq!(after.worst_frame, None);
    }

    #[test]
    fn phase_ring_caps_at_sample_capacity_and_sanitizes_non_finite() {
        let mut metrics = StageMetrics::new();
        let total = SAMPLE_CAPACITY + 25;
        for i in 0..total {
            metrics.record_frame_phases(FramePhases {
                tick_ms: if i == total - 3 { f64::NAN } else { 1.0 },
                providers_ms: if i == total - 2 { -5.0 } else { 2.0 },
                hud_build_ms: if i == total - 1 { f64::INFINITY } else { 0.5 },
                acquire_ms: 0.25,
                compose_ms: 3.0,
                present_ms: 0.25,
                gpu_release_ms: 0.1,
                dt_ms: 16.0,
                after_idle: false,
                refresh_ms: 0.0,
            });
        }
        assert_eq!(metrics.phase_sample_count(), SAMPLE_CAPACITY);
        let dump = metrics.sample_frames(false, true);
        let raw = dump.raw.expect("raw samples");
        assert_eq!(raw.len(), SAMPLE_CAPACITY);
        assert_eq!(
            raw.first().unwrap().frame_index,
            26,
            "ring should evict the oldest 25 samples"
        );
        assert_eq!(raw.last().unwrap().frame_index, total as u64);
        for (_, stats) in metrics.phase_stats() {
            assert!(stats.p50_ms.is_finite());
            assert!(stats.p95_ms.is_finite());
            assert!(stats.max_ms.is_finite());
            assert!(stats.avg_ms.is_finite());
        }
    }

    #[test]
    fn idle_pause_frames_do_not_count_as_jank_or_skew_dt_stats() {
        let mut metrics = StageMetrics::new();
        // Fast 1 ms frame woken after a 500 ms idle pause: not jank, excluded from continuous dt.
        metrics.record_frame_phases(FramePhases {
            tick_ms: 0.2,
            providers_ms: 0.2,
            hud_build_ms: 0.1,
            acquire_ms: 0.1,
            compose_ms: 0.3,
            present_ms: 0.1,
            gpu_release_ms: 0.0,
            dt_ms: 500.0,
            after_idle: true,
            refresh_ms: 0.0,
        });
        assert_eq!(metrics.jank20_count(), 0);
        // Continuous 16 ms frame contributes to dt percentiles.
        metrics.record_frame_phases(FramePhases {
            compose_ms: 2.0,
            dt_ms: 16.0,
            after_idle: false,
            ..FramePhases::default()
        });
        let dump = metrics.sample_frames(false, false);
        assert_eq!(dump.jank20_count, 0);
        assert!((dump.dt.max_ms - 16.0).abs() < 1e-9);
        // An isolated idle-woken frame whose actual render work exceeds 20 ms STILL counts as jank.
        metrics.record_frame_phases(FramePhases {
            compose_ms: 25.0,
            dt_ms: 500.0,
            after_idle: true,
            ..FramePhases::default()
        });
        assert_eq!(metrics.jank20_count(), 1);
    }

    #[test]
    fn wake_hz_tracks_rolling_window_and_decays_to_zero() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);
        assert_eq!(metrics.wake_hz_at(t0), 0.0);

        for i in 0..10u64 {
            metrics.record_wake(t0 + Duration::from_millis(i * 100));
        }
        assert!((metrics.wake_hz_at(t0 + Duration::from_millis(950)) - 10.0).abs() < 1e-9);
        assert_eq!(metrics.wake_hz_at(t0 + Duration::from_millis(2000)), 0.0);
    }

    #[test]
    fn build_perf_hud_model_and_extended_snapshot_populate_vram_and_notices() {
        let t0 = Instant::now();
        let mut metrics = StageMetrics::with_start(t0);
        let mut t = t0;
        for i in 0..10u64 {
            metrics.record_wake(t);
            metrics.record_output_frame_phases(
                OutputId(1),
                t,
                FramePhases {
                    tick_ms: 0.4,
                    providers_ms: 0.8,
                    hud_build_ms: 0.3,
                    acquire_ms: 5.0,
                    compose_ms: 1.5 + (i as f64) * 0.1,
                    present_ms: 0.2,
                    gpu_release_ms: 0.1,
                    dt_ms: if i == 5 { 24.0 } else { 16.0 },
                    after_idle: false,
                    refresh_ms: 0.0,
                },
            );
            t += Duration::from_millis(16);
        }
        let now = t - Duration::from_millis(16);

        let inputs = InspectInputs {
            window_count: 5,
            output_count: 2,
            workspace_count: 3,
            gpu_textures: 9,
            dmabuf_frames: 120,
            shm_frames: 14,
            ..InspectInputs::default()
        };
        let mut gpu_passes_ms = BTreeMap::new();
        gpu_passes_ms.insert("world".to_owned(), 1.25);
        gpu_passes_ms.insert("hud".to_owned(), 0.35);
        let mut shader_errors = BTreeMap::new();
        shader_errors.insert(
            "shapes".to_owned(),
            format!(
                "┌─ stage_shapes.wgsl:42:7 expected `;` {}\nsecond line",
                "─".repeat(80)
            ),
        );
        let telemetry = InspectTelemetry {
            compose_stats: ComposeStats {
                draws: 18,
                shape_instances: 64,
                missing_textures: 2,
                ..ComposeStats::default()
            },
            gpu_memory: GpuMemoryStats {
                owned_texture_bytes: 16 * 1024 * 1024,
                total_tracked_bytes: 24 * 1024 * 1024,
                ..GpuMemoryStats::default()
            },
            device_memory: Some(DeviceMemory {
                heap_bytes: 32 * 1024 * 1024 * 1024,
                budget_bytes: 28 * 1024 * 1024 * 1024,
                usage_bytes: 512 * 1024 * 1024,
            }),
            gpu_passes_ms,
            config_gen: 7,
            shader_gen: 4,
            shader_errors,
            config_error: Some("wm.gap must be finite and >= 0".to_owned()),
            ..InspectTelemetry::default()
        };

        let hud = metrics.build_perf_hud_model_at(now, &inputs, &telemetry);
        assert!(hud.fps.is_finite() && hud.fps > 50.0);
        assert!(hud.frame_p50_ms.is_finite() && hud.frame_p50_ms > 0.0);
        assert!(hud.frame_p95_ms >= hud.frame_p50_ms);
        assert!(hud.frame_max_ms >= hud.frame_p95_ms);
        assert_eq!(hud.jank20, 1);
        assert!((hud.wake_hz - 10.0).abs() < 1e-9);
        assert_eq!(hud.phase_ms.len(), 7);
        assert_eq!(hud.gpu_passes_ms.len(), 2);
        assert!(hud.rss_mib.is_finite());
        assert!((hud.vram_used_mib.unwrap() - 512.0).abs() < 1e-6);
        assert!((hud.vram_budget_mib.unwrap() - 28.0 * 1024.0).abs() < 1e-3);
        assert_eq!(hud.window_count, 5);
        assert_eq!(hud.gpu_textures, 9);
        assert_eq!(hud.dmabuf_frames, 120);
        assert_eq!(hud.shm_frames, 14);
        assert_eq!(hud.config_gen, 7);
        assert_eq!(hud.shader_gen, 4);
        assert_eq!(hud.notices.len(), 3);
        assert!(hud.notices[0].0.starts_with("config: "));
        assert!(hud.notices[1].0.starts_with("shader shapes: "));
        assert!(hud.notices[1].0.ends_with("..."));
        assert!(hud.notices[1].0.len() <= 120);
        assert_eq!(hud.notices[2].0, "missing textures: 2");

        // Snapshot with telemetry carries VRAM, generations, errors, and compose/GPU memory stats.
        let snap = metrics.snapshot_at_with_telemetry(now, inputs, telemetry);
        assert_eq!(snap.vram_usage_bytes, Some(512 * 1024 * 1024));
        assert_eq!(snap.vram_budget_bytes, Some(28 * 1024 * 1024 * 1024));
        assert_eq!(snap.vram_heap_bytes, Some(32 * 1024 * 1024 * 1024));
        assert_eq!(snap.config_gen, 7);
        assert_eq!(snap.shader_gen, 4);
        assert_eq!(snap.compose_stats.draws, 18);
        assert_eq!(snap.gpu_memory.total_tracked_bytes, 24 * 1024 * 1024);
        assert_eq!(snap.shader_errors.len(), 1);
        assert!(snap.config_error.is_some());
        #[cfg(target_os = "linux")]
        assert!(snap.host_mem_available_bytes.unwrap_or(0) > 0);
    }

    fn probe(id: &str, severity: ProbeSeverity, active: bool) -> ProbeStatus {
        ProbeStatus {
            id: id.to_owned(),
            active,
            label: format!("{id} label"),
            severity,
            trigger_count: 1,
            last_error: None,
        }
    }

    #[test]
    fn inspect_snapshot_carries_plugin_template_and_probe_fields() {
        let metrics = StageMetrics::new();
        let empty = serde_json::to_value(metrics.snapshot(InspectInputs::default())).unwrap();
        assert_eq!(empty["plugin_gen"], 0);
        assert_eq!(empty["plugin_generations_loaded"], 0);
        assert!(empty["plugin_error"].is_null());
        assert_eq!(empty["template_count"], 0);
        assert_eq!(empty["active_probes"], serde_json::json!([]));

        let snap = metrics.snapshot_with_telemetry(
            InspectInputs::default(),
            InspectTelemetry {
                plugin_gen: 5,
                plugin_generations_loaded: 4,
                plugin_error: Some("rolled back".to_owned()),
                template_count: 2,
                active_probes: vec![probe("p1", ProbeSeverity::Error, true)],
                ..InspectTelemetry::default()
            },
        );
        let val = serde_json::to_value(snap).unwrap();
        assert_eq!(val["plugin_gen"], 5);
        assert_eq!(val["plugin_generations_loaded"], 4);
        assert_eq!(val["plugin_error"], "rolled back");
        assert_eq!(val["template_count"], 2);
        assert_eq!(val["active_probes"][0]["id"], "p1");
        assert_eq!(val["active_probes"][0]["severity"], "error");
    }

    #[test]
    fn perf_hud_notices_cover_plugin_errors_reload_warning_and_probes() {
        let metrics = StageMetrics::new();
        let notices = |telemetry: InspectTelemetry| {
            metrics
                .build_perf_hud_model(&InspectInputs::default(), &telemetry)
                .notices
        };
        assert!(notices(InspectTelemetry::default()).is_empty());
        assert!(notices(InspectTelemetry {
            plugin_error: Some("  ".to_owned()),
            plugin_generations_loaded: MAX_GENERATIONS_WARN - 1,
            active_probes: vec![probe("idle", ProbeSeverity::Error, false)],
            ..InspectTelemetry::default()
        })
        .is_empty());

        let got = notices(InspectTelemetry {
            plugin_error: Some("bad abi\nbacktrace".to_owned()),
            plugin_generations_loaded: MAX_GENERATIONS_WARN,
            active_probes: vec![
                probe("i", ProbeSeverity::Info, true),
                probe("w1", ProbeSeverity::Warn, true),
                probe("off", ProbeSeverity::Error, false),
                probe("e", ProbeSeverity::Error, true),
                probe("w2", ProbeSeverity::Warn, true),
            ],
            ..InspectTelemetry::default()
        });
        let want: Vec<(String, [f32; 4])> = [
            ("plugin: bad abi", NOTICE_ERROR_COLOR),
            ("plugin reloads: 256 (restart soon)", NOTICE_WARN_COLOR),
            ("probe: e label", NOTICE_ERROR_COLOR),
            ("probe: w1 label", NOTICE_WARN_COLOR),
            ("probe: w2 label", NOTICE_WARN_COLOR),
            ("probe: i label", NOTICE_INFO_COLOR),
        ]
        .map(|(t, c)| (t.to_owned(), c))
        .to_vec();
        assert_eq!(got, want);

        let many = notices(InspectTelemetry {
            active_probes: (0..MAX_PROBE_NOTICES + 3)
                .map(|i| probe(&format!("p{i}"), ProbeSeverity::Info, true))
                .collect(),
            ..InspectTelemetry::default()
        });
        assert_eq!(many.len(), MAX_PROBE_NOTICES + 1);
        assert_eq!(many[MAX_PROBE_NOTICES].0, "+3 more probes");
    }

    #[test]
    fn stage_diagnostics_ring_buffer_cap_notice_lifecycle_and_inspect_json() {
        let mut diag = StageDiagnostics::new(Some("/tmp/state/stage-rs-stage.log".to_owned()));
        assert!(diag.is_empty());
        assert_eq!(diag.log_path(), Some("/tmp/state/stage-rs-stage.log"));
        assert_eq!(diag.last_error(), None);
        assert_eq!(diag.notice(), None);

        // Push 80 events (> 64 cap) and verify FIFO eviction keeps seq 17..=80.
        for i in 1..=80u64 {
            let level = if i == 75 { "error" } else { "info" };
            let seq = diag.record_at(1_000 + i, level, "repo", format!("event #{i}"));
            assert_eq!(seq, i);
        }
        assert_eq!(diag.len(), DIAGNOSTIC_EVENT_CAPACITY);
        let events = diag.recent_events();
        assert_eq!(events.first().unwrap().seq, 17);
        assert_eq!(events.last().unwrap().seq, 80);
        assert_eq!(diag.last_error(), Some("event #75"));

        // Transient HUD notice lifecycle (event-driven, zero timers).
        diag.record_action_error(
            "repo",
            "REPO ERR: this label is intentionally much longer than 28 chars",
            "refusing home dir",
        );
        assert_eq!(diag.last_error(), Some("refusing home dir"));
        let (pill, color) = diag.notice().expect("transient notice must be active");
        assert!(pill.chars().count() <= MAX_TRANSIENT_NOTICE_CHARS);
        assert!(pill.ends_with('…'));
        assert_eq!(color, NOTICE_ACTION_ERROR_COLOR);
        assert!(diag.clear_notice(), "first clear_notice returns true");
        assert_eq!(diag.notice(), None);
        assert!(!diag.clear_notice(), "second clear_notice returns false");

        // InspectSnapshot serializes diagnostic fields and deserializes cleanly from legacy JSON.
        let metrics = StageMetrics::new();
        let snap = metrics.snapshot_with_telemetry(
            InspectInputs::default(),
            InspectTelemetry {
                log_path: diag.log_path().map(str::to_owned),
                last_error: diag.last_error().map(str::to_owned),
                recent_events: diag.recent_events(),
                ..InspectTelemetry::default()
            },
        );
        let mut json = serde_json::to_value(&snap).expect("serialize InspectSnapshot");
        assert_eq!(json["log_path"], "/tmp/state/stage-rs-stage.log");
        assert_eq!(json["last_error"], "refusing home dir");
        assert_eq!(
            json["recent_events"].as_array().unwrap().len(),
            DIAGNOSTIC_EVENT_CAPACITY
        );

        let roundtrip: InspectSnapshot =
            serde_json::from_value(json.clone()).expect("deserialize full InspectSnapshot");
        assert_eq!(roundtrip.log_path, snap.log_path);
        assert_eq!(roundtrip.last_error, snap.last_error);
        assert_eq!(roundtrip.recent_events.len(), DIAGNOSTIC_EVENT_CAPACITY);

        // Backwards-compatibility: strip the new fields and verify #[serde(default)] succeeds.
        let obj = json.as_object_mut().expect("json object");
        obj.remove("log_path");
        obj.remove("last_error");
        obj.remove("recent_events");
        obj.remove("dt_burst");
        obj.remove("overpaced");
        obj.remove("acquire_blocked");
        obj.remove("gated");
        obj.remove("key_to_present");
        obj.remove("cells_to_present");
        let legacy: InspectSnapshot =
            serde_json::from_value(json).expect("legacy InspectSnapshot JSON must deserialize");
        assert_eq!(legacy.log_path, None);
        assert_eq!(legacy.last_error, None);
        assert!(legacy.recent_events.is_empty());
        assert_eq!(legacy.overpaced, 0);
        assert_eq!(legacy.acquire_blocked, 0);
        assert_eq!(legacy.gated, 0);
        assert_eq!(legacy.dt_burst, PhaseStats::default());
        assert_eq!(legacy.key_to_present, LatencyStats::default());
        assert_eq!(legacy.cells_to_present, LatencyStats::default());
    }

    #[test]
    fn pacing_telemetry_tracks_dt_burst_overpaced_acquire_blocked_gated_and_reset() {
        let mut metrics = StageMetrics::new();
        let r60 = 1000.0 / 60.0;
        let r120 = 1000.0 / 120.0;

        // 1. First frame (dt_ms == 0.0): excluded from dt_burst and NOT overpaced.
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 0.2,
            dt_ms: 0.0,
            after_idle: true,
            refresh_ms: r60,
            ..FramePhases::default()
        });
        // 2. Idle wake after 500 ms pause: excluded from dt_burst (> 2*r60), not jank (wall <= 20).
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 0.2,
            dt_ms: 500.0,
            after_idle: true,
            refresh_ms: r60,
            ..FramePhases::default()
        });
        // 3. Normal event-driven streaming frame on 60 Hz: included in dt_burst even with after_idle=true.
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.5,
            acquire_ms: 0.3,
            dt_ms: 16.6,
            after_idle: true,
            refresh_ms: r60,
            ..FramePhases::default()
        });
        // 4. Overpaced double-present + blocked acquire (0.56 ms < 8.33 ms, 25.7 ms > 4.17 ms).
        //    Also wall_ms = 26.7 > 20 -> keeps after_idle jank20 semantics intact!
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 25.7,
            dt_ms: 0.56,
            after_idle: true,
            refresh_ms: r60,
            ..FramePhases::default()
        });
        // 5. 120 Hz output: dt=6.0 ms (>= 4.17 ms -> NOT overpaced, <= 16.67 ms -> IN dt_burst),
        //    acquire=3.0 ms (> 2.08 ms -> acquire_blocked).
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 3.0,
            dt_ms: 6.0,
            after_idle: true,
            refresh_ms: r120,
            ..FramePhases::default()
        });
        // 6. 120 Hz overpaced frame: dt=3.0 ms (< 4.17 ms -> overpaced), acquire=0.2 ms (not blocked).
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 0.2,
            dt_ms: 3.0,
            after_idle: true,
            refresh_ms: r120,
            ..FramePhases::default()
        });
        // 7. 120 Hz 20 ms gap (> 2 * 8.33 = 16.67 ms): excluded from dt_burst.
        metrics.record_frame_phases(FramePhases {
            compose_ms: 1.0,
            acquire_ms: 0.2,
            dt_ms: 20.0,
            after_idle: true,
            refresh_ms: r120,
            ..FramePhases::default()
        });

        metrics.record_gated_redraw();
        metrics.record_gated_redraws(3);

        // dt_burst samples sorted: [0.56, 3.0, 6.0, 16.6] (n=4 -> p50 idx 1 = 3.0, p95/max = 16.6).
        let dump = metrics.sample_frames(false, false);
        assert_eq!(dump.jank20_count, 1, "after_idle wall_ms jank preserved");
        assert_eq!(dump.overpaced, 2, "0.56ms@60Hz + 3.0ms@120Hz");
        assert_eq!(dump.acquire_blocked, 2, "25.7ms@60Hz + 3.0ms@120Hz");
        assert_eq!(dump.gated, 4);
        assert!((dump.dt_burst.p50_ms - 3.0).abs() < 1e-9);
        assert!((dump.dt_burst.p95_ms - 16.6).abs() < 1e-9);
        assert!((dump.dt_burst.max_ms - 16.6).abs() < 1e-9);
        assert_eq!(
            dump.dt,
            PhaseStats::default(),
            "all frames had after_idle=true"
        );
        assert_eq!(dump.latency_basis, LATENCY_BASIS_QUEUE_PRESENT);

        // InspectSnapshot carries the same counters & percentiles.
        let snap = metrics.snapshot(InspectInputs::default());
        assert_eq!(snap.overpaced, 2);
        assert_eq!(snap.acquire_blocked, 2);
        assert_eq!(snap.gated, 4);
        assert_eq!(snap.dt_burst, dump.dt_burst);

        // sample_frames(reset=true, ...) returns the pre-reset counts and clears them.
        let cleared = metrics.sample_frames(true, false);
        assert_eq!(cleared.overpaced, 2);
        assert_eq!(cleared.acquire_blocked, 2);
        assert_eq!(cleared.gated, 4);
        let after = metrics.sample_frames(false, false);
        assert_eq!(after.overpaced, 0);
        assert_eq!(after.acquire_blocked, 0);
        assert_eq!(after.gated, 0);
        assert_eq!(after.dt_burst, PhaseStats::default());
    }

    #[test]
    fn latency_rings_compute_percentiles_cap_at_64_and_ignore_invalid() {
        let mut metrics = StageMetrics::new();
        assert_eq!(metrics.key_to_present_stats(), LatencyStats::default());
        assert_eq!(metrics.cells_to_present_stats(), LatencyStats::default());

        // Invalid values are ignored.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
            metrics.record_key_to_present_ms(bad);
            metrics.record_cells_to_present_ms(bad);
        }
        assert_eq!(metrics.key_to_present_stats().sample_count, 0);
        assert_eq!(metrics.cells_to_present_stats().sample_count, 0);

        // Push 80 samples (1..=80): ring keeps the newest 64 (17..=80).
        for i in 1..=80u32 {
            metrics.record_key_to_present_ms(f64::from(i));
            metrics.record_cells_to_present_ms(f64::from(i) * 0.5);
        }
        let key = metrics.key_to_present_stats();
        assert_eq!(key.sample_count, LATENCY_CAPACITY);
        // Sorted 17..=80 (64 items): rank 50% = 32 -> idx 31 -> 17+31 = 48;
        // rank 95% = ceil(64*95/100) = 61 -> idx 60 -> 17+60 = 77; max = 80.
        assert!((key.p50_ms - 48.0).abs() < 1e-9);
        assert!((key.p95_ms - 77.0).abs() < 1e-9);
        assert!((key.max_ms - 80.0).abs() < 1e-9);

        let cells = metrics.cells_to_present_stats();
        assert_eq!(cells.sample_count, LATENCY_CAPACITY);
        assert!((cells.p50_ms - 24.0).abs() < 1e-9);
        assert!((cells.p95_ms - 38.5).abs() < 1e-9);
        assert!((cells.max_ms - 40.0).abs() < 1e-9);

        // Exposed in both SampleFramesPayload and InspectSnapshot, cleared on reset.
        let snap = metrics.snapshot(InspectInputs::default());
        assert_eq!(snap.key_to_present, key);
        assert_eq!(snap.cells_to_present, cells);

        let dump = metrics.sample_frames(true, false);
        assert_eq!(dump.key_to_present, key);
        assert_eq!(dump.cells_to_present, cells);
        assert_eq!(metrics.key_to_present_stats(), LatencyStats::default());
        assert_eq!(metrics.cells_to_present_stats(), LatencyStats::default());
    }
}
