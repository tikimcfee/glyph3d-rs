//! Main-thread [`StageMetrics`] tracker and `ControlCommand::{Inspect, SampleFrames}` assembly.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use glyph_gpu::budget;
use glyph_wm::OutputId;

use super::rings::{
    clean_ms, compute_phase_stats, sanitize_pass_map, LatencyRing, PacingCounters, RenderWindow,
    TickWindow, MAX_FRAME_TICKS, MAX_WAKE_TICKS,
};
use super::types::{
    FramePhases, FrameSample, InspectInputs, InspectSnapshot, InspectTelemetry, LatencyStats,
    PhaseStats, RenderStats, SampleFramesPayload, WorstFrame, LATENCY_BASIS_QUEUE_PRESENT,
    PHASE_NAMES, SAMPLE_CAPACITY,
};
use super::{read_process_cpu_ms, read_process_rss_kib};

/// Lightweight, lock-free main-thread runtime telemetry tracker for `glyph-host`.
#[derive(Clone, Debug)]
pub struct StageMetrics {
    started_at: Instant,
    pub(super) render: RenderWindow,
    pub(super) frame_ticks: TickWindow,
    pub(super) output_ticks: HashMap<OutputId, TickWindow>,
    wake_ticks: TickWindow,
    pub(super) phase_samples: VecDeque<FrameSample>,
    phase_seq: u64,
    pub(super) pacing: PacingCounters,
    key_to_present: LatencyRing,
    cells_to_present: LatencyRing,
    pub(super) worst_frame: Option<WorstFrame>,
    pub(super) total_frames: u64,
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
            render: RenderWindow::new(),
            frame_ticks: TickWindow::new(128, MAX_FRAME_TICKS),
            output_ticks: HashMap::new(),
            wake_ticks: TickWindow::new(128, MAX_WAKE_TICKS),
            phase_samples: VecDeque::with_capacity(SAMPLE_CAPACITY),
            phase_seq: 0,
            pacing: PacingCounters::default(),
            key_to_present: LatencyRing::new(),
            cells_to_present: LatencyRing::new(),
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
        self.render.record_ms(render_ms);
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
        self.pacing.record_frame(&clean);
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

    /// Record `count` event-driven redraws deferred by the per-output frame limiter.
    pub fn record_gated_redraws(&mut self, count: u64) {
        self.pacing.record_gated(count);
    }

    /// Record one terminal key/paste/input to `gpu.queue.present()` latency sample (milliseconds).
    /// Non-finite and negative values are ignored.
    pub fn record_key_to_present_ms(&mut self, ms: f64) {
        self.key_to_present.record_ms(ms);
    }

    /// Record one first-unpresented `CELLS` commit to `gpu.queue.present()` latency sample
    /// (milliseconds). Non-finite and negative values are ignored.
    pub fn record_cells_to_present_ms(&mut self, ms: f64) {
        self.cells_to_present.record_ms(ms);
    }

    /// Rolling percentiles (`p50`/`p95`/`max`) over the last [`super::LATENCY_CAPACITY`] key-to-present
    /// samples (queue/present time, not display scanout).
    #[must_use]
    pub fn key_to_present_stats(&self) -> LatencyStats {
        self.key_to_present.stats()
    }

    /// Rolling percentiles (`p50`/`p95`/`max`) over the last [`super::LATENCY_CAPACITY`] cells-to-present
    /// samples (queue/present time, not display scanout).
    #[must_use]
    pub fn cells_to_present_stats(&self) -> LatencyStats {
        self.cells_to_present.stats()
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
            .or_insert_with(|| TickWindow::new(128, MAX_FRAME_TICKS));
        ticks.push(now);
        self.record_frame_phases(clean);
    }

    /// Record one event-loop wakeup timestamp for rolling 1-second `wake_hz` telemetry.
    pub fn record_wake(&mut self, now: Instant) {
        self.wake_ticks.push(now);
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
                .map(|ticks| ticks.fps_at(now))
                .fold(0.0_f64, f64::max);
        }
        self.frame_ticks.fps_at(now)
    }

    /// Rolling 1-second event-loop wake frequency (wakes/sec) ending at `now`.
    #[must_use]
    pub fn wake_hz_at(&self, now: Instant) -> f64 {
        self.wake_ticks.wake_hz_at(now)
    }

    /// Compute nearest-rank p50, p95, max, and average render duration over legacy buffered samples.
    #[must_use]
    pub fn render_stats(&self) -> RenderStats {
        self.render.stats()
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
    pub(super) fn aggregate_phase_stats(&self) -> (PhaseStats, PhaseStats, PhaseStats) {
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
            jank20_count: self.pacing.jank20,
            phases,
            cpu_work,
            wall_time,
            dt,
            dt_burst,
            overpaced: self.pacing.overpaced,
            acquire_blocked: self.pacing.acquire_blocked,
            gated: self.pacing.gated,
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
            self.pacing.reset();
            self.key_to_present.clear();
            self.cells_to_present.clear();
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
            jank20_count: self.pacing.jank20,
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
            last_error: telemetry.last_error,
            recent_events: telemetry.recent_events,
            dt_burst: self.dt_burst_stats(),
            overpaced: self.pacing.overpaced,
            acquire_blocked: self.pacing.acquire_blocked,
            gated: self.pacing.gated,
            key_to_present: self.key_to_present_stats(),
            cells_to_present: self.cells_to_present_stats(),
            input_capture_window: telemetry.input_capture_window,
            input_capture_active: telemetry.input_capture_active,
            input_capture_relative_mouse: telemetry.input_capture_relative_mouse,
        }
    }
}
