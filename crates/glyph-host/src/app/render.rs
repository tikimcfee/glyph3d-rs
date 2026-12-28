//! Drawing a frame: provider pixel uploads and glyph-atlas lifecycle (`atlas`), swapchain
//! acquire preflight and recovery (`acquire`), per-output window preparation and presentation
//! forward pass (`prepare`), swapchain render/present, and atomic PNG capture.

mod acquire;
mod atlas;
mod prepare;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Instant;

use glyph_compose::{ComposeFrame, HudLayerDraw, StageTarget};
use glyph_wm::{OutputId, WindowId};

use super::templates::consume_probe_redraw_gate;
use super::StageApp;
use crate::live_config::reject_symlink_leaf;
use crate::metrics::FramePhases;
use crate::providers::HostProvider;
use crate::screens::default_camera_for_viewport;

use self::acquire::classify_surface_acquire;
#[cfg(test)]
pub(super) use self::acquire::{
    begin_output_render, handle_acquire_failure, AcquireOutcome, AcquireRecovery,
    MAX_ACQUIRE_RECONFIGURE_RETRIES,
};
#[cfg(test)]
pub(super) use self::atlas::{ATLAS_REBUILD_UNDER_SCENE_EVERY, ATLAS_TICKS_WITHOUT_FRAME};
pub(super) use self::prepare::{
    apply_terminal_color_overrides, BuiltHudLayer, CachedTitleBar, PreparedWindow,
};

pub(super) fn verify_capture_target_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("capture path cannot be empty".to_owned());
    }
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(format!("invalid capture path {}", path.display()));
    };
    if base_name.is_empty() {
        return Err(format!("invalid capture path {}", path.display()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_trusted_output_parent(parent, "capture")?;
    }
    reject_symlink_leaf(path, "capture")
}

pub(super) fn write_png_atomic(
    path: &Path,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<u64, String> {
    verify_capture_target_path(path)?;
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("RGBA readback size mismatch for {width}x{height}"))?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    img.write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    let bytes = encoded.into_inner();
    local_sock::write_atomic(path, &bytes)
        .map_err(|e| format!("failed writing capture {}: {e}", path.display()))?;
    Ok(bytes.len() as u64)
}

/// Output of the shared preflight + presentation forward pass prelude executed by `render_output`
/// and headless present / acquire-failure test entry points.
struct PreparedOutputFrame {
    prepared: Vec<PreparedWindow>,
    world_active: bool,
    built_huds: Vec<BuiltHudLayer>,
    elapsed: f32,
    hud_build_ms: f64,
    reconfigure_before_acquire: bool,
}

/// Per-frame render/present phase timings handed from `render_output` (or headless present test
/// entry points) into [`StageApp::finish_presented_output`].
#[derive(Clone, Copy)]
pub(super) struct PresentPhaseTimings {
    hud_build_ms: f64,
    acquire_ms: f64,
    compose_ms: f64,
    present_ms: f64,
}

impl StageApp {
    pub(super) fn capture_output_png(
        &mut self,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        self.capture_output_png_inner(None, output_id, path_str)
    }

    #[cfg(test)]
    pub(super) fn capture_output_png_with_gpu(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        self.capture_output_png_inner(Some(gpu), output_id, path_str)
    }

    fn capture_output_png_inner(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        let target_out = output_id
            .or(self.wm.seat.active_output)
            .or_else(|| self.screens.output_ids().first().copied())
            .ok_or_else(|| "no active output available for capture".to_owned())?;
        // Validate output and GPU readiness BEFORE creating any parent directories on disk.
        let (width, height, scale_factor, camera) = {
            let Some(out) = self.wm.outputs.get(&target_out) else {
                return Err(format!("unknown output {}", target_out.0));
            };
            if let Some(scr) = self.screens.get(target_out) {
                let (pw, ph) = scr.physical_size();
                (pw.max(1), ph.max(1), scr.scale_factor.max(0.5), scr.camera)
            } else {
                let sf = out.scale_factor.max(0.5);
                (
                    (out.logical_size.0 * sf).round().max(1.0) as u32,
                    (out.logical_size.1 * sf).round().max(1.0) as u32,
                    sf,
                    default_camera_for_viewport(out.logical_size),
                )
            }
        };
        if gpu_override.or(self.gpu.as_ref()).is_none() || self.compositor.is_none() {
            return Err("GPU compositor not initialized".to_owned());
        }

        let path = PathBuf::from(path_str);
        verify_capture_target_path(&path)?;

        #[cfg(test)]
        if let Some(gpu) = gpu_override {
            self.sync_text_render_config_with_gpu(gpu);
        } else {
            self.sync_text_render_config();
        }
        #[cfg(not(test))]
        self.sync_text_render_config();

        let (prepared, world_active, built_huds) = self.run_presentation_forward_pass(target_out);
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let drag_hint = self.drag.drag_hint_for_output(target_out, &self.wm);
        let clear_color = self.live_config.compose.clear_color;

        let closing_ghosts = self.closing_ghosts.draws_for_output(target_out);
        let window_draws = Self::build_window_draws(
            &prepared,
            &closing_ghosts,
            self.live_config.theme.bg_panel.0,
            self.live_config.terminal.unfocused_hollow_cursor,
        );
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.as_ref(),
            })
            .collect();
        let floor_grid_alpha = self.floor_grid_alpha_for_output(target_out);
        let hovered_empty = self
            .outputs
            .get(&target_out)
            .and_then(|o| o.overview_hovered_empty_ws);
        let world_empty_slots = self.collect_world_empty_slots(target_out, hovered_empty);
        let cursor_trails: Vec<glyph_compose::CursorTrailDraw> = self
            .outputs
            .get(&target_out)
            .and_then(|o| o.cursor_trail.active_draw())
            .into_iter()
            .collect();
        let compose_frame = ComposeFrame {
            output_id: target_out,
            camera,
            clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };
        let (Some(gpu), Some(compositor)) =
            (gpu_override.or(self.gpu.as_ref()), self.compositor.as_mut())
        else {
            return Err("GPU compositor not initialized".to_owned());
        };
        compositor.set_floor_grid_alpha(floor_grid_alpha);
        compositor.set_world_empty_slots(world_empty_slots);
        compositor.set_cursor_trails(cursor_trails);
        let world_field = &mut self.world_field;
        let rgba = compositor.try_render_to_rgba_scaled_with_bg(
            gpu,
            width,
            height,
            scale_factor,
            &compose_frame,
            |tex, cv, dv, fmt, w, h| {
                world_active && world_field.render_into(gpu, tex, cv, dv, fmt, w, h, elapsed)
            },
        )?;
        let bytes = write_png_atomic(&path, width, height, rgba)?;
        // Clear pending latency stamps for the terminals drawn in this capture without recording
        // PNG-encode time into swapchain queue-present latency rings.
        self.record_presented_terminal_latencies(&prepared, Instant::now(), false);
        Ok(serde_json::json!({
            "output_id": target_out.0,
            "path": path.display().to_string(),
            "width": width,
            "height": height,
            "scale_factor": scale_factor,
            "bytes": bytes,
        }))
    }

    /// Shared preflight + render-time animation step + presentation forward pass prelude executed
    /// by `render_output` and headless present / acquire-failure test entry points.
    fn prepare_output_frame(
        &mut self,
        output_id: OutputId,
        render_now: Instant,
    ) -> Option<PreparedOutputFrame> {
        let preflight = self.render_output_preflight(output_id)?;
        let _ = self.screens.reconcile_native_fullscreen_exit(output_id);
        // Step animated poses right before drawing `output_id` (real VSync-to-VSync `dt`, never
        // `AboutToWait` `dt ≈ 1 ms` right after the previous present).
        self.step_animations_for_output(output_id, render_now);
        let hud_t0 = Instant::now();
        self.sync_text_render_config();
        let (prepared, world_active, built_huds) = self.run_presentation_forward_pass(output_id);
        self.observe_cursor_trail_for_output(output_id, &prepared);
        let elapsed = self.start_time.elapsed().as_secs_f32();
        self.store_frame_tables(output_id, &prepared, &built_huds);
        let hud_build_ms = hud_t0.elapsed().as_secs_f64() * 1000.0;
        Some(PreparedOutputFrame {
            prepared,
            world_active,
            built_huds,
            elapsed,
            hud_build_ms,
            reconfigure_before_acquire: preflight.reconfigure_before_acquire,
        })
    }

    pub(super) fn render_output(&mut self, output_id: OutputId) {
        let render_now = Instant::now();
        let Some(PreparedOutputFrame {
            prepared,
            world_active,
            built_huds,
            elapsed,
            hud_build_ms,
            reconfigure_before_acquire,
        }) = self.prepare_output_frame(output_id, render_now)
        else {
            return;
        };

        if self.gpu.is_none() || self.compositor.is_none() {
            self.screens.clear_redraw(output_id);
            return;
        }

        self.apply_pre_acquire_reconfigure(output_id, reconfigure_before_acquire);

        let acquire_t0 = Instant::now();
        let acquired = {
            let Some(screen) = self.screens.get_mut(output_id) else {
                self.screens.clear_redraw(output_id);
                return;
            };
            screen.surface.get_current_texture()
        };
        let frame_tex = match classify_surface_acquire(acquired) {
            Ok(tex) => tex,
            Err(outcome) => {
                self.finish_failed_acquire(output_id, outcome);
                return;
            }
        };
        let acquire_end = Instant::now();
        let acquire_duration = acquire_end.saturating_duration_since(acquire_t0);
        let acquire_ms = acquire_duration.as_secs_f64() * 1000.0;
        self.screens
            .note_output_acquire_completed(output_id, acquire_end, acquire_duration);

        let closing_ghosts = self.closing_ghosts.draws_for_output(output_id);
        let window_draws = Self::build_window_draws(
            &prepared,
            &closing_ghosts,
            self.live_config.theme.bg_panel.0,
            self.live_config.terminal.unfocused_hollow_cursor,
        );
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.as_ref(),
            })
            .collect();

        let floor_grid_alpha = self.floor_grid_alpha_for_output(output_id);
        let hovered_empty = self
            .outputs
            .get(&output_id)
            .and_then(|o| o.overview_hovered_empty_ws);
        let world_empty_slots = self.collect_world_empty_slots(output_id, hovered_empty);
        let cursor_trails: Vec<glyph_compose::CursorTrailDraw> = self
            .outputs
            .get(&output_id)
            .and_then(|o| o.cursor_trail.active_draw())
            .into_iter()
            .collect();

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            self.screens.clear_redraw(output_id);
            return;
        };
        compositor.set_floor_grid_alpha(floor_grid_alpha);
        compositor.set_world_empty_slots(world_empty_slots);
        compositor.set_cursor_trails(cursor_trails);
        let Some(screen) = self.screens.get_mut(output_id) else {
            self.screens.clear_redraw(output_id);
            return;
        };

        let compose_t0 = Instant::now();
        let color_view = frame_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (width, height) = screen.physical_size();
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &screen.depth_view,
            color_format: screen.config.format,
            width,
            height,
            scale_factor: screen.scale_factor,
        };
        let drag_hint = self.drag.drag_hint_for_output(output_id, &self.wm);
        let compose_frame = ComposeFrame {
            output_id,
            camera: screen.camera,
            clear_color: self.live_config.compose.clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };

        let world_drawn = world_active
            && self.world_field.render_into(
                gpu,
                &frame_tex.texture,
                &color_view,
                &screen.depth_view,
                screen.config.format,
                width,
                height,
                elapsed,
            );
        if world_drawn {
            compositor.render_over_background(gpu, target, &compose_frame);
        } else {
            compositor.render(gpu, target, &compose_frame);
        }
        let compose_ms = compose_t0.elapsed().as_secs_f64() * 1000.0;
        let dump = compositor.inspect_last_plan();

        let present_t0 = Instant::now();
        screen.window.pre_present_notify();
        gpu.queue.present(frame_tex);
        let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;
        self.finish_presented_output(
            output_id,
            Instant::now(),
            &prepared,
            dump,
            PresentPhaseTimings {
                hud_build_ms,
                acquire_ms,
                compose_ms,
                present_ms,
            },
        );
    }

    /// Record terminal `key_to_present` / `cells_to_present` queue-present latencies into
    /// [`crate::metrics::StageMetrics`] for every terminal drawn in `prepared` (when
    /// `record_latencies` is `true`, i.e. a swapchain present rather than a PNG capture), or
    /// clear pending latency stamps when `record_latencies` is `false`.
    pub(super) fn record_presented_terminal_latencies(
        &mut self,
        prepared: &[PreparedWindow],
        presented_at: Instant,
        record_latencies: bool,
    ) {
        for pw in prepared {
            let Some(sid) = self.wm.windows.get(&pw.id).map(|w| w.surface) else {
                continue;
            };
            if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                if record_latencies {
                    let (key_ms, cells_ms) = term.take_presented_latencies(presented_at);
                    if let Some(ms) = key_ms {
                        self.metrics.record_key_to_present_ms(ms);
                    }
                    if let Some(ms) = cells_ms {
                        self.metrics.record_cells_to_present_ms(ms);
                    }
                } else {
                    term.clear_pending_latencies();
                }
            }
        }
    }

    /// Complete post-present bookkeeping for `output_id` after `gpu.queue.present(frame_tex)`:
    /// runs `OutputSyncState::on_presented` (Wayland animation re-arm, DisplayLink `last_present_t`
    /// / unpause, or TimerPaced animation slot defer), resets bounded acquire-timeout retries,
    /// reconciles terminal visibility, records queue-present latencies for `prepared`, flushes
    /// GPU releases, records frame metrics/probes, and completes Wayland frame callbacks for
    /// `prepared`.
    pub(super) fn finish_presented_output(
        &mut self,
        output_id: OutputId,
        presented_at: Instant,
        prepared: &[PreparedWindow],
        dump: Option<glyph_compose::SceneDump>,
        timings: PresentPhaseTimings,
    ) {
        let still_animating = self.output_has_pending_animation(output_id, presented_at);
        if !still_animating {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
        }
        self.screens
            .note_output_presented_at(output_id, presented_at, still_animating);
        self.sync_provider_output_state();
        self.record_presented_terminal_latencies(prepared, presented_at, true);
        self.clear_pending_latencies_for_hidden_on_output(output_id);

        let rel_t0 = Instant::now();
        self.flush_completed_gpu_releases();
        let gpu_release_ms = rel_t0.elapsed().as_secs_f64() * 1000.0;

        let frame_now = presented_at;
        let (prev_frame_at, was_continuous) = match self.outputs.get_mut(&output_id) {
            Some(out) => {
                if dump.is_some() {
                    out.scene_dump = dump;
                }
                let was = (out.last_frame_at, out.continuous_frame);
                out.last_frame_at = Some(frame_now);
                out.continuous_frame = still_animating;
                was
            }
            None => (None, false),
        };
        let dt_ms = prev_frame_at.map_or(0.0, |prev| {
            frame_now.saturating_duration_since(prev).as_secs_f64() * 1000.0
        });
        let refresh_ms = self
            .screens
            .output_refresh_interval(output_id)
            .as_secs_f64()
            * 1000.0;
        let phases = FramePhases {
            tick_ms: std::mem::take(&mut self.last_tick_phase_ms),
            providers_ms: std::mem::take(&mut self.last_providers_phase_ms),
            hud_build_ms: timings.hud_build_ms,
            acquire_ms: timings.acquire_ms,
            compose_ms: timings.compose_ms,
            present_ms: timings.present_ms,
            gpu_release_ms,
            dt_ms,
            after_idle: !was_continuous,
            refresh_ms,
        };
        self.metrics
            .record_output_frame_phases(output_id, frame_now, phases);
        let active_transition = self.evaluate_probes();
        if consume_probe_redraw_gate(output_id, active_transition, &mut self.outputs) {
            self.screens.mark_redraw_all();
        }

        // Pace nested Wayland clients at display refresh: complete their frame callbacks
        // and flush immediately so 60/120fps clients never stall a full turn.
        if self.wayland.is_active() {
            let now_ms = self.wayland.now_ms();
            let drawn: Vec<WindowId> = prepared.iter().map(|pw| pw.id).collect();
            for win_id in drawn {
                let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
                    continue;
                };
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    w.frame_done(now_ms);
                    for cmd in w.take_commands() {
                        self.wayland.send(cmd);
                    }
                }
            }
        }
    }

    /// Headless test entry point executing the exact production preflight, render-time animation
    /// step, forward pass, pre-acquire recovery reconfigure, acquire-slot anchoring, and
    /// post-present grant/bookkeeping path for `output_id` without a live OS swapchain.
    #[cfg(test)]
    pub(super) fn present_output_for_test(&mut self, output_id: OutputId) -> Option<Vec<WindowId>> {
        self.present_output_at_for_test(output_id, Instant::now())
    }

    /// Like [`Self::present_output_for_test`], anchoring `next_slot` and render-time animation
    /// stepping at an explicit `acquire_end` instant for deterministic zero-sleep tests.
    #[cfg(test)]
    pub(super) fn present_output_at_for_test(
        &mut self,
        output_id: OutputId,
        acquire_end: Instant,
    ) -> Option<Vec<WindowId>> {
        self.present_output_with_acquire_for_test(output_id, acquire_end, std::time::Duration::ZERO)
    }

    /// Like [`Self::present_output_at_for_test`], with an explicit `acquire_duration` to test
    /// `TimerPaced`'s `acquire_ms > 0.25 * refresh` VSync phase-snap threshold deterministically.
    #[cfg(test)]
    pub(super) fn present_output_with_acquire_for_test(
        &mut self,
        output_id: OutputId,
        acquire_end: Instant,
        acquire_duration: std::time::Duration,
    ) -> Option<Vec<WindowId>> {
        let frame = self.prepare_output_frame(output_id, acquire_end)?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        self.screens
            .note_output_acquire_completed(output_id, acquire_end, acquire_duration);
        let drawn: Vec<WindowId> = frame.prepared.iter().map(|pw| pw.id).collect();
        self.finish_presented_output(
            output_id,
            acquire_end,
            &frame.prepared,
            None,
            PresentPhaseTimings {
                hud_build_ms: frame.hud_build_ms,
                acquire_ms: acquire_duration.as_secs_f64() * 1000.0,
                compose_ms: 0.0,
                present_ms: 0.0,
            },
        );
        Some(drawn)
    }

    /// Headless test entry point executing the exact production `render_output` preflight,
    /// presentation forward pass, pre-acquire recovery reconfigure, `wgpu::CurrentSurfaceTexture`
    /// classification, and `finish_failed_acquire` path without a live OS swapchain.
    #[cfg(test)]
    pub(super) fn render_output_acquire_failure_for_test(
        &mut self,
        output_id: OutputId,
        acquired: wgpu::CurrentSurfaceTexture,
    ) -> Option<AcquireRecovery> {
        let frame = self.prepare_output_frame(output_id, Instant::now())?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        let outcome = classify_surface_acquire(acquired)
            .expect_err("render_output_acquire_failure_for_test expects a failed acquire outcome");
        Some(self.finish_failed_acquire(output_id, outcome))
    }

    /// Headless test entry point simulating an output becoming `0x0` or occluded *between*
    /// preflight and `finish_failed_acquire` (e.g. minimized during a 1 s acquire timeout).
    #[cfg(test)]
    pub(super) fn render_output_acquire_failure_with_mid_transition_for_test(
        &mut self,
        output_id: OutputId,
        acquired: wgpu::CurrentSurfaceTexture,
        mid_acquire: impl FnOnce(&mut Self),
    ) -> Option<AcquireRecovery> {
        let frame = self.prepare_output_frame(output_id, Instant::now())?;
        self.apply_pre_acquire_reconfigure(output_id, frame.reconfigure_before_acquire);
        mid_acquire(self);
        let outcome = classify_surface_acquire(acquired).expect_err(
            "render_output_acquire_failure_with_mid_transition_for_test expects a failed acquire outcome",
        );
        Some(self.finish_failed_acquire(output_id, outcome))
    }
}

#[cfg(test)]
mod terminal_color_tests {
    use std::sync::Arc;

    use super::*;
    use crate::app::links::rgba_f32_to_u32;
    use term_cells::{Cell, Screen};

    #[test]
    fn terminal_color_overrides_noop_when_disabled_and_preserve_explicit_colors() {
        let mut s = Screen::new(4, 1);
        s.default_bg = 0xFF10_141C;
        s.default_fg = 0xFFE0_E4EC;
        s.cursor_color = 0xFFFF_FFFF;
        let st_default = s.push_resolved_style(s.default_fg, s.default_bg, 0, 0);
        let st_explicit = s.push_resolved_style(0xFFFF_5555, 0xFF22_3344, 0, 0);
        let st_inverse =
            s.push_resolved_style(s.default_bg, s.default_fg, 0, term_cells::attrs::INVERSE);
        s.cells[0] = Cell {
            style: st_default,
            ..Cell::default()
        };
        s.cells[1] = Cell {
            style: st_explicit,
            ..Cell::default()
        };
        s.cells[2] = Cell {
            style: st_inverse,
            ..Cell::default()
        };
        let orig_row_gen = s.row_gen[0];
        let arc = Arc::new(s);
        let mut cfg = crate::live_config::TerminalConfig::default();

        // Disabled: exact same Arc pointer, zero clone.
        let same = apply_terminal_color_overrides(&arc, &cfg);
        assert!(Arc::ptr_eq(&arc, &same));

        // Enabled: default and INVERSE cells follow override; explicit ANSI/truecolor stay intact.
        cfg.override_colors = true;
        cfg.bg_color = [0.2, 0.1, 0.3, 1.0];
        cfg.fg_color = [0.9, 0.8, 0.7, 1.0];
        cfg.cursor_color = [0.1, 0.9, 0.2, 1.0];
        let out = apply_terminal_color_overrides(&arc, &cfg);
        assert_eq!(out.default_bg, rgba_f32_to_u32(cfg.bg_color) | 0xFF00_0000);
        assert_eq!(out.default_fg, rgba_f32_to_u32(cfg.fg_color) | 0xFF00_0000);
        assert_eq!(out.cursor_color, rgba_f32_to_u32(cfg.cursor_color));
        assert_eq!(out.cell_style(&out.cells[0]).bg, out.default_bg);
        assert_eq!(out.cell_style(&out.cells[0]).fg, out.default_fg);
        assert_eq!(out.cell_style(&out.cells[1]).fg, 0xFFFF_5555);
        assert_eq!(out.cell_style(&out.cells[1]).bg, 0xFF22_3344);
        assert_eq!(out.cell_style(&out.cells[2]).fg, out.default_bg);
        assert_eq!(out.cell_style(&out.cells[2]).bg, out.default_fg);
        assert_ne!(out.generation, arc.generation);
        assert_ne!(out.row_gen[0], orig_row_gen);
    }
}
