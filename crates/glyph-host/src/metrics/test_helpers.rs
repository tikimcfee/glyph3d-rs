//! Test-only convenience accessors and fixture builders for `metrics` unit tests.

use std::time::{Duration, Instant};

use glyph_ui::{ProbeSeverity, ProbeStatus};
use glyph_wm::OutputId;

use super::diagnostics::StageDiagnostics;
use super::rings::{TickWindow, MAX_FRAME_TICKS};
use super::tracker::StageMetrics;
use super::types::{FramePhases, InspectInputs, InspectSnapshot, InspectTelemetry, WorstFrame};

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

    /// Record one event-driven redraw deferred by the per-output frame limiter.
    pub(crate) fn record_gated_redraw(&mut self) {
        self.record_gated_redraws(1);
    }

    /// Record a frame presentation timestamp for total frame count and rolling 1-second FPS.
    pub(crate) fn record_frame_tick(&mut self, now: Instant) {
        self.total_frames = self.total_frames.saturating_add(1);
        self.frame_ticks.push(now);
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
            .or_insert_with(|| TickWindow::new(128, MAX_FRAME_TICKS));
        ticks.push(now);
    }

    /// Total frames rendered across all outputs since startup.
    pub(crate) const fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Number of legacy render-time samples currently held in the rolling ring buffer (`0..=120`).
    pub(crate) const fn sample_count(&self) -> usize {
        self.render.len()
    }

    /// Number of 7-phase samples currently held in the rolling ring buffer (`0..=512`).
    pub(crate) fn phase_sample_count(&self) -> usize {
        self.phase_samples.len()
    }

    /// Count of frames with `dt_ms > 20.0` since startup or last `sample_frames(reset=true)`.
    pub(crate) const fn jank20_count(&self) -> u64 {
        self.pacing.jank20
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

pub(super) fn probe(id: &str, severity: ProbeSeverity, active: bool) -> ProbeStatus {
    ProbeStatus {
        id: id.to_owned(),
        active,
        label: format!("{id} label"),
        severity,
        trigger_count: 1,
        last_error: None,
    }
}
