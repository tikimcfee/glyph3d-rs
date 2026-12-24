//! Smooth per-window animated transform & bounds interpolation for column moves, insertions,
//! resizes, tab switches, and floating window transitions.
//!
//! Supports closed-form analytical spring physics ([`AnimCurveMode::Spring`], default — powered
//! by `glyph-motion` for velocity-preserving mid-flight retargets and zero frame-rate drift) as
//! well as classic 1st-order exponential easing ([`AnimCurveMode::Exponential`]).

use std::collections::HashMap;

use glam::Vec3;
use glyph_motion::{omega, sample, Spring, GLIDE};
use glyph_wm::{Bounds3D, ClipBox, OutputId, Transform3D, Window, WindowId, WmState, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::screens::CAMERA_LERP_RATE;

/// Exponential easing rate (1/seconds) for window pose and bounds interpolation when
/// [`AnimCurveMode::Exponential`] is active.
pub const POSE_EASE_RATE: f32 = 18.0;
/// Exponential easing rate (1/seconds) for window opacity interpolation.
pub const OPACITY_EASE_RATE: f32 = 16.0;
/// Default closed-form spring settle duration (seconds) for window pose/bounds transitions
/// (matches [`glyph_motion::GLIDE`]).
pub const SPRING_DURATION_DEFAULT: f32 = GLIDE.enter.duration;
/// Default closed-form spring bounce (`0.0` = critically damped, zero overshoot).
pub const SPRING_BOUNCE_DEFAULT: f32 = GLIDE.enter.bounce;
/// Snap threshold for translation and size deltas (logical pixels / world units).
pub const GEOM_SNAP_PX: f32 = 0.5;
/// Snap threshold for opacity deltas.
pub const OPACITY_SNAP: f32 = 0.005;
/// Snap threshold for uniform scale deltas.
pub const SCALE_SNAP: f32 = 1e-3;
/// Snap threshold for quaternion rotation angle (radians).
pub const ROTATION_SNAP_RAD: f32 = 1e-3;
/// Initial Z offset applied to freshly opened windows before easing into place.
pub const SPAWN_Z_OFFSET: f32 = -18.0;
/// Initial world Y offset applied to freshly opened windows before easing into place.
pub const SPAWN_Y_OFFSET: f32 = -12.0;
/// Starting opacity when a hidden tab becomes the active visible tab.
pub const TAB_REVEAL_OPACITY: f32 = 0.55;

/// Motion law driving per-window pose and bounds transitions in [`WindowAnimator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimCurveMode {
    /// Closed-form analytical spring (`glyph-motion`): preserves velocity on mid-flight
    /// retargets with zero frame-rate integrator drift and C2 quintic settle taper.
    #[default]
    Spring,
    /// Classic 1st-order exponential lerp (`1 - exp(-pose_ease_rate * dt)`).
    Exponential,
}

/// Live-patchable motion and easing configuration for [`WindowAnimator`] and camera smoothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimConfig {
    pub curve: AnimCurveMode,
    pub spring_duration: f32,
    pub spring_bounce: f32,
    pub pose_ease_rate: f32,
    pub opacity_ease_rate: f32,
    pub geom_snap_px: f32,
    pub spawn_z_offset: f32,
    pub spawn_y_offset: f32,
    pub tab_reveal_opacity: f32,
    pub camera_lerp_rate: f32,
    pub enabled: bool,
}

impl Default for AnimConfig {
    fn default() -> Self {
        Self {
            curve: AnimCurveMode::default(),
            spring_duration: SPRING_DURATION_DEFAULT,
            spring_bounce: SPRING_BOUNCE_DEFAULT,
            pose_ease_rate: POSE_EASE_RATE,
            opacity_ease_rate: OPACITY_EASE_RATE,
            geom_snap_px: GEOM_SNAP_PX,
            spawn_z_offset: SPAWN_Z_OFFSET,
            spawn_y_offset: SPAWN_Y_OFFSET,
            tab_reveal_opacity: TAB_REVEAL_OPACITY,
            camera_lerp_rate: CAMERA_LERP_RATE,
            enabled: true,
        }
    }
}

impl AnimConfig {
    /// Closed-form [`Spring`] derived from `spring_duration` and `spring_bounce`.
    #[inline]
    #[must_use]
    pub const fn spring(&self) -> Spring {
        Spring::new(self.spring_duration, self.spring_bounce)
    }
}

/// Animated render-time visual state for one window slab.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimatedWindow {
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub opacity: f32,
}

#[derive(Clone, Copy, Debug, Default)]
struct WindowVelocities {
    translation: Vec3,
    rotation: Vec3,
    scale: f32,
    bounds: [f32; 3],
    clip_bounds: [f32; 3],
}

impl WindowVelocities {
    #[inline]
    fn clear(&mut self) {
        *self = Self::default();
    }

    #[inline]
    fn any_nonzero(&self) -> bool {
        self.translation != Vec3::ZERO
            || self.rotation != Vec3::ZERO
            || self.scale != 0.0
            || self.bounds.iter().any(|&v| v != 0.0)
            || self.clip_bounds.iter().any(|&v| v != 0.0)
    }
}

#[derive(Clone, Copy, Debug)]
struct WindowAnimState {
    pose: Transform3D,
    bounds: Bounds3D,
    clip_bounds: Bounds3D,
    vel: WindowVelocities,
    opacity: f32,
    was_visible: bool,
    last_seen_frame: u64,
}

/// Slot-clamped extents matching `WmState::place_workspace` so oversized `min_width`/`min_height`
/// windows never bleed over neighboring columns during or after animations.
fn target_clip_bounds(win: &Window) -> Bounds3D {
    if win.local_rect.width > 0.0 && win.local_rect.height > 0.0 {
        Bounds3D::volume(
            win.bounds.width.min(win.local_rect.width),
            win.bounds.height.min(win.local_rect.height),
            win.bounds.depth,
        )
    } else {
        win.bounds
    }
}

/// Per-window animator tracking smooth spring/exponential transitions while allowing zero-lag
/// direct pointer manipulation on a dragged/resized window.
#[derive(Clone, Debug, Default)]
pub struct WindowAnimator {
    entries: HashMap<WindowId, WindowAnimState>,
    frame: u64,
    config: AnimConfig,
}

impl WindowAnimator {
    /// Create an empty animator with default [`AnimConfig`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the live animation configuration (validated by its owner).
    pub fn set_config(&mut self, cfg: AnimConfig) {
        if cfg.curve != self.config.curve && cfg.curve == AnimCurveMode::Exponential {
            for entry in self.entries.values_mut() {
                entry.vel.clear();
            }
        }
        self.config = cfg;
    }

    /// Immediately snap every live window in `wm` to its authoritative `(pose, bounds, opacity)`
    /// and prune closed windows (e.g. right after boot or snapshot restore so the initial layout
    /// does not fly in awkwardly).
    pub fn snap_all(&mut self, wm: &WmState) {
        self.frame = self.frame.wrapping_add(1);
        let frame = self.frame;
        for (&id, win) in &wm.windows {
            self.entries.insert(
                id,
                WindowAnimState {
                    pose: win.pose,
                    bounds: win.bounds,
                    clip_bounds: target_clip_bounds(win),
                    vel: WindowVelocities::default(),
                    opacity: win.opacity,
                    was_visible: win.visible,
                    last_seen_frame: frame,
                },
            );
        }
        self.entries.retain(|_, e| e.last_seen_frame == frame);
    }

    /// Immediately snap every live window on `workspace` to its authoritative `(pose, bounds,
    /// opacity)` so multi-pane direct drags (coupled split dividers, live dock width resize)
    /// track the pointer 1:1 with zero rubber-band lag. Returns `true` if any window moved.
    pub fn snap_workspace(&mut self, wm: &WmState, workspace: WorkspaceId) -> bool {
        let frame = self.frame;
        let mut changed = false;
        for (&id, win) in &wm.windows {
            if wm.window_workspace.get(&id) != Some(&workspace) {
                continue;
            }
            let target_clip = target_clip_bounds(win);
            let next = WindowAnimState {
                pose: win.pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                vel: WindowVelocities::default(),
                opacity: win.opacity,
                was_visible: win.visible,
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || (prev.opacity - next.opacity).abs() > 0.0
                {
                    changed = true;
                }
            } else {
                changed = true;
            }
        }
        changed
    }

    /// Immediately snap every live window on `output` to its authoritative `(pose, bounds,
    /// opacity)` so OS window resizes track the swapchain 1:1 with zero rubber-banding. Leaves
    /// windows on other outputs untouched. Returns `true` if any window moved.
    pub fn snap_output(&mut self, wm: &WmState, output: OutputId) -> bool {
        let frame = self.frame;
        let mut changed = false;
        for (&id, win) in &wm.windows {
            let on_output = wm
                .window_workspace
                .get(&id)
                .and_then(|ws| wm.workspaces.get(ws))
                .is_some_and(|ws| ws.output == output);
            if !on_output {
                continue;
            }
            let target_clip = target_clip_bounds(win);
            let next = WindowAnimState {
                pose: win.pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                vel: WindowVelocities::default(),
                opacity: win.opacity,
                was_visible: win.visible,
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || (prev.opacity - next.opacity).abs() > 0.0
                {
                    changed = true;
                }
            } else {
                changed = true;
            }
        }
        changed
    }

    /// Remove a single window from the animator.
    pub fn forget(&mut self, id: WindowId) {
        self.entries.remove(&id);
    }

    /// Whether any currently shown window on `output` has an unsettled pose, bounds, clip,
    /// velocity, or opacity animation (or needs an initial spawn / tab-reveal step).
    #[must_use]
    pub fn has_pending_for_output(
        &self,
        wm: &WmState,
        output: OutputId,
        direct_drag_window: Option<WindowId>,
    ) -> bool {
        if !self.config.enabled {
            return false;
        }
        for (&id, win) in &wm.windows {
            if !wm.window_shown(id) {
                continue;
            }
            let on_output = wm
                .window_workspace
                .get(&id)
                .and_then(|ws| wm.workspaces.get(ws))
                .is_some_and(|ws| ws.output == output);
            if !on_output {
                continue;
            }
            let target_clip = target_clip_bounds(win);
            let Some(entry) = self.entries.get(&id) else {
                if direct_drag_window != Some(id) {
                    return true;
                }
                continue;
            };
            if !entry.was_visible {
                return true;
            }
            if (self.config.curve == AnimCurveMode::Spring && entry.vel.any_nonzero())
                || vec3_pending(entry.pose.translation, win.pose.translation)
                || quat_pending(entry.pose.rotation, win.pose.rotation)
                || scalar_pending(entry.pose.scale, win.pose.scale)
                || scalar_pending(entry.bounds.width, win.bounds.width)
                || scalar_pending(entry.bounds.height, win.bounds.height)
                || scalar_pending(entry.bounds.depth, win.bounds.depth)
                || scalar_pending(entry.clip_bounds.width, target_clip.width)
                || scalar_pending(entry.clip_bounds.height, target_clip.height)
                || scalar_pending(entry.clip_bounds.depth, target_clip.depth)
                || scalar_pending(entry.opacity, win.opacity)
            {
                return true;
            }
        }
        false
    }

    /// Synchronize and step window animations belonging ONLY to `output` by `dt_secs`, leaving
    /// windows on all other outputs completely untouched (for render-time mixed-rate stepping).
    /// Prunes entries for windows that no longer exist in `wm`.
    ///
    /// Returns `true` if any visible window on `output` moved under non-direct easing.
    pub fn sync_and_step_output(
        &mut self,
        wm: &WmState,
        output: OutputId,
        dt_secs: f32,
        direct_drag_window: Option<WindowId>,
    ) -> bool {
        if !self.config.enabled {
            self.snap_output(wm, output);
            self.entries.retain(|id, _| wm.windows.contains_key(id));
            return false;
        }
        let params = StepParams::from_config(&self.config, self.frame, dt_secs);

        let mut animating = false;
        for (&id, win) in &wm.windows {
            let on_output = wm
                .window_workspace
                .get(&id)
                .and_then(|ws| wm.workspaces.get(ws))
                .is_some_and(|ws| ws.output == output);
            if !on_output {
                continue;
            }
            let is_direct = direct_drag_window == Some(id);
            let shown = wm.window_shown(id);
            let win_moved =
                step_one_window(&mut self.entries, id, win, is_direct || !shown, params);
            if win_moved && !is_direct && shown {
                animating = true;
            }
        }
        self.entries.retain(|id, _| wm.windows.contains_key(id));
        animating
    }

    /// Synchronize with `wm`, step all window animations by `dt_secs`, snap `direct_drag_window`
    /// 1:1 with zero lag, and prune closed windows.
    ///
    /// Returns `(animating, moved_outputs)` where `moved_outputs` lists each unique [`OutputId`]
    /// that currently shows a window whose animated pose, bounds, or opacity changed on this tick.
    #[cfg(test)]
    pub fn sync_and_step_outputs(
        &mut self,
        wm: &WmState,
        dt_secs: f32,
        direct_drag_window: Option<WindowId>,
    ) -> (bool, Vec<OutputId>) {
        if !self.config.enabled {
            self.snap_all(wm);
            return (false, Vec::new());
        }
        self.frame = self.frame.wrapping_add(1);
        let frame = self.frame;
        let params = StepParams::from_config(&self.config, frame, dt_secs);

        let mut animating = false;
        let mut moved_outputs = Vec::new();

        for (&id, win) in &wm.windows {
            let is_direct = direct_drag_window == Some(id);
            let win_output = wm
                .window_workspace
                .get(&id)
                .and_then(|ws| wm.workspaces.get(ws))
                .map(|ws| ws.output);
            let win_moved = step_one_window(&mut self.entries, id, win, is_direct, params);
            if win_moved {
                if !is_direct {
                    animating = true;
                }
                if wm.window_shown(id) {
                    if let Some(out_id) = win_output {
                        if !moved_outputs.contains(&out_id) {
                            moved_outputs.push(out_id);
                        }
                    }
                }
            }
        }

        // Prune closed windows automatically.
        self.entries.retain(|_, e| e.last_seen_frame == frame);
        (animating, moved_outputs)
    }

    /// Synchronize with `wm`, step all window animations by `dt_secs`, snap `direct_drag_window`
    /// with zero lag, and prune closed windows.
    ///
    /// Returns `true` while any visible window still has active motion so the host keeps
    /// display-paced ticks until settled and sleeps at 0% CPU afterwards.
    #[cfg(test)]
    pub fn sync_and_step(
        &mut self,
        wm: &WmState,
        dt_secs: f32,
        direct_drag_window: Option<WindowId>,
    ) -> bool {
        self.sync_and_step_outputs(wm, dt_secs, direct_drag_window)
            .0
    }

    /// Return the animated transform, bounds, slot-clamped [`ClipBox`], and opacity for `win`.
    #[must_use]
    pub fn visual_window(&self, win: &Window) -> AnimatedWindow {
        let Some(entry) = self.entries.get(&win.id) else {
            return AnimatedWindow {
                transform: win.pose,
                bounds: win.bounds,
                clip: win.clip,
                opacity: win.opacity,
            };
        };
        let settled = entry.pose == win.pose
            && entry.bounds == win.bounds
            && entry.clip_bounds == target_clip_bounds(win);
        let clip = if settled {
            win.clip
        } else {
            win.clip
                .map(|_| ClipBox::from_slab(entry.pose, entry.clip_bounds))
        };
        AnimatedWindow {
            transform: entry.pose,
            bounds: entry.bounds,
            clip,
            opacity: entry.opacity,
        }
    }
}

#[derive(Clone, Copy)]
struct StepParams {
    frame: u64,
    dt: f32,
    curve: AnimCurveMode,
    spring: Spring,
    spring_omega: f32,
    alpha_pose: f32,
    alpha_opacity: f32,
    geom_snap: f32,
    spawn_y: f32,
    spawn_z: f32,
    tab_reveal: f32,
}

impl StepParams {
    fn from_config(cfg: &AnimConfig, frame: u64, dt_secs: f32) -> Self {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.1)
        } else {
            0.0
        };
        let spring = cfg.spring();
        Self {
            frame,
            dt,
            curve: cfg.curve,
            spring,
            spring_omega: omega(spring),
            alpha_pose: 1.0 - (-cfg.pose_ease_rate * dt).exp(),
            alpha_opacity: 1.0 - (-cfg.opacity_ease_rate * dt).exp(),
            geom_snap: cfg.geom_snap_px,
            spawn_y: cfg.spawn_y_offset,
            spawn_z: cfg.spawn_z_offset,
            tab_reveal: cfg.tab_reveal_opacity,
        }
    }
}

fn step_one_window(
    entries: &mut HashMap<WindowId, WindowAnimState>,
    id: WindowId,
    win: &Window,
    snap_directly: bool,
    p: StepParams,
) -> bool {
    let target_clip = target_clip_bounds(win);
    let entry = entries.entry(id).or_insert_with(|| {
        if snap_directly || !win.visible {
            WindowAnimState {
                pose: win.pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                vel: WindowVelocities::default(),
                opacity: win.opacity,
                was_visible: win.visible,
                last_seen_frame: p.frame,
            }
        } else {
            let mut spawn_pose = win.pose;
            spawn_pose.translation += Vec3::new(0.0, p.spawn_y, p.spawn_z);
            WindowAnimState {
                pose: spawn_pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                vel: WindowVelocities::default(),
                opacity: 0.0,
                was_visible: true,
                last_seen_frame: p.frame,
            }
        }
    });
    entry.last_seen_frame = p.frame;

    // Hidden windows (inactive tabs) track WM state silently without waking the loop.
    if !win.visible {
        entry.pose = win.pose;
        entry.bounds = win.bounds;
        entry.clip_bounds = target_clip;
        entry.vel.clear();
        entry.opacity = win.opacity;
        entry.was_visible = false;
        return false;
    }

    // Tab reveal transition: start at a subtle cross-fade opacity without flying in from Z.
    if !entry.was_visible {
        entry.was_visible = true;
        entry.pose = win.pose;
        entry.bounds = win.bounds;
        entry.clip_bounds = target_clip;
        entry.vel.clear();
        if snap_directly {
            entry.opacity = win.opacity;
        } else {
            entry.opacity = (win.opacity * p.tab_reveal).min(win.opacity);
        }
    }

    let mut win_moved = false;
    if snap_directly {
        entry.vel.clear();
        win_moved |= snap_vec3(&mut entry.pose.translation, win.pose.translation);
        win_moved |= snap_quat(&mut entry.pose.rotation, win.pose.rotation);
        win_moved |= snap_scalar(&mut entry.pose.scale, win.pose.scale);
        win_moved |= snap_scalar(&mut entry.bounds.width, win.bounds.width);
        win_moved |= snap_scalar(&mut entry.bounds.height, win.bounds.height);
        win_moved |= snap_scalar(&mut entry.bounds.depth, win.bounds.depth);
        win_moved |= snap_scalar(&mut entry.clip_bounds.width, target_clip.width);
        win_moved |= snap_scalar(&mut entry.clip_bounds.height, target_clip.height);
        win_moved |= snap_scalar(&mut entry.clip_bounds.depth, target_clip.depth);
        win_moved |= snap_scalar(&mut entry.opacity, win.opacity);
    } else {
        match p.curve {
            AnimCurveMode::Spring => {
                win_moved |= step_vec3_spring(
                    &mut entry.pose.translation,
                    &mut entry.vel.translation,
                    win.pose.translation,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_quat_spring(
                    &mut entry.pose.rotation,
                    &mut entry.vel.rotation,
                    win.pose.rotation,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    ROTATION_SNAP_RAD,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.pose.scale,
                    &mut entry.vel.scale,
                    win.pose.scale,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    SCALE_SNAP,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.bounds.width,
                    &mut entry.vel.bounds[0],
                    win.bounds.width,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.bounds.height,
                    &mut entry.vel.bounds[1],
                    win.bounds.height,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.bounds.depth,
                    &mut entry.vel.bounds[2],
                    win.bounds.depth,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.clip_bounds.width,
                    &mut entry.vel.clip_bounds[0],
                    target_clip.width,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.clip_bounds.height,
                    &mut entry.vel.clip_bounds[1],
                    target_clip.height,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_scalar_spring(
                    &mut entry.clip_bounds.depth,
                    &mut entry.vel.clip_bounds[2],
                    target_clip.depth,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
            }
            AnimCurveMode::Exponential => {
                win_moved |= step_vec3(
                    &mut entry.pose.translation,
                    win.pose.translation,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_quat(
                    &mut entry.pose.rotation,
                    win.pose.rotation,
                    p.alpha_pose,
                    ROTATION_SNAP_RAD,
                );
                win_moved |= step_scalar(
                    &mut entry.pose.scale,
                    win.pose.scale,
                    p.alpha_pose,
                    SCALE_SNAP,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.width,
                    win.bounds.width,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.height,
                    win.bounds.height,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.depth,
                    win.bounds.depth,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.width,
                    target_clip.width,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.height,
                    target_clip.height,
                    p.alpha_pose,
                    p.geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.depth,
                    target_clip.depth,
                    p.alpha_pose,
                    p.geom_snap,
                );
            }
        }
        // Opacity always uses smooth exponential fade so it stays strictly within `[0, 1]`.
        win_moved |= step_scalar(
            &mut entry.opacity,
            win.opacity,
            p.alpha_opacity,
            OPACITY_SNAP,
        );
    }
    win_moved
}

fn scalar_pending(cur: f32, target: f32) -> bool {
    target.is_finite() && (!cur.is_finite() || cur != target)
}

fn vec3_pending(cur: Vec3, target: Vec3) -> bool {
    target.is_finite() && (!cur.is_finite() || cur != target)
}

fn quat_pending(cur: glam::Quat, target: glam::Quat) -> bool {
    target.is_finite() && (!cur.is_finite() || cur != target)
}

fn snap_scalar(cur: &mut f32, target: f32) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() || *cur != target {
        *cur = target;
        true
    } else {
        false
    }
}

fn snap_vec3(cur: &mut Vec3, target: Vec3) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() || *cur != target {
        *cur = target;
        true
    } else {
        false
    }
}

fn snap_quat(cur: &mut glam::Quat, target: glam::Quat) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() || *cur != target {
        *cur = target;
        true
    } else {
        false
    }
}

fn step_scalar_spring(
    cur: &mut f32,
    vel: &mut f32,
    target: f32,
    spring: Spring,
    w: f32,
    dt: f32,
    snap: f32,
) -> bool {
    if !target.is_finite() {
        *vel = 0.0;
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        *vel = 0.0;
        return true;
    }
    if !vel.is_finite() {
        *vel = 0.0;
    }
    let diff = target - *cur;
    let vel_snap = snap * w;
    if diff == 0.0 && *vel == 0.0 {
        return false;
    }
    if diff.abs() <= snap && vel.abs() <= vel_snap {
        *cur = target;
        *vel = 0.0;
        return true;
    }
    let prev_x = *cur;
    let prev_v = *vel;
    let next = sample(spring, prev_x, prev_v, target, dt);
    if (dt > 0.0 && next.x == prev_x && next.v == prev_v)
        || ((target - next.x).abs() <= snap && next.v.abs() <= vel_snap)
    {
        *cur = target;
        *vel = 0.0;
    } else {
        *cur = next.x;
        *vel = next.v;
    }
    true
}

fn step_vec3_spring(
    cur: &mut Vec3,
    vel: &mut Vec3,
    target: Vec3,
    spring: Spring,
    w: f32,
    dt: f32,
    snap: f32,
) -> bool {
    if !target.is_finite() {
        *vel = Vec3::ZERO;
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        *vel = Vec3::ZERO;
        return true;
    }
    if !vel.is_finite() {
        *vel = Vec3::ZERO;
    }
    let diff = target - *cur;
    let vel_snap = snap * w;
    if diff == Vec3::ZERO && *vel == Vec3::ZERO {
        return false;
    }
    if diff.length() <= snap && vel.length() <= vel_snap {
        *cur = target;
        *vel = Vec3::ZERO;
        return true;
    }
    let px = sample(spring, cur.x, vel.x, target.x, dt);
    let py = sample(spring, cur.y, vel.y, target.y, dt);
    let pz = sample(spring, cur.z, vel.z, target.z, dt);
    let next_pos = Vec3::new(px.x, py.x, pz.x);
    let next_vel = Vec3::new(px.v, py.v, pz.v);
    if (dt > 0.0 && next_pos == *cur && next_vel == *vel)
        || ((target - next_pos).length() <= snap && next_vel.length() <= vel_snap)
    {
        *cur = target;
        *vel = Vec3::ZERO;
    } else {
        *cur = next_pos;
        *vel = next_vel;
    }
    true
}

/// Shortest-arc axis-angle vector taking `target` to `cur` (`cur ≈ from_scaled_axis(log) * target`).
fn quat_offset_axis_angle(cur: glam::Quat, target: glam::Quat) -> Vec3 {
    let aligned_target = if cur.dot(target) < 0.0 {
        -target
    } else {
        target
    };
    let delta = (cur * aligned_target.conjugate()).normalize();
    let delta = if delta.w < 0.0 { -delta } else { delta };
    let (axis, angle) = delta.to_axis_angle();
    if angle.is_finite() && axis.is_finite() {
        axis * angle
    } else {
        Vec3::ZERO
    }
}

fn step_quat_spring(
    cur: &mut glam::Quat,
    vel: &mut Vec3,
    target: glam::Quat,
    spring: Spring,
    w: f32,
    dt: f32,
    snap_rad: f32,
) -> bool {
    if !target.is_finite() {
        *vel = Vec3::ZERO;
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        *vel = Vec3::ZERO;
        return true;
    }
    if !vel.is_finite() {
        *vel = Vec3::ZERO;
    }
    let offset = quat_offset_axis_angle(*cur, target);
    let angle = offset.length();
    let vel_snap = snap_rad * w;
    if angle == 0.0 && *vel == Vec3::ZERO {
        return false;
    }
    if angle <= snap_rad && vel.length() <= vel_snap {
        *cur = target;
        *vel = Vec3::ZERO;
        return true;
    }
    let px = sample(spring, offset.x, vel.x, 0.0, dt);
    let py = sample(spring, offset.y, vel.y, 0.0, dt);
    let pz = sample(spring, offset.z, vel.z, 0.0, dt);
    let next_off = Vec3::new(px.x, py.x, pz.x);
    let next_vel = Vec3::new(px.v, py.v, pz.v);
    if (dt > 0.0 && next_off == offset && next_vel == *vel)
        || (next_off.length() <= snap_rad && next_vel.length() <= vel_snap)
    {
        *cur = target;
        *vel = Vec3::ZERO;
    } else {
        let aligned_target = if cur.dot(target) < 0.0 {
            -target
        } else {
            target
        };
        *cur = (glam::Quat::from_scaled_axis(next_off) * aligned_target).normalize();
        *vel = next_vel;
    }
    true
}

fn step_scalar(cur: &mut f32, target: f32, alpha: f32, snap: f32) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        return true;
    }
    let diff = target - *cur;
    if diff == 0.0 {
        return false;
    }
    if diff.abs() <= snap {
        *cur = target;
        return true;
    }
    let prev = *cur;
    let next = prev + diff * alpha;
    if (alpha > 0.0 && next == prev) || (target - next).abs() <= snap {
        *cur = target;
    } else {
        *cur = next;
    }
    true
}

fn step_vec3(cur: &mut Vec3, target: Vec3, alpha: f32, snap: f32) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        return true;
    }
    let diff = target - *cur;
    let dist = diff.length();
    if dist == 0.0 {
        return false;
    }
    if dist <= snap {
        *cur = target;
        return true;
    }
    let prev = *cur;
    let next = prev + diff * alpha;
    if (alpha > 0.0 && next == prev) || (target - next).length() <= snap {
        *cur = target;
    } else {
        *cur = next;
    }
    true
}

fn step_quat(cur: &mut glam::Quat, target: glam::Quat, alpha: f32, snap_rad: f32) -> bool {
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        return true;
    }
    let aligned_target = if cur.dot(target) < 0.0 {
        -target
    } else {
        target
    };
    let angle = cur.angle_between(aligned_target);
    if !angle.is_finite() || angle == 0.0 {
        return false;
    }
    if angle <= snap_rad {
        *cur = target;
        return true;
    }
    let prev = *cur;
    let next = prev.slerp(aligned_target, alpha).normalize();
    if (alpha > 0.0 && next == prev) || next.angle_between(aligned_target) <= snap_rad {
        *cur = target;
    } else {
        *cur = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use glyph_wm::{CameraProjection, Direction, SurfaceId, WindowSpec, WmAction};

    use super::*;

    fn test_wm() -> (WmState, WindowId, WindowId) {
        let mut wm = WmState::new();
        wm.add_output("out-1", (1600.0, 1000.0), 1.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "w1", "term"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "w2", "term"))
            .unwrap();
        (wm, w1, w2)
    }

    #[test]
    fn snap_all_settles_immediately_without_spawn_fly_in() {
        let (wm, w1, w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        assert_eq!(anim.entries.len(), 2);
        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        let v1 = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(v1.transform, wm.windows[&w1].pose);
        assert_eq!(v1.bounds, wm.windows[&w1].bounds);
        assert_eq!(v1.opacity, 1.0);
        let v2 = anim.visual_window(&wm.windows[&w2]);
        assert_eq!(v2.transform, wm.windows[&w2].pose);
    }

    #[test]
    fn freshly_opened_window_fades_and_eases_into_place_in_3d_then_sleeps() {
        let (mut wm, w1, _) = test_wm();
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);

        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(3), "w3", "term"))
            .unwrap();
        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, None));

        let v3 = anim.visual_window(&wm.windows[&w3]);
        assert!(
            v3.opacity > 0.0 && v3.opacity < 1.0,
            "opacity={}",
            v3.opacity
        );
        assert!(
            v3.transform.translation.z < wm.windows[&w3].pose.translation.z,
            "spawn should ease forward from SPAWN_Z_OFFSET in 3D Perspective"
        );
        // Existing w1 stays at full opacity.
        assert_eq!(anim.visual_window(&wm.windows[&w1]).opacity, 1.0);

        // Converges and eventually reports false (idle).
        let mut settled = false;
        for _ in 0..180 {
            if !anim.sync_and_step(&wm, 1.0 / 60.0, None) {
                settled = true;
                break;
            }
        }
        assert!(settled, "animator must converge and settle to idle");
        let final_v3 = anim.visual_window(&wm.windows[&w3]);
        assert_eq!(final_v3.transform, wm.windows[&w3].pose);
        assert_eq!(final_v3.bounds, wm.windows[&w3].bounds);
        assert_eq!(final_v3.opacity, wm.windows[&w3].opacity);
    }

    #[test]
    fn column_move_glides_smoothly_in_overview_and_recomputes_clip_box() {
        let (mut wm, w1, w2) = test_wm();
        wm.dispatch(WmAction::ToggleOverview);
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        let old_w2_x = wm.windows[&w2].pose.translation.x;

        // Swap columns left so w2 moves left and w1 moves right.
        wm.dispatch(WmAction::MoveDir(Direction::Left));
        let new_w2_x = wm.windows[&w2].pose.translation.x;
        assert!(new_w2_x < old_w2_x);

        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, None));
        let mid = anim.visual_window(&wm.windows[&w2]);
        assert!(
            mid.transform.translation.x < old_w2_x && mid.transform.translation.x > new_w2_x,
            "mid x={} should lie strictly between {} and {}",
            mid.transform.translation.x,
            new_w2_x,
            old_w2_x
        );
        // Recomputed ClipBox contains the animated center of the moving slab.
        let mid_center = mid.transform.transform_point(Vec3::new(
            mid.bounds.width * 0.5,
            -mid.bounds.height * 0.5,
            0.0,
        ));
        assert!(mid.clip.expect("clip").contains_world(mid_center));
        let _ = w1;
    }

    #[test]
    fn direct_drag_window_snaps_with_zero_lag_while_neighbors_glide_in_3d() {
        let (mut wm, w1, w2) = test_wm();
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFloating);
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);

        // Move floating window w2 directly AND resize tiled w1 via preset cycle.
        wm.dispatch(WmAction::MoveFloating {
            window: w2,
            x: 340.0,
            y: 220.0,
        });
        let old_w1_w = anim.visual_window(&wm.windows[&w1]).bounds.width;
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::CycleWidthPreset { forward: true });
        let target_w1_w = wm.windows[&w1].bounds.width;
        assert!((target_w1_w - old_w1_w).abs() > 10.0);

        // Single step with direct_drag_window = Some(w2): w2 snaps 1:1 immediately, w1 eases!
        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, Some(w2)));
        let v2 = anim.visual_window(&wm.windows[&w2]);
        assert_eq!(v2.transform, wm.windows[&w2].pose);
        assert_eq!(v2.bounds, wm.windows[&w2].bounds);

        let v1 = anim.visual_window(&wm.windows[&w1]);
        assert!(
            (v1.bounds.width - target_w1_w).abs() > 1.0,
            "neighboring tiled window should still be easing smoothly in 3D Perspective"
        );
    }

    #[test]
    fn closed_windows_are_pruned_and_forget_removes_entry() {
        let (mut wm, w1, w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        assert_eq!(anim.entries.len(), 2);

        wm.dispatch(WmAction::CloseWindow(w2));
        anim.sync_and_step(&wm, 1.0 / 60.0, None);
        assert_eq!(anim.entries.len(), 1);

        anim.forget(w1);
        assert!(anim.entries.is_empty());
    }

    #[test]
    fn oversized_min_width_window_preserves_slot_clamped_clip_and_nan_never_latches() {
        let mut wm = WmState::new();
        wm.add_output("out-1", (1600.0, 900.0), 1.0);
        let mut spec = WindowSpec::new(SurfaceId(10), "wide", "glyph.wayland");
        spec.constraints.min_width = 1200.0;
        let w1 = wm.open_window(spec).expect("w1");
        let _w2 = wm
            .open_window(WindowSpec::new(SurfaceId(11), "b", "glyph.terminal"))
            .expect("w2");
        let win1 = &wm.windows[&w1];
        assert!(
            win1.bounds.width > win1.local_rect.width,
            "min_width exceeds half-screen slot"
        );
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        let vis = anim.visual_window(win1);
        // Settled clip must match WM's slot-clamped ClipBox verbatim (never bleed into neighbor!).
        assert_eq!(vis.clip, win1.clip);

        // Non-finite target must not latch `sync_and_step` into infinite Poll.
        wm.windows.get_mut(&w1).unwrap().pose.translation.x = f32::NAN;
        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        assert!(anim
            .visual_window(&wm.windows[&w1])
            .transform
            .translation
            .x
            .is_finite());
    }

    #[test]
    fn disabled_animator_snaps_immediately_on_tick_and_returns_false() {
        let (mut wm, w1, w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);

        anim.set_config(AnimConfig {
            enabled: false,
            ..AnimConfig::default()
        });

        // Open a new window and move columns: tick() must snap immediately and return false.
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(3), "w3", "term"))
            .unwrap();
        wm.dispatch(WmAction::MoveDir(Direction::Left));

        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        for id in [w1, w2, w3] {
            let v = anim.visual_window(&wm.windows[&id]);
            assert_eq!(v.transform, wm.windows[&id].pose);
            assert_eq!(v.bounds, wm.windows[&id].bounds);
            assert_eq!(v.opacity, wm.windows[&id].opacity);
        }
        assert_eq!(anim.entries.len(), 3);

        // Closing a window while disabled still prunes its entry cleanly.
        wm.dispatch(WmAction::CloseWindow(w3));
        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        assert_eq!(anim.entries.len(), 2);

        // Re-enable in 3D Perspective, start a move mid-flight, then disable mid-flight: next tick snaps & stops.
        wm.dispatch(WmAction::SetProjection(CameraProjection::Perspective));
        anim.set_config(AnimConfig::default());
        let prev_w1_x = wm.windows[&w1].pose.translation.x;
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::MoveDir(Direction::Right));
        assert_ne!(wm.windows[&w1].pose.translation.x, prev_w1_x);
        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, None));
        assert_ne!(
            anim.visual_window(&wm.windows[&w1]).transform,
            wm.windows[&w1].pose
        );
        anim.set_config(AnimConfig {
            enabled: false,
            ..AnimConfig::default()
        });
        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        for id in [w1, w2] {
            assert_eq!(
                anim.visual_window(&wm.windows[&id]).transform,
                wm.windows[&id].pose
            );
        }
    }

    #[test]
    fn ortho_2d_layout_changes_ease_smoothly_while_direct_drag_and_snap_output_snap() {
        let (mut wm, w1, w2) = test_wm();
        let (out2, ws2) = wm.add_output("out-2", (1200.0, 800.0), 1.0);
        let mut spec3 = WindowSpec::new(SurfaceId(3), "w3", "term");
        spec3.workspace = Some(ws2);
        let w3 = wm.open_window(spec3).unwrap();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;

        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);

        let settle = |anim: &mut WindowAnimator, wm: &WmState| {
            let mut settled = false;
            for _ in 0..180 {
                if !anim.sync_and_step(wm, 1.0 / 60.0, None) {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "animator must converge and settle to idle");
        };

        // 1. In 2D Ortho (`!overview && Ortho`), pane swap glides smoothly over ticks and settles.
        let old_w2_x = wm.windows[&w2].pose.translation.x;
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::MoveDir(Direction::Left));
        let new_w2_x = wm.windows[&w2].pose.translation.x;
        assert!(new_w2_x < old_w2_x);
        let (still_anim, moved) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, None);
        assert!(
            still_anim,
            "2D Ortho pane swap must ease smoothly over ticks"
        );
        assert_eq!(moved, vec![out1]);
        let mid_w2 = anim.visual_window(&wm.windows[&w2]);
        assert!(
            mid_w2.transform.translation.x < old_w2_x && mid_w2.transform.translation.x > new_w2_x,
            "mid x={} should lie strictly between {} and {}",
            mid_w2.transform.translation.x,
            new_w2_x,
            old_w2_x
        );
        let mid_center = mid_w2.transform.transform_point(Vec3::new(
            mid_w2.bounds.width * 0.5,
            -mid_w2.bounds.height * 0.5,
            0.0,
        ));
        assert!(mid_w2.clip.expect("clip").contains_world(mid_center));
        settle(&mut anim, &wm);
        assert_eq!(
            anim.visual_window(&wm.windows[&w1]).transform,
            wm.windows[&w1].pose
        );
        assert_eq!(
            anim.visual_window(&wm.windows[&w2]).transform,
            wm.windows[&w2].pose
        );

        // 2. Fullscreen enter & exit ease smoothly with animated ClipBox::from_slab, then settle.
        wm.dispatch(WmAction::FocusWindow(w1));
        let tiled_w1 = wm.windows[&w1].bounds.width;
        wm.dispatch(WmAction::ToggleFullscreen);
        let fs_w1 = wm.windows[&w1].bounds.width;
        assert!(fs_w1 > tiled_w1 + 10.0);
        let (still_fs, moved_fs) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, None);
        assert!(still_fs, "2D Ortho fullscreen enter must ease smoothly");
        assert_eq!(moved_fs, vec![out1]);
        let mid_fs = anim.visual_window(&wm.windows[&w1]);
        assert!(
            mid_fs.bounds.width > tiled_w1 && mid_fs.bounds.width < fs_w1,
            "fullscreen mid width={} must lie strictly between {} and {}",
            mid_fs.bounds.width,
            tiled_w1,
            fs_w1
        );
        assert_eq!(
            mid_fs.clip,
            Some(ClipBox::from_slab(mid_fs.transform, mid_fs.bounds))
        );
        settle(&mut anim, &wm);
        let settled_fs = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(settled_fs.bounds, wm.windows[&w1].bounds);
        assert_eq!(settled_fs.transform, wm.windows[&w1].pose);
        assert_eq!(settled_fs.clip, wm.windows[&w1].clip);

        wm.dispatch(WmAction::ToggleFullscreen);
        let (still_exit, moved_exit) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, None);
        assert!(still_exit, "2D Ortho fullscreen exit must ease smoothly");
        assert_eq!(moved_exit, vec![out1]);
        let mid_exit = anim.visual_window(&wm.windows[&w1]);
        assert!(mid_exit.bounds.width < fs_w1 && mid_exit.bounds.width > tiled_w1);
        settle(&mut anim, &wm);
        assert_eq!(
            anim.visual_window(&wm.windows[&w1]).bounds,
            wm.windows[&w1].bounds
        );

        // 3. Full-width toggle in 2D Ortho eases smoothly to target width and settles.
        wm.dispatch(WmAction::ToggleFullWidth);
        let fw_w1 = wm.windows[&w1].bounds.width;
        assert!(fw_w1 > tiled_w1 + 10.0);
        let (still_fw, _) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, None);
        assert!(still_fw, "2D Ortho ToggleFullWidth must ease smoothly");
        let mid_fw = anim.visual_window(&wm.windows[&w1]).bounds.width;
        assert!(mid_fw > tiled_w1 && mid_fw < fw_w1);
        settle(&mut anim, &wm);
        wm.dispatch(WmAction::ToggleFullWidth);
        settle(&mut anim, &wm);

        // 4. Direct pointer drag in 2D Ortho snaps the dragged window immediately with zero lag
        //    while another window's programmatic layout transition still eases smoothly.
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFloating);
        anim.snap_all(&wm);
        wm.dispatch(WmAction::MoveFloating {
            window: w2,
            x: 340.0,
            y: 220.0,
        });
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::CycleWidthPreset { forward: true });
        let (still_drag, _) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, Some(w2));
        assert!(
            still_drag,
            "neighboring programmatic preset change must ease while w2 drags"
        );
        assert_eq!(
            anim.visual_window(&wm.windows[&w2]).transform,
            wm.windows[&w2].pose,
            "direct pointer drag in 2D Ortho must snap immediately with zero lag"
        );
        assert_eq!(
            anim.visual_window(&wm.windows[&w2]).bounds,
            wm.windows[&w2].bounds
        );
        assert!(
            (anim.visual_window(&wm.windows[&w1]).bounds.width - wm.windows[&w1].bounds.width)
                .abs()
                > 1.0
        );

        // 5. OS resize (`snap_output(out1)`) snaps easing windows on out1 immediately while
        //    leaving easing 2D Ortho windows on out2 untouched.
        wm.dispatch(WmAction::FocusWindow(w3));
        wm.dispatch(WmAction::CycleWidthPreset { forward: true });
        let (out2_anim, _) = anim.sync_and_step_outputs(&wm, 1.0 / 60.0, None);
        assert!(out2_anim);
        let mid_w3 = anim.visual_window(&wm.windows[&w3]).bounds.width;
        assert!((mid_w3 - wm.windows[&wm.windows[&w3].id].bounds.width).abs() > 1.0);

        assert!(anim.snap_output(&wm, out1));
        assert_eq!(
            anim.visual_window(&wm.windows[&w1]).bounds,
            wm.windows[&w1].bounds,
            "snap_output(out1) must snap out1 immediately"
        );
        assert_eq!(
            anim.visual_window(&wm.windows[&w3]).bounds.width,
            mid_w3,
            "snap_output(out1) must not disturb easing windows on out2 ({out2:?})"
        );
    }

    #[test]
    fn sync_and_step_output_isolates_sibling_outputs_and_preserves_their_entries() {
        let mut wm = WmState::new();
        let (out1, ws1) = wm.add_output("out-fast", (1280.0, 800.0), 1.0);
        let (out2, ws2) = wm.add_output("out-slow", (1280.0, 800.0), 1.0);

        let open_on = |wm: &mut WmState, ws: WorkspaceId, sid: u64, title: &str| {
            let mut spec = WindowSpec::new(SurfaceId(sid), title, "term");
            spec.workspace = Some(ws);
            wm.open_window(spec).unwrap()
        };
        let w1 = open_on(&mut wm, ws1, 1, "a1");
        let _w1b = open_on(&mut wm, ws1, 2, "a2");
        let w2 = open_on(&mut wm, ws2, 3, "b1");
        let _w2b = open_on(&mut wm, ws2, 4, "b2");

        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        assert!(!anim.has_pending_for_output(&wm, out1, None));
        assert!(!anim.has_pending_for_output(&wm, out2, None));

        // Trigger layout transitions on BOTH outputs.
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::ToggleFullscreen);
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::ToggleFullscreen);
        assert!(anim.has_pending_for_output(&wm, out1, None));
        assert!(anim.has_pending_for_output(&wm, out2, None));

        let w1_before = anim.visual_window(&wm.windows[&w1]).bounds.width;
        let w2_before = anim.visual_window(&wm.windows[&w2]).bounds.width;

        // Stepping ONLY out1 advances w1 and leaves w2's entry completely untouched (and not pruned!).
        assert!(anim.sync_and_step_output(&wm, out1, 1.0 / 240.0, None));
        assert!(anim.visual_window(&wm.windows[&w1]).bounds.width > w1_before);
        assert_eq!(
            anim.visual_window(&wm.windows[&w2]).bounds.width,
            w2_before,
            "stepping out1 must not step or prune out2's animated window"
        );
        assert!(anim.has_pending_for_output(&wm, out2, None));

        // Now stepping out2 advances w2 by its own 60 Hz dt.
        assert!(anim.sync_and_step_output(&wm, out2, 1.0 / 60.0, None));
        assert!(anim.visual_window(&wm.windows[&w2]).bounds.width > w2_before);
    }

    #[test]
    fn spring_mode_preserves_momentum_on_mid_flight_retarget_and_matches_across_refresh_rates() {
        let (mut wm, _w1, w2) = test_wm();
        let mut anim_60 = WindowAnimator::new();
        let mut anim_240 = WindowAnimator::new();
        anim_60.snap_all(&wm);
        anim_240.snap_all(&wm);

        // Start a leftward column move and step for 66.7 ms at 60 Hz (4 steps) vs 240 Hz (16 steps).
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::MoveDir(Direction::Left));
        for _ in 0..4 {
            assert!(anim_60.sync_and_step(&wm, 1.0 / 60.0, None));
        }
        for _ in 0..16 {
            assert!(anim_240.sync_and_step(&wm, 1.0 / 240.0, None));
        }
        let x_60 = anim_60
            .visual_window(&wm.windows[&w2])
            .transform
            .translation
            .x;
        let x_240 = anim_240
            .visual_window(&wm.windows[&w2])
            .transform
            .translation
            .x;
        assert!(
            (x_60 - x_240).abs() < 0.05,
            "closed-form spring must be frame-rate independent: 60Hz={x_60}, 240Hz={x_240}"
        );

        // Mid-flight reversal: move w2 back right while carrying strong negative velocity.
        let x_before_rev = x_60;
        wm.dispatch(WmAction::MoveDir(Direction::Right));
        assert!(anim_60.sync_and_step(&wm, 0.002, None));
        let x_after_2ms = anim_60
            .visual_window(&wm.windows[&w2])
            .transform
            .translation
            .x;
        assert!(
            x_after_2ms < x_before_rev,
            "conserved negative velocity must carry smoothly past retarget point before reversing: before={x_before_rev}, after={x_after_2ms}"
        );
    }

    #[test]
    fn underdamped_spring_overshoots_and_keeps_output_pending_until_velocity_settles() {
        let (mut wm, w1, _w2) = test_wm();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            curve: AnimCurveMode::Spring,
            spring_duration: 0.25,
            spring_bounce: 0.35,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::ToggleFullscreen);
        let target_w = wm.windows[&w1].bounds.width;

        let mut max_w = 0.0f32;
        let mut settled = false;
        for _ in 0..240 {
            let moving = anim.sync_and_step_output(&wm, out1, 1.0 / 120.0, None);
            let cur_w = anim.visual_window(&wm.windows[&w1]).bounds.width;
            max_w = max_w.max(cur_w);
            if !moving {
                settled = true;
                break;
            }
        }
        assert!(settled, "bouncy spring must eventually settle");
        assert!(
            max_w > target_w + 5.0,
            "underdamped spring should overshoot target width {target_w}: peak={max_w}"
        );
        assert!(!anim.has_pending_for_output(&wm, out1, None));
    }

    #[test]
    fn exponential_curve_mode_preserves_classic_first_order_ease() {
        let (mut wm, w1, _w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            curve: AnimCurveMode::Exponential,
            pose_ease_rate: 10.0,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        let start_w = wm.windows[&w1].bounds.width;
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::ToggleFullscreen);
        let target_w = wm.windows[&w1].bounds.width;
        let dt = 1.0 / 60.0;
        assert!(anim.sync_and_step(&wm, dt, None));
        let expected = start_w + (target_w - start_w) * (1.0 - (-10.0 * dt).exp());
        let got = anim.visual_window(&wm.windows[&w1]).bounds.width;
        assert!(
            (got - expected).abs() < 1e-3,
            "got={got}, expected={expected}"
        );
    }
}
