//! Constants and serializable telemetry, frame-phase, and snapshot record types for `metrics`.

use std::collections::BTreeMap;

use glyph_compose::{ComposeStats, GpuMemoryStats};
use glyph_gpu::budget::{self, DeviceMemory};
use glyph_port::StageDiagnosticEvent;
use glyph_ui::ProbeStatus;
use serde::{Deserialize, Serialize};

use super::rings::clean_ms;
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

    pub(super) fn value_for(&self, phase: &str) -> f64 {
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

/// Additive M5 compositor, VRAM, GPU timestamp, and live-reload telemetry folded into
/// [`InspectSnapshot`] and [`glyph_ui::PerfHudModel`].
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
    /// Whether this Stage instance runs with `--stage-isolated` config isolation.
    pub isolated: bool,
    /// Active watched `stage.json` path for this instance, if any.
    pub config_path: Option<String>,
    /// Most recent action/provider error recorded during this session.
    pub last_error: Option<String>,
    /// Recent structured diagnostic events (bounded to [`DIAGNOSTIC_EVENT_CAPACITY`]).
    pub recent_events: Vec<StageDiagnosticEvent>,
    /// Window ID holding input-capture intent (`desk://` pane), even while paused by blur/modal.
    pub input_capture_window: Option<u64>,
    /// Whether input capture is currently in effect on the focused output.
    pub input_capture_active: bool,
    /// Whether viewer-side OS relative mouse lock is currently engaged for the captured stream.
    pub input_capture_relative_mouse: bool,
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
    /// Window ID holding input-capture intent (`desk://` pane), even while paused by blur/modal.
    #[serde(default)]
    pub input_capture_window: Option<u64>,
    /// Whether input capture is currently in effect on the focused output.
    #[serde(default)]
    pub input_capture_active: bool,
    /// Whether viewer-side OS relative mouse lock is currently engaged for the captured stream.
    #[serde(default)]
    pub input_capture_relative_mouse: bool,
}
