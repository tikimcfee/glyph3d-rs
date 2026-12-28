//! Per-output animation readiness, empty-viewport cue fading, hardware VSync callbacks, and
//! render-time animation stepping.

use std::time::Instant;

use glam::{Vec2, Vec3};
use glyph_compose::WorldEmptySlot;
use glyph_wm::{Bounds3D, CameraProjection, OutputId, Transform3D, WorkspaceId};

use crate::app::StageApp;
use crate::camera_framing::compute_floor_grid_alpha;
use crate::dock::DockController;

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
    /// Smooth 3D floor-grid opacity multiplier in `0.0..=1.0` driven by `output_id`'s live
    /// camera perspective tilt (`0.0` in Flat/Ortho and on straight-on Frame 0, ramping smoothly
    /// to `1.0` when tilted in 3D, and fading cleanly to `0.0` during `Perspective -> Ortho`
    /// unwind).
    #[must_use]
    pub(in crate::app) fn floor_grid_alpha_for_output(&self, output_id: OutputId) -> f32 {
        if !self.live_config.compose.floor_grid {
            return 0.0;
        }
        let Some((cam, _)) = self.screens.live_camera(output_id) else {
            return 0.0;
        };
        compute_floor_grid_alpha(&cam, &self.live_config.compose)
    }

    /// Whether `output_id`'s live camera can currently see neighbor workspaces beyond
    /// `out.active_workspace` — true in Overview, in 3D Perspective, while unwinding from
    /// Perspective -> Ortho, while zooming in from Overview (`zoom < 0.995`), or while the
    /// camera target is gliding between workspaces.
    ///
    /// Keeping neighbor workspaces included in window preparation and world empty slots while
    /// this returns `true` guarantees exiting Overview or 3D never culls neighbor rows on
    /// Frame 0.
    #[must_use]
    pub(in crate::app) fn camera_shows_neighbor_workspaces(&self, output_id: OutputId) -> bool {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return false;
        };
        if out.overview || self.wm.projection == CameraProjection::Perspective {
            return true;
        }
        let Some((cam, _)) = self.screens.live_camera(output_id) else {
            return false;
        };
        if cam.projection == CameraProjection::Perspective || cam.zoom < 0.995 {
            return true;
        }
        out.workspaces.len() > 1 && self.screens.camera_target_is_moving(output_id)
    }

    /// Collect world-space empty content slots visible on `output_id` (the active empty
    /// workspace in settled Flat mode; all empty workspaces on `output_id` in Overview, 3D,
    /// unwind, or workspace-switch transitions) at the exact `pad`-inset landing rectangle where
    /// a newly spawned pane will appear.
    #[must_use]
    pub(in crate::app) fn collect_world_empty_slots(
        &self,
        output_id: OutputId,
        hovered_ws: Option<WorkspaceId>,
    ) -> Vec<WorldEmptySlot> {
        if self.world_field.is_active() {
            return Vec::new();
        }
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let la = self.wm.layout_area(output_id);
        let pad = self.wm.pad.max(0.0);
        let work_w = (la.width - 2.0 * pad).max(0.0);
        let work_h = (la.height - 2.0 * pad).max(0.0);
        if work_w < 32.0 || work_h < 32.0 {
            return Vec::new();
        }

        let show_neighbors = self.camera_shows_neighbor_workspaces(output_id);
        let live_cam = self.screens.live_camera(output_id).map(|(c, _)| c);
        let zoomed_out = out.overview
            || self.wm.projection == CameraProjection::Perspective
            || live_cam
                .is_some_and(|c| c.projection == CameraProjection::Perspective || c.zoom < 0.95);
        let anim_enabled = self.live_config.anim.enabled;
        let single = [out.active_workspace];
        let ws_slice: &[WorkspaceId] = if show_neighbors {
            out.workspaces.as_slice()
        } else {
            &single
        };

        let mut slots = Vec::new();
        for &ws_id in ws_slice {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            if !ws.is_empty() {
                continue;
            }
            let active = ws_id == out.active_workspace;
            let hovered = hovered_ws == Some(ws_id);
            let opacity = if zoomed_out || !anim_enabled {
                1.0
            } else if active {
                self.outputs
                    .get(&output_id)
                    .filter(|o| o.empty_cue_workspace == Some(ws_id))
                    .map_or(1.0, |o| o.empty_cue_opacity)
            } else {
                1.0
            };
            let label = if !ws.name.trim().is_empty() {
                ws.name.trim().to_owned()
            } else if ws.grid_col == 0 {
                (ws.grid_row + 1).to_string()
            } else {
                format!("{}.{}", ws.grid_row + 1, ws.grid_col + 1)
            };
            // Matches `StripLayout::place_3d_into` for a lone pane: `ws.world_origin` is the
            // workspace's `layout_area` top-left in world space, inset by `pad` on every side.
            let origin = Vec3::new(
                ws.world_origin.x + pad,
                ws.world_origin.y - pad,
                ws.world_origin.z,
            );
            slots.push(WorldEmptySlot {
                workspace_id: ws.id.0,
                origin,
                size: (work_w, work_h),
                label,
                active,
                hovered,
                zoomed_out,
                opacity,
            });
        }
        slots
    }

    /// Project logical `screen_px` through `output_id`'s live camera onto the `z = slot.origin.z`
    /// plane of each visible empty slot, returning the closest hit [`WorkspaceId`] (for Overview
    /// / 3D hover highlight, click-to-jump, and double-click-to-spawn).
    #[must_use]
    pub(in crate::app) fn hit_test_world_empty_slot(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
    ) -> Option<WorkspaceId> {
        if !screen_px.x.is_finite() || !screen_px.y.is_finite() {
            return None;
        }
        let (cam, viewport) = self.screens.live_camera(output_id)?;
        let slots = self.collect_world_empty_slots(output_id, None);
        if slots.is_empty() {
            return None;
        }
        let ray = cam.screen_ray(screen_px, viewport);
        let mut best: Option<(f32, WorkspaceId)> = None;
        for slot in &slots {
            let transform = Transform3D::from_translation(slot.origin);
            let bounds = Bounds3D::flat(slot.size.0, slot.size.1);
            if let Some((t, _)) = ray.intersect_slab_front(transform, bounds) {
                if best.is_none_or(|(best_t, _)| t < best_t) {
                    best = Some((t, WorkspaceId(slot.workspace_id)));
                }
            }
        }
        best.map(|(_, ws_id)| ws_id)
    }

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

    /// Whether any modal overlay (`palette`, `settings`, `guide`, `viewer`) anchored on
    /// `output_id` has an active scroll ease.
    fn overlay_scroll_animating_on(&self, output_id: OutputId) -> bool {
        (self.palette_open_on(output_id) && self.palette.is_scroll_animating())
            || (self.settings_open_on(output_id) && self.settings.is_scroll_animating())
            || (self.guide_open_on(output_id) && self.guide.is_scroll_animating())
            || (self.viewer_open_on(output_id) && self.viewer.is_scroll_animating())
    }

    /// Snap scroll offsets on any open modal overlay anchored on `output_id`, returning whether
    /// any moved.
    pub(super) fn snap_open_overlay_scrolls_on(&mut self, output_id: OutputId) -> bool {
        let mut snapped = false;
        if self.palette_open_on(output_id) {
            snapped |= self.palette.snap_scroll();
        }
        if self.settings_open_on(output_id) {
            snapped |= self.settings.snap_scroll();
        }
        if self.guide_open_on(output_id) {
            snapped |= self.guide.snap_scroll();
        }
        if self.viewer_open_on(output_id) {
            snapped |= self.viewer.snap_scroll();
        }
        snapped
    }

    /// Step scroll animations on any open modal overlay anchored on `output_id` by `dt`.
    fn step_open_overlay_scrolls_on(&mut self, output_id: OutputId, dt: f32) {
        if self.palette_open_on(output_id) {
            let _ = self.palette.step_scroll(dt);
        }
        if self.settings_open_on(output_id) {
            let _ = self.settings.step_scroll(dt);
        }
        if self.guide_open_on(output_id) {
            let _ = self.guide.step_scroll(dt);
        }
        if self.viewer_open_on(output_id) {
            let _ = self.viewer.step_scroll(dt);
        }
    }

    /// Whether `output_id` has any per-output animation (workspace view easing, window pose/bounds,
    /// camera lerp, empty-viewport fade, closing-pane ghosts, cursor comet trail, per-output dock
    /// scroll, or anchored modal scroll) waiting to step.
    fn output_has_per_output_animation(&self, output_id: OutputId) -> bool {
        if !self.live_config.anim.enabled {
            return false;
        }
        self.wm.has_pending_view_animation(output_id)
            || self
                .animator
                .has_pending_for_output(&self.wm, output_id, self.drag.active_window())
            || self.closing_ghosts.has_pending(output_id)
            || self
                .outputs
                .get(&output_id)
                .is_some_and(|o| o.cursor_trail.is_animating())
            || self.screens.camera_needs_step(output_id)
            || self.empty_cue_needs_step(output_id)
            || self.overlay_scroll_animating_on(output_id)
            || self.dock_for(output_id).is_some_and(|dock| {
                dock.is_drawer_animating()
                    || (self.output_has_expanded_dock(output_id)
                        && (dock.is_scroll_animating() || dock.is_list_animating()))
            })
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
    /// Advances strictly per-output animations (`wm.tick_output`, `animator.sync_and_step_output`,
    /// `screens.step_camera_without_redraw`, `empty_cue`, per-output `dock` scroll, and modal
    /// overlays anchored on `output_id`) using ONLY `output_id`'s monotonic `last_anim_step`
    /// (real VSync-to-VSync `dt`, never `AboutToWait` `dt ≈ 1 ms`), leaving sibling outputs
    /// completely untouched.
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
            let _ = self.snap_open_overlay_scrolls_on(output_id);
            if let Some(dock) = self.dock_for_mut(output_id) {
                let _ = dock.snap_all_animations();
            }
            let expired_ghosts = self.closing_ghosts.clear_output(output_id);
            if let Some(comp) = self.compositor.as_mut() {
                for gid in expired_ghosts {
                    comp.forget_window(gid);
                }
            }
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.cursor_trail.clear();
                out.last_anim_step = None;
            }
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
        let dock_resizing = self
            .dock_for(output_id)
            .is_some_and(DockController::is_resizing);
        if let Some(ws_id) = self.drag.direct_snap_workspace().or_else(|| {
            dock_resizing
                .then(|| self.wm.outputs.get(&output_id).map(|o| o.active_workspace))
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

        // Re-sync `target_camera` and camera spring config after `wm.tick_output` may have moved
        // `view_offset`.
        self.screens.set_camera_anim_config(&self.live_config.anim);
        self.sync_output_camera_target(output_id);
        let snap_for_dock_drag = dock_resizing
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

        self.step_open_overlay_scrolls_on(output_id, output_dt);

        if output_dt > 0.0 {
            if let Some(dock) = self.dock_for_mut(output_id) {
                if dock.is_animating() {
                    let _ = dock.step_animations(output_dt);
                }
            }
            if let Some(out) = self.outputs.get_mut(&output_id) {
                let _ = out.cursor_trail.step(output_dt);
            }
            let (_, expired_ghosts) = self.closing_ghosts.step_output(output_id, output_dt, true);
            if let Some(comp) = self.compositor.as_mut() {
                for gid in expired_ghosts {
                    comp.forget_window(gid);
                }
            }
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

        self.screens.set_camera_anim_config(&self.live_config.anim);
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
        for &out_id in &tracked_outputs {
            let cue = self.step_empty_cue_for_output(out_id, dt, anim_enabled);
            if cue.changed {
                self.screens.mark_redraw(out_id);
            }
            if cue.still_animating {
                animating = true;
            }
        }

        if let Some(out_id) = self.palette_owner() {
            let (moved, still_anim) = if anim_enabled {
                self.palette.step_scroll(dt)
            } else {
                (self.palette.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw(out_id);
            }
            animating |= still_anim;
        }
        if let Some(out_id) = self.settings_owner() {
            let (moved, still_anim) = if anim_enabled {
                self.settings.step_scroll(dt)
            } else {
                (self.settings.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw(out_id);
            }
            animating |= still_anim;
        }
        if let Some(out_id) = self.guide_owner() {
            let (moved, still_anim) = if anim_enabled {
                self.guide.step_scroll(dt)
            } else {
                (self.guide.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw(out_id);
            }
            animating |= still_anim;
        }
        if let Some(out_id) = self.viewer_owner() {
            let (moved, still_anim) = if anim_enabled {
                self.viewer.step_scroll(dt)
            } else {
                (self.viewer.snap_scroll(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw(out_id);
            }
            animating |= still_anim;
        }
        for out_id in tracked_outputs {
            let had_ghosts = self.closing_ghosts.has_pending(out_id);
            let (ghosts_pending, expired_ghosts) =
                self.closing_ghosts.step_output(out_id, dt, anim_enabled);
            if let Some(comp) = self.compositor.as_mut() {
                for gid in &expired_ghosts {
                    comp.forget_window(*gid);
                }
            }
            if had_ghosts || ghosts_pending || !expired_ghosts.is_empty() {
                self.screens.mark_redraw(out_id);
            }
            animating |= ghosts_pending;

            if let Some(out) = self.outputs.get_mut(&out_id) {
                if anim_enabled {
                    let had_trail = out.cursor_trail.is_animating();
                    let still_trail = out.cursor_trail.step(dt);
                    if had_trail || still_trail {
                        self.screens.mark_redraw(out_id);
                    }
                    animating |= still_trail;
                } else if out.cursor_trail.is_animating() {
                    out.cursor_trail.clear();
                    self.screens.mark_redraw(out_id);
                }
            }

            let Some(dock) = self.dock_for_mut(out_id) else {
                continue;
            };
            let (moved, still_anim) = if anim_enabled {
                dock.step_animations(dt)
            } else {
                (dock.snap_all_animations(), false)
            };
            if moved || still_anim {
                self.screens.mark_redraw(out_id);
            }
            animating |= still_anim;
        }

        animating
    }
}

#[cfg(test)]
mod lane_c_tests {
    use glam::{Vec2, Vec3};
    use glyph_wm::{CameraProjection, SurfaceId, WindowSpec, WmAction, WorkspaceId};

    use crate::app::control::tests::{private_dir, test_app};
    use crate::camera_framing::effective_camera_zoom;

    const DT60: f32 = 1.0 / 60.0;

    fn project_px(cam: &glyph_compose::StageCamera, world: Vec3, vp: (f32, f32)) -> Vec2 {
        let ndc = cam.view_proj(vp).project_point3(world);
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    #[test]
    fn orbited_3d_distance_is_preserved_across_fit_all_toggle() {
        let dir = private_dir("orbited-3d-fit-all");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.sync_and_snap_camera(out);

        // Populate 3 rows x 3 cols so Fit-All pulls out substantially farther than custom orbit.
        let mut sid = 100u64;
        for row in 0..3 {
            if row > 0 {
                app.wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("row-{}", row + 1),
                });
            }
            for _ in 0..3 {
                app.wm
                    .open_window(WindowSpec::new(SurfaceId(sid), format!("w{sid}"), "term"))
                    .unwrap();
                sid += 1;
            }
        }
        app.drain_wm_effects();
        app.wm.snap_views();
        app.sync_and_snap_camera(out);

        // Enter 3D Perspective and simulate user orbiting + zooming to a custom distance.
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        app.drain_wm_effects();
        app.sync_and_snap_camera(out);

        let custom_dist = 1850.0_f32;
        let custom_yaw = 0.42_f32;
        let custom_pitch = -0.31_f32;
        app.outputs
            .entry(out)
            .or_insert_with(|| {
                crate::app::output::OutputState::new(crate::app::hud::OutputHudIds {
                    dock: glyph_wm::LayerSurfaceId(701),
                    minimap: glyph_wm::LayerSurfaceId(702),
                })
            })
            .user_orbited_3d = true;
        assert!(app.user_orbited_3d(out));
        {
            let tc = app.screens.target_camera_mut(out).unwrap();
            tc.yaw = custom_yaw;
            tc.pitch = custom_pitch;
            tc.distance = custom_dist;
        }
        app.screens.snap_camera(out);

        // Enter Fit-All Overview (`Mod+G`) in 3D: distance pulls back to fit_all_distance while
        // `pre_fit_all_distance` remembers `custom_dist` across multiple sync frames!
        app.wm.dispatch(WmAction::ToggleFitAllOverview);
        app.drain_wm_effects();
        for _ in 0..10 {
            let _ = app.step_animations(DT60);
        }
        let (_, target_in_fit_all) = app.screens.test_camera(out).unwrap();
        assert!(
            target_in_fit_all.distance > custom_dist + 400.0,
            "Fit-All should pull back farther than custom_dist: got {}",
            target_in_fit_all.distance
        );
        assert_eq!(app.screens.pre_fit_all_distance(out), Some(custom_dist));

        // Exit Fit-All Overview (`Mod+G` again): target_camera.distance MUST return to `custom_dist`
        // (never stuck at `fit_all_distance`)!
        app.wm.dispatch(WmAction::ToggleFitAllOverview);
        app.drain_wm_effects();
        let (_, target_after_exit) = app.screens.test_camera(out).unwrap();
        assert!(
            (target_after_exit.distance - custom_dist).abs() < 1e-3,
            "exiting 3D Fit-All must restore orbited distance {custom_dist}, got {}",
            target_after_exit.distance
        );
        assert!((target_after_exit.yaw - custom_yaw).abs() < 1e-4);
        assert!((target_after_exit.pitch - custom_pitch).abs() < 1e-4);
        assert_eq!(app.screens.pre_fit_all_distance(out), None);
    }

    #[test]
    fn floor_grid_alpha_and_neighbor_workspaces_stay_smooth_across_3d_overview_flat_transitions() {
        let dir = private_dir("grid-alpha-neighbors");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.live_config.anim.enabled = true;
        app.sync_and_snap_camera(out);

        // Open a window on ws 0 so dynamic growing grid creates neighbor empty workspaces!
        app.wm
            .open_window(WindowSpec::new(SurfaceId(1), "w1", "term"))
            .unwrap();
        app.drain_wm_effects();
        app.wm.snap_views();
        app.sync_and_snap_camera(out);

        // 1. Settled Flat: floor grid alpha == 0.0, neighbor workspaces culled (`false`).
        assert_eq!(app.floor_grid_alpha_for_output(out), 0.0);
        assert!(!app.camera_shows_neighbor_workspaces(out));

        // 2. Enter 3D Perspective: Frame 0 starts at straight-on Perspective (`alpha == 0.0`)
        //    with neighbor workspaces immediately visible (`true`), then fades smoothly to `1.0`.
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        app.drain_wm_effects();
        assert_eq!(
            app.floor_grid_alpha_for_output(out),
            0.0,
            "Frame 0 of Flat -> 3D must start floor grid at 0.0"
        );
        assert!(app.camera_shows_neighbor_workspaces(out));

        let mut saw_mid_alpha = false;
        for _ in 0..180 {
            let _ = app.step_animations(DT60);
            let a = app.floor_grid_alpha_for_output(out);
            if a > 0.1 && a < 0.9 {
                saw_mid_alpha = true;
            }
        }
        assert!(saw_mid_alpha, "floor grid must fade smoothly in (0.1..0.9)");
        assert!((app.floor_grid_alpha_for_output(out) - 1.0).abs() < 1e-4);

        // 3. Exit 3D -> Flat: Frame 0 MUST keep neighbor workspaces visible (no Frame-0 cull!),
        //    floor grid fades smoothly back to 0.0, and once settled neighbor workspaces cull.
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Ortho));
        app.drain_wm_effects();
        assert!(
            app.camera_shows_neighbor_workspaces(out),
            "Frame 0 of 3D -> Flat unwind must NOT cull neighbor workspaces"
        );
        assert!(app.floor_grid_alpha_for_output(out) > 0.9);

        let mut saw_fade_out = false;
        let mut saw_unwind_neighbors = false;
        for _ in 0..180 {
            let _ = app.step_animations(DT60);
            let a = app.floor_grid_alpha_for_output(out);
            if a > 0.05 && a < 0.85 {
                saw_fade_out = true;
                assert!(
                    app.camera_shows_neighbor_workspaces(out),
                    "neighbor workspaces must remain visible throughout 3D unwind"
                );
                saw_unwind_neighbors = true;
            }
        }
        assert!(saw_fade_out && saw_unwind_neighbors);
        assert_eq!(app.floor_grid_alpha_for_output(out), 0.0);
        assert!(!app.camera_shows_neighbor_workspaces(out));

        // 4. Flat Overview -> Flat zoom-in ALSO keeps neighbor workspaces visible while zoom < 0.995!
        app.wm.dispatch(WmAction::ToggleOverview);
        app.drain_wm_effects();
        for _ in 0..180 {
            let _ = app.step_animations(DT60);
        }
        assert!(app.camera_shows_neighbor_workspaces(out));
        app.wm.dispatch(WmAction::ToggleOverview);
        app.drain_wm_effects();
        assert!(
            app.camera_shows_neighbor_workspaces(out),
            "Frame 0 of exiting Flat Overview must keep neighbor workspaces visible while zooming in"
        );
        let _ = app.step_animations(DT60);
        assert!(app.camera_shows_neighbor_workspaces(out));
        for _ in 0..180 {
            let _ = app.step_animations(DT60);
        }
        assert!(!app.camera_shows_neighbor_workspaces(out));

        // 5. `anim.enabled = false` snaps 3D <-> Flat instantly with no pending unwind.
        app.live_config.anim.enabled = false;
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        app.drain_wm_effects();
        assert!((app.floor_grid_alpha_for_output(out) - 1.0).abs() < 1e-4);
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Ortho));
        app.drain_wm_effects();
        assert_eq!(app.floor_grid_alpha_for_output(out), 0.0);
        assert!(!app.camera_shows_neighbor_workspaces(out));
    }

    #[test]
    fn perspective_fit_all_to_flat_overview_through_stage_app_never_pops_zoom() {
        let dir = private_dir("fit-all-3d-to-flat-ov");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.live_config.anim.enabled = true;
        app.sync_and_snap_camera(out);

        for i in 1..=4u64 {
            if i > 1 {
                app.wm.dispatch(WmAction::CreateWorkspace {
                    output: out,
                    name: format!("ws-{i}"),
                });
            }
            app.wm
                .open_window(WindowSpec::new(SurfaceId(i), format!("w{i}"), "term"))
                .unwrap();
        }
        app.drain_wm_effects();
        app.wm.snap_views();
        app.sync_and_snap_camera(out);

        // Enter 3D Fit-All Overview and let it settle.
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        app.drain_wm_effects();
        app.wm.dispatch(WmAction::ToggleFitAllOverview);
        app.drain_wm_effects();
        for _ in 0..180 {
            let _ = app.step_animations(DT60);
        }
        let (cam_3d_fa, _) = app.screens.test_camera(out).unwrap();
        let zoom_3d = effective_camera_zoom(&cam_3d_fa, vp.1);
        assert!(zoom_3d < 0.65, "expected zoomed-out 3D Fit-All: {zoom_3d}");

        // Switch 3D Fit-All -> Flat Fit-All Overview (`SetProjection(Ortho)` while overview stays true).
        app.wm
            .dispatch(WmAction::SetProjection(CameraProjection::Ortho));
        app.drain_wm_effects();
        let (_, target_flat_fa) = app.screens.test_camera(out).unwrap();
        assert_eq!(target_flat_fa.projection, CameraProjection::Ortho);
        assert!(target_flat_fa.zoom < 0.65);

        for frame in 0..180 {
            let _ = app.step_animations(DT60);
            let (cam, _) = app.screens.test_camera(out).unwrap();
            let eff = effective_camera_zoom(&cam, vp.1);
            assert!(
                eff < 0.75,
                "frame {frame}: 3D Fit-All -> Flat Overview popped toward zoom=1.0 (eff={eff:.3}, proj={:?}, zoom={})",
                cam.projection,
                cam.zoom
            );
        }
        let (final_cam, _) = app.screens.test_camera(out).unwrap();
        assert_eq!(final_cam.projection, CameraProjection::Ortho);
        assert!((final_cam.zoom - target_flat_fa.zoom).abs() < 1e-4);
    }

    #[test]
    fn collect_world_empty_slots_matches_spawned_pane_rect_and_hit_tests_in_overview_and_3d() {
        let dir = private_dir("world-empty-slots");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.live_config.anim.enabled = false;
        app.sync_and_snap_camera(out);

        let ws0 = app.wm.outputs[&out].active_workspace;

        // 1. Empty Flat workspace: exactly 1 world empty slot matching exact landing rect.
        let flat_slots = app.collect_world_empty_slots(out, None);
        assert_eq!(flat_slots.len(), 1);
        let slot0 = flat_slots[0].clone();
        assert_eq!(slot0.workspace_id, ws0.0);
        assert!(slot0.active && !slot0.hovered && !slot0.zoomed_out);

        // Open a real window on ws0 and verify its placed `(pose.translation, bounds)` matches
        // `slot0.origin` and `slot0.size` bit-for-bit!
        let w1 = app
            .wm
            .open_window(WindowSpec::new(SurfaceId(1), "first", "term"))
            .unwrap();
        app.drain_wm_effects();
        app.wm.snap_views();
        app.sync_and_snap_camera(out);

        let (placed_pos, placed_bounds) = {
            let placed = &app.wm.windows[&w1];
            (placed.pose.translation, placed.bounds)
        };
        assert!(
            (placed_pos - slot0.origin).length() < 1e-3,
            "world empty slot origin {:?} must match newly spawned pane translation {:?}",
            slot0.origin,
            placed_pos
        );
        assert!(
            (placed_bounds.width - slot0.size.0).abs() < 1e-3
                && (placed_bounds.height - slot0.size.1).abs() < 1e-3,
            "world empty slot size {:?} must match newly spawned pane bounds ({}, {})",
            slot0.size,
            placed_bounds.width,
            placed_bounds.height
        );

        // Populated Flat workspace emits zero empty slots.
        assert!(app.collect_world_empty_slots(out, None).is_empty());

        // Dynamic growing grid created empty neighbor slots (+1 right "1.2" and +1 bottom "2").
        // Entering Flat Overview exposes ALL empty slots with `zoomed_out = true`!
        app.wm.dispatch(WmAction::ToggleFitAllOverview);
        app.drain_wm_effects();
        app.sync_and_snap_camera(out);

        let ov_slots = app.collect_world_empty_slots(out, None);
        assert!(
            ov_slots.len() >= 2,
            "Overview must expose empty neighbor slots, got {}",
            ov_slots.len()
        );
        assert!(ov_slots.iter().all(|s| s.zoomed_out && !s.label.is_empty()));
        let target_slot = ov_slots[0].clone();
        let target_ws = WorkspaceId(target_slot.workspace_id);

        // Hover state propagates cleanly.
        let hovered_slots = app.collect_world_empty_slots(out, Some(target_ws));
        assert!(hovered_slots
            .iter()
            .find(|s| s.workspace_id == target_ws.0)
            .is_some_and(|s| s.hovered));

        // Hit-testing projected center of `target_slot` hits `target_ws` in BOTH Flat Overview
        // (Ortho) AND 3D Perspective!
        for mode in ["Flat Overview", "3D Perspective"] {
            if mode == "3D Perspective" {
                app.wm
                    .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
                app.drain_wm_effects();
                app.sync_and_snap_camera(out);
            }
            let (cam, _) = app.screens.test_camera(out).unwrap();
            let slot_center = Vec3::new(
                target_slot.origin.x + target_slot.size.0 * 0.5,
                target_slot.origin.y - target_slot.size.1 * 0.5,
                target_slot.origin.z,
            );
            let px = project_px(&cam, slot_center, vp);
            assert_eq!(
                app.hit_test_world_empty_slot(out, px),
                Some(target_ws),
                "{mode}: ray hit at {px:?} must hit empty workspace {target_ws:?}"
            );

            // Projecting onto the populated window `w1` must NOT hit any empty slot.
            let win_center = Vec3::new(
                placed_pos.x + placed_bounds.width * 0.5,
                placed_pos.y - placed_bounds.height * 0.5,
                placed_pos.z,
            );
            let win_px = project_px(&cam, win_center, vp);
            assert_eq!(
                app.hit_test_world_empty_slot(out, win_px),
                None,
                "{mode}: populated window center must not hit an empty slot"
            );
        }
    }
}
