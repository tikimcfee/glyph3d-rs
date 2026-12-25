//! Projection of live [`StageMetrics`] and [`InspectTelemetry`] into [`glyph_ui::PerfHudModel`]
//! and severity-ordered HUD notices.

use std::time::Instant;

use glyph_ui::{PerfHudModel, ProbeSeverity, ProbeStatus};

use super::process::read_process_rss_kib;
use super::rings::clean_ms;
use super::tracker::StageMetrics;
use super::types::{InspectInputs, InspectTelemetry, PHASE_NAMES};
use crate::plugin::MAX_GENERATIONS_WARN;

/// Accent sRGB colors for `PerfHudModel::notices`.
pub(super) const NOTICE_ERROR_COLOR: [f32; 4] = [1.0, 0.42, 0.28, 1.0];
pub(super) const NOTICE_WARN_COLOR: [f32; 4] = [0.98, 0.72, 0.36, 1.0];
pub(super) const NOTICE_INFO_COLOR: [f32; 4] = [0.42, 0.74, 1.0, 1.0];

/// Most active probes listed in `PerfHudModel::notices` before the rest collapse into one line.
pub(super) const MAX_PROBE_NOTICES: usize = 4;

impl StageMetrics {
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
            jank20: self.pacing.jank20,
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
