//! Per-output animation readiness, empty-viewport cue fading, hardware VSync callbacks, and
//! render-time animation stepping.

use std::time::Instant;

use glyph_wm::{CameraProjection, OutputId, WorkspaceId};

use crate::app::StageApp;

/// Result of advancing or snapping an output's empty-viewport boundary cue.
#[derive(Clone, Copy)]
pub(super) struct EmptyCueStep {
    pub(super) changed: bool,
    #[cfg(test)]
    pub(super) still_animating: bool,
}

impl EmptyCueStep {
    const fn new(changed: bool, _still_animating: bool) -> Self {
        Self {
            changed,
            #[cfg(test)]
            still_animating: _still_animating,
        }
    }
}

impl StageApp {
    /// Active empty workspace on `output_id` eligible for the calm empty-viewport boundary cue.
    fn active_empty_workspace_on(&self, output_id: OutputId) -> Option<WorkspaceId> {
        if self.world_field.is_active() {
            return None;
        }
        self.wm.outputs.get(&output_id).and_then(|out| {
            (!out.overview
                && self
                    .wm
                    .workspaces
                    .get(&out.active_workspace)
                    .is_some_and(glyph_wm::Workspace::is_empty))
            .then_some(out.active_workspace)
        })
    }

    /// Whether `output_id`'s empty-viewport boundary cue needs an animation or fade-in step.
    pub(super) fn empty_cue_needs_step(&self, output_id: OutputId) -> bool {
        let active_empty_ws = self.active_empty_workspace_on(output_id);
        let Some(out_state) = self.outputs.get(&output_id) else {
            return false;
        };
        match active_empty_ws {
            Some(ws_id) => {
                out_state.empty_cue_workspace != Some(ws_id) || out_state.empty_cue_opacity < 1.0
            }
            None => out_state.empty_cue_workspace.is_some() || out_state.empty_cue_opacity > 0.0,
        }
    }

    /// Advance or snap `output_id`'s empty-viewport cue opacity by `dt` (clamped `0..=0.1`).
    pub(super) fn step_empty_cue_for_output(
        &mut self,
        output_id: OutputId,
        dt: f32,
        anim_enabled: bool,
    ) -> EmptyCueStep {
        const EMPTY_CUE_FADE_RATE: f32 = 10.0;
        const EMPTY_CUE_SNAP: f32 = 0.005;
        let active_empty_ws = self.active_empty_workspace_on(output_id);
        let Some(out_state) = self.outputs.get_mut(&output_id) else {
            return EmptyCueStep::new(false, false);
        };
        match active_empty_ws {
            Some(ws_id) => {
                if out_state.empty_cue_workspace != Some(ws_id) {
                    out_state.empty_cue_workspace = Some(ws_id);
                    if anim_enabled {
                        // Start at 0.0 on the entry frame so a stale idle `dt` cannot jump
                        // the fade halfway; subsequent VSync frames ease smoothly up.
                        out_state.empty_cue_opacity = 0.0;
                        EmptyCueStep::new(true, true)
                    } else {
                        out_state.empty_cue_opacity = 1.0;
                        EmptyCueStep::new(true, false)
                    }
                } else if !anim_enabled {
                    if (out_state.empty_cue_opacity - 1.0).abs() > f32::EPSILON {
                        out_state.empty_cue_opacity = 1.0;
                        EmptyCueStep::new(true, false)
                    } else {
                        EmptyCueStep::new(false, false)
                    }
                } else if out_state.empty_cue_opacity < 1.0 {
                    let prev = out_state.empty_cue_opacity;
                    let next = prev + (1.0 - prev) * (1.0 - (-EMPTY_CUE_FADE_RATE * dt).exp());
                    if (dt > 0.0 && next == prev) || 1.0 - next <= EMPTY_CUE_SNAP {
                        out_state.empty_cue_opacity = 1.0;
                        EmptyCueStep::new(true, false)
                    } else {
                        out_state.empty_cue_opacity = next;
                        EmptyCueStep::new(true, true)
                    }
                } else {
                    EmptyCueStep::new(false, false)
                }
            }
            None => {
                let changed =
                    out_state.empty_cue_workspace.is_some() || out_state.empty_cue_opacity != 0.0;
                out_state.empty_cue_workspace = None;
                out_state.empty_cue_opacity = 0.0;
                EmptyCueStep::new(changed, false)
            }
        }
    }

    /// Whether any single-output modal overlay (`palette`, `settings`, `guide`, `viewer`) hosted
    /// on `output_id` has an active scroll ease.
    fn overlay_scroll_animating_on(&self, output_id: OutputId) -> bool {
        if self.active_overlay_output() != Some(output_id) {
            return false;
        }
        self.palette.is_scroll_animating()
            || self.settings.is_scroll_animating()
            || self.guide.is_scroll_animating()
            || self.viewer.is_scroll_animating()
    }

    /// Snap scroll offsets on any open single-output modal overlay, returning whether any moved.
    pub(super) fn snap_open_overlay_scrolls(&mut self) -> bool {
        let mut snapped = false;
        if self.palette.is_open() {
            snapped |= self.palette.snap_scroll();
        }
        if self.settings.is_open() {
            snapped |= self.settings.snap_scroll();
        }
        if self.guide.is_open() {
            snapped |= self.guide.snap_scroll();
        }
        if self.viewer.is_open() {
            snapped |= self.viewer.snap_scroll();
        }
        snapped
    }

    /// Step scroll animations on any open single-output modal overlay by `dt`.
    fn step_open_overlay_scrolls(&mut self, dt: f32) {
        if self.palette.is_open() {
            let _ = self.palette.step_scroll(dt);
        }
        if self.settings.is_open() {
            let _ = self.settings.step_scroll(dt);
        }
        if self.guide.is_open() {
            let _ = self.guide.step_scroll(dt);
        }
        if self.viewer.is_open() {
            let _ = self.viewer.step_scroll(dt);
        }
    }

    /// Whether `output_id` has any per-output animation (workspace view easing, window pose/bounds,
    /// camera lerp, empty-viewport fade, or single-output modal scroll) waiting to step.
    fn output_has_per_output_animation(&self, output_id: OutputId) -> bool {
        if !self.live_config.anim.enabled {
            return false;
        }
        self.wm.has_pending_view_animation(output_id)
            || self
                .animator
                .has_pending_for_output(&self.wm, output_id, self.drag.active_window())
            || self.screens.camera_needs_step(output_id)
            || self.empty_cue_needs_step(output_id)
            || self.overlay_scroll_animating_on(output_id)
    }

    /// Whether any shown provider on `output_id` is currently animating (e.g. 3D Repo scene).
    pub(super) fn output_has_animating_provider(&self, output_id: OutputId) -> bool {
        self.providers.iter().any(|(&sid, p)| {
            p.is_animating() && self.shown_output_of_surface(sid) == Some(output_id)
        })
    }

    /// Whether `output_id` has any active animation that needs another display-synced frame.
    /// Shared by `tick_frame`, `handle_output_vsync`, and `finish_presented_output`.
    pub(in crate::app) fn output_has_pending_animation(
        &self,
        output_id: OutputId,
        now: Instant,
    ) -> bool {
        self.output_has_per_output_animation(output_id)
            || (self.live_config.anim.enabled
                && self.output_has_expanded_dock(output_id)
                && self.dock.is_scroll_animating())
            || self.output_has_animating_provider(output_id)
            || self.kill_arm.is_active(now)
            || self.live_wants_tick()
    }

    /// Handle a hardware VSync callback (`HostUserEvent::Vsync`) for `output_id` (macOS 14+
    /// `CADisplayLink`): updates cached `refresh_interval`, checks per-output animation state,
    /// and either requests an immediate `RedrawRequested` (same run-loop turn) or pauses the
    /// display link when clean & idle.
    pub(in crate::app) fn handle_output_vsync(
        &mut self,
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
    ) -> bool {
        self.handle_output_vsync_at(output_id, timestamp, duration, Instant::now())
    }

    pub(in crate::app) fn handle_output_vsync_at(
        &mut self,
        output_id: OutputId,
        timestamp: f64,
        duration: f64,
        now: Instant,
    ) -> bool {
        let prev_interval = self.screens.output_refresh_interval(output_id);
        self.sync_output_camera_target(output_id);
        let output_animating = self.output_has_pending_animation(output_id, now);
        let requested =
            self.screens
                .on_output_vsync(output_id, timestamp, duration, output_animating);
        if self.screens.output_refresh_interval(output_id) != prev_interval {
            self.sync_provider_output_state();
        }
        requested
    }

    /// Render-time animation step executed right before `render_output(output_id)` draws a frame.
    ///
    /// - Advances per-output animations (`wm.tick_output`, `animator.sync_and_step_output`,
    ///   `screens.step_camera_without_redraw`, `empty_cue`, and active overlay scroll) using ONLY
    ///   `output_id`'s monotonic `last_anim_step` (real VSync-to-VSync `dt`, never `AboutToWait`
    ///   `dt ≈ 1 ms`), leaving sibling outputs completely untouched.
    /// - Guards shared multi-output `dock` scroll with monotonic `self.last_global_anim_step` so
    ///   mixed-rate outputs (e.g. 60 Hz + 240 Hz) never double-step shared scroll state.
    pub(in crate::app) fn step_animations_for_output(&mut self, output_id: OutputId, now: Instant) {
        let anim_enabled = self.live_config.anim.enabled;
        if !anim_enabled {
            if self.wm.snap_views() {
                self.drain_wm_effects_for_render_step(output_id);
            }
            self.animator.snap_output(&self.wm, output_id);
            self.sync_output_camera_target(output_id);
            let _ = self.screens.snap_camera_without_redraw(output_id);
            let _ = self.step_empty_cue_for_output(output_id, 0.0, false);
            if self.active_overlay_output() == Some(output_id) {
                let _ = self.snap_open_overlay_scrolls();
            }
            let _ = self.dock.snap_scroll();
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            self.last_global_anim_step = None;
            return;
        }

        // Refresh `target_camera` before checking whether `output_id` has pending animation work.
        self.sync_output_camera_target(output_id);
        let refresh_dt = self
            .screens
            .output_refresh_interval(output_id)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        let has_per_out = self.output_has_per_output_animation(output_id);
        let output_dt = if has_per_out {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                match out.last_anim_step {
                    Some(prev) if now >= prev => {
                        out.last_anim_step = Some(now);
                        now.saturating_duration_since(prev)
                            .as_secs_f32()
                            .clamp(0.0, 0.1)
                    }
                    Some(_) => 0.0,
                    None => {
                        out.last_anim_step = Some(now);
                        refresh_dt
                    }
                }
            } else {
                refresh_dt
            }
        } else {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            0.0
        };

        if self.wm.has_pending_view_animation(output_id) {
            let _ = self.wm.tick_output(output_id, output_dt);
            self.drain_wm_effects_for_render_step(output_id);
        }

        let _ = self.animator.sync_and_step_output(
            &self.wm,
            output_id,
            output_dt,
            self.drag.active_window(),
        );
        if let Some(ws_id) = self.drag.direct_snap_workspace().or_else(|| {
            self.dock
                .is_resizing()
                .then(|| self.wm.active_workspace())
                .flatten()
        }) {
            if self
                .wm
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.output == output_id)
            {
                let _ = self.animator.snap_workspace(&self.wm, ws_id);
            }
        }

        // Re-sync `target_camera` after `wm.tick_output` may have moved `view_offset`.
        self.sync_output_camera_target(output_id);
        let snap_for_dock_drag = self.dock.is_resizing()
            && (self.wm.projection == CameraProjection::Perspective
                || self.wm.outputs.get(&output_id).is_some_and(|o| o.overview));
        if snap_for_dock_drag {
            let _ = self.screens.snap_camera_without_redraw(output_id);
        } else if self.screens.camera_needs_step(output_id) {
            let _ = self
                .screens
                .step_camera_without_redraw(output_id, output_dt);
        }

        let _ = self.step_empty_cue_for_output(output_id, output_dt, true);

        if self.active_overlay_output() == Some(output_id) {
            self.step_open_overlay_scrolls(output_dt);
        }

        // Shared multi-output `dock` scroll: guarded by monotonic `last_global_anim_step` so
        // rendering a 240 Hz output and a 60 Hz output never double-steps shared dock scroll.
        if self.output_has_expanded_dock(output_id) && self.dock.is_scroll_animating() {
            let global_dt = match self.last_global_anim_step {
                Some(prev) if now > prev => {
                    self.last_global_anim_step = Some(now);
                    now.saturating_duration_since(prev)
                        .as_secs_f32()
                        .clamp(0.0, 0.1)
                }
                Some(_) => 0.0,
                None => {
                    self.last_global_anim_step = Some(now);
                    refresh_dt
                }
            };
            if global_dt > 0.0 {
                let (dock_moved, dock_still_animating) = self.dock.step_scroll(global_dt);
                if dock_moved {
                    let siblings: Vec<OutputId> = self
                        .screens
                        .output_ids()
                        .into_iter()
                        .filter(|&sib| sib != output_id && self.output_has_expanded_dock(sib))
                        .collect();
                    for sib in siblings {
                        let _ = self.screens.mark_redraw_at(sib, now);
                    }
                }
                if !dock_still_animating {
                    self.last_global_anim_step = None;
                }
            }
        } else if !self.dock.is_scroll_animating() {
            self.last_global_anim_step = None;
        }
    }

    /// Direct animation step helper retained for unit tests that assert single-dt stepping
    /// (such as empty-viewport cue fade curves). Production frames step per-output at render time
    /// via [`Self::step_animations_for_output`].
    #[cfg(test)]
    pub(in crate::app) fn step_animations(&mut self, dt_secs: f32) -> bool {
        let anim_enabled = self.live_config.anim.enabled;
        let dt = dt_secs.clamp(0.0, 0.1);
        let mut animating = if anim_enabled {
            let wm_moved = self.wm.tick(dt);
            if wm_moved {
                self.drain_wm_effects_unpaced();
            }
            let (anim_moved, moved_outputs) =
                self.animator
                    .sync_and_step_outputs(&self.wm, dt, self.drag.active_window());
            for out_id in moved_outputs {
                self.screens.mark_redraw(out_id);
            }
            wm_moved | anim_moved
        } else {
            if self.wm.snap_views() {
                self.drain_wm_effects();
            }
            self.animator.snap_all(&self.wm);
            false
        };

        let output_ids = self.screens.output_ids();
        for out_id in output_ids {
            self.sync_output_camera_target(out_id);
            if anim_enabled {
                if self.screens.step_camera(out_id, dt) {
                    animating = true;
                }
            } else {
                self.screens.snap_camera(out_id);
            }
        }

        let tracked_outputs: Vec<OutputId> = self.outputs.keys().copied().collect();
        for out_id in tracked_outputs {
            let cue = self.step_empty_cue_for_output(out_id, dt, anim_enabled);
            if cue.changed {
                self.screens.mark_redraw(out_id);
            }
            if cue.still_animating {
                animating = true;
            }
        }

        if self.palette.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.palette.step_scroll(dt)
            } else {
                (self.palette.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.settings.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.settings.step_scroll(dt)
            } else {
                (self.settings.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.guide.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.guide.step_scroll(dt)
            } else {
                (self.guide.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        if self.viewer.is_open() {
            let (moved, still_anim) = if anim_enabled {
                self.viewer.step_scroll(dt)
            } else {
                (self.viewer.snap_scroll(), false)
            };
            if moved || still_anim {
                if let Some(out_id) = self.active_overlay_output() {
                    self.screens.mark_redraw(out_id);
                }
            }
            animating |= still_anim;
        }
        {
            let (moved, still_anim) = if anim_enabled {
                self.dock.step_scroll(dt)
            } else {
                (self.dock.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw_all();
            }
            animating |= still_anim;
        }

        animating
    }
}
