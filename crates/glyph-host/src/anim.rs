//! Smooth per-window animated transform & bounds interpolation for column moves, insertions,
//! resizes, tab switches, and floating window transitions.
//!
//! Supports closed-form analytical spring physics ([`AnimCurveMode::Spring`], default — powered
//! by `glyph-motion` using persistent `(Segment, elapsed)` channels so mid-flight retargets
//! preserve velocity, frames never accumulate integrator drift, and every config settles within
//! `MAX_SETTLE` via the C2 quintic settle taper) as well as classic 1st-order exponential easing
//! ([`AnimCurveMode::Exponential`]).
//!
//! Translation and rotation honor `spring_bounce`; window sizes (`bounds`, `clip_bounds`) and
//! `scale` use critically damped `spring.flat()` with non-negative floors so shrinking a slab
//! never produces negative extents or bleeds past neighboring columns.

use std::collections::HashMap;

use glam::Vec3;
use glyph_motion::{omega, pose, retarget_at, segment, Form, Segment, Spring, GLIDE};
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
/// Minimum positive animated uniform scale floor.
const MIN_ANIM_SCALE: f32 = 1e-3;
/// Snap threshold for quaternion rotation angle (radians).
pub const ROTATION_SNAP_RAD: f32 = 1e-3;
/// Initial Z offset applied to freshly opened windows before easing into place.
pub const SPAWN_Z_OFFSET: f32 = -18.0;
/// Initial world Y offset applied to freshly opened windows before easing into place.
pub const SPAWN_Y_OFFSET: f32 = -12.0;
/// Starting opacity when a hidden tab becomes the active visible tab.
pub const TAB_REVEAL_OPACITY: f32 = 0.55;
/// Initial uniform scale factor for [`PaneTransitionMode::ScaleFade`] freshly opened windows.
const OPEN_SCALE_FADE_START: f32 = 0.92;
/// Initial uniform scale factor for [`PaneTransitionMode::Pop3d`] freshly opened windows.
const OPEN_POP3D_SCALE_START: f32 = 0.90;
/// Extra Z offset added on top of `spawn_z_offset` for [`PaneTransitionMode::Pop3d`] spawns.
const OPEN_POP3D_EXTRA_Z: f32 = -12.0;
/// Initial X-axis pitch tilt (degrees) for [`PaneTransitionMode::Pop3d`] freshly opened windows.
const OPEN_POP3D_TILT_DEG: f32 = 6.0;
/// Initial clip reveal fraction for [`PaneTransitionMode::Unfurl`] freshly opened windows.
const OPEN_UNFURL_START: f32 = 0.15;
/// Snap threshold for normalized `[0, 1]` unfurl reveal progress.
const UNFURL_SNAP: f32 = 0.005;

/// Apply an additional uniform scale `factor` around the front-face visual center of a slab
/// anchored at top-left `pose` with extents `bounds` (`+X` right, `-Y` down in slab space).
///
/// Because `glyph_compose::slab_model` scales about local `(0, 0, 0)` (top-left), shifting
/// `pose.translation` by `pose.rotation * ((w * 0.5, -h * 0.5, 0) * pose.scale * (1.0 - factor))`
/// keeps the slab's world-space visual center invariant while blooming or receding symmetrically.
#[inline]
#[must_use]
pub(crate) fn pivot_centered_scale(
    mut pose: Transform3D,
    bounds: Bounds3D,
    factor: f32,
) -> Transform3D {
    let f = if factor.is_finite() {
        factor.max(MIN_ANIM_SCALE)
    } else {
        1.0
    };
    if (f - 1.0).abs() <= f32::EPSILON {
        return pose;
    }
    let w = if bounds.width.is_finite() {
        bounds.width.max(0.0)
    } else {
        0.0
    };
    let h = if bounds.height.is_finite() {
        bounds.height.max(0.0)
    } else {
        0.0
    };
    let s = if pose.scale.is_finite() {
        pose.scale
    } else {
        1.0
    };
    let rot = if pose.rotation.is_finite() {
        pose.rotation
    } else {
        glam::Quat::IDENTITY
    };
    let center_local = Vec3::new(w * 0.5, -h * 0.5, 0.0);
    pose.translation += rot * (center_local * (s * (1.0 - f)));
    pose.scale = s * f;
    pose
}

/// Motion law driving per-window pose and bounds transitions in [`WindowAnimator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimCurveMode {
    /// Closed-form analytical spring (`glyph-motion`): persistent `(Segment, elapsed)` channels
    /// preserving velocity across mid-flight translation/size retargets (and collinear-exact
    /// tangent-space angular velocity for rotation), with zero frame-rate drift and bounded
    /// `MAX_SETTLE` C2 quintic settle taper.
    #[default]
    Spring,
    /// Classic 1st-order exponential lerp (`1 - exp(-pose_ease_rate * dt)`).
    Exponential,
}

/// Visual transition preset applied when opening and closing content panes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneTransitionMode {
    /// Classic instant open/close with no scale, clip-reveal, or closing ghost animation.
    Off,
    /// Centered subtle scale (`0.92 -> 1.0`) + opacity fade in on open and receding scale-fade
    /// ghost on close.
    #[default]
    ScaleFade,
    /// Razor-sharp 1:1 `ClipBox` unfurl from the leading edge on open + clip-collapse fade ghost
    /// on close (matches the dock drawer language with zero text scaling).
    Unfurl,
    /// Centered scale + subtle Z-depth and gentle 3D pitch tilt easing flat on open and dipping
    /// away on close.
    #[serde(rename = "pop_3d", alias = "pop3d")]
    Pop3d,
}

/// Live-patchable motion and easing configuration for [`WindowAnimator`] and camera smoothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimConfig {
    pub curve: AnimCurveMode,
    pub pane_transition: PaneTransitionMode,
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
            pane_transition: PaneTransitionMode::default(),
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

/// Last-drawn visual pose and workspace ownership captured from [`WindowAnimator`] right before
/// `close_surface` tears down a closed window's provider, used to seed a visual-only closing ghost.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClosingWindowPose {
    pub output_id: OutputId,
    pub workspace: Option<WorkspaceId>,
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub focused: bool,
    pub floating: bool,
    pub fullscreen: bool,
    pub opacity: f32,
}

/// Persistent closed-form spring segment paired with its elapsed clock so `pose(seg, elapsed)`
/// accumulates zero per-frame re-segmentation drift and reaches `SETTLE_TAPER_START` /
/// `MAX_SETTLE` cleanly.
#[derive(Clone, Copy, Debug)]
struct SpringChannel {
    seg: Segment,
    elapsed: f32,
    spring: Spring,
}

impl SpringChannel {
    #[inline]
    fn rest(at: f32) -> Self {
        let x = if at.is_finite() { at } else { 0.0 };
        Self {
            seg: Segment {
                target: x,
                x0: x,
                v0: 0.0,
                form: Form::Rest,
            },
            elapsed: 0.0,
            spring: GLIDE.enter,
        }
    }

    #[inline]
    fn is_active(&self) -> bool {
        !matches!(self.seg.form, Form::Rest)
    }

    #[inline]
    fn snap(&mut self, at: f32) {
        *self = Self::rest(at);
    }

    #[inline]
    fn current_vel(&self) -> f32 {
        if self.is_active() {
            pose(self.seg, self.elapsed).v
        } else {
            0.0
        }
    }

    /// Advance this scalar channel toward `target` under `spring` by `dt`, returning `true` if
    /// the scalar moved or is still settling.
    fn step(
        &mut self,
        cur: &mut f32,
        target: f32,
        spring: Spring,
        w: f32,
        dt: f32,
        snap: f32,
    ) -> bool {
        if !target.is_finite() {
            self.snap(if cur.is_finite() { *cur } else { 0.0 });
            return false;
        }
        if !cur.is_finite() {
            *cur = target;
            self.snap(target);
            return true;
        }

        // Re-anchor segment if starting from rest, if target/spring changed, or if `cur` was
        // modified externally (e.g. spawn offset or clamp).
        if !self.is_active() {
            let diff = target - *cur;
            if diff == 0.0 {
                return false;
            }
            if diff.abs() <= snap {
                *cur = target;
                self.snap(target);
                return true;
            }
            self.seg = segment(spring, *cur, 0.0, target);
            self.elapsed = 0.0;
            self.spring = spring;
        } else if self.seg.target != target || self.spring != spring {
            self.seg = retarget_at(spring, self.seg, self.elapsed, target);
            self.elapsed = 0.0;
            self.spring = spring;
        }

        let prev_x = *cur;
        let prev_v = self.current_vel();
        self.elapsed += dt;
        let next = pose(self.seg, self.elapsed);
        let vel_snap = snap * w;

        if self.elapsed >= glyph_motion::MAX_SETTLE
            || (dt > 0.0 && next.x == prev_x && next.v == prev_v)
            || ((target - next.x).abs() <= snap && next.v.abs() <= vel_snap)
        {
            *cur = target;
            self.snap(target);
        } else {
            *cur = next.x;
        }
        true
    }
}

#[derive(Clone, Copy, Debug)]
struct WindowSprings {
    translation: [SpringChannel; 3],
    rot_target: glam::Quat,
    rotation: [SpringChannel; 3],
    scale: SpringChannel,
    open_scale: SpringChannel,
    unfurl: SpringChannel,
    bounds: [SpringChannel; 3],
    clip_bounds: [SpringChannel; 3],
}

impl WindowSprings {
    fn rest(pose: Transform3D, bounds: Bounds3D, clip: Bounds3D) -> Self {
        Self::rest_with_open(pose, bounds, clip, 1.0, 1.0)
    }

    fn rest_with_open(
        pose: Transform3D,
        bounds: Bounds3D,
        clip: Bounds3D,
        open_scale: f32,
        unfurl_t: f32,
    ) -> Self {
        Self {
            translation: [
                SpringChannel::rest(pose.translation.x),
                SpringChannel::rest(pose.translation.y),
                SpringChannel::rest(pose.translation.z),
            ],
            rot_target: pose.rotation,
            rotation: [
                SpringChannel::rest(0.0),
                SpringChannel::rest(0.0),
                SpringChannel::rest(0.0),
            ],
            scale: SpringChannel::rest(pose.scale),
            open_scale: SpringChannel::rest(open_scale),
            unfurl: SpringChannel::rest(unfurl_t),
            bounds: [
                SpringChannel::rest(bounds.width),
                SpringChannel::rest(bounds.height),
                SpringChannel::rest(bounds.depth),
            ],
            clip_bounds: [
                SpringChannel::rest(clip.width),
                SpringChannel::rest(clip.height),
                SpringChannel::rest(clip.depth),
            ],
        }
    }

    #[inline]
    fn clear(&mut self, pose: Transform3D, bounds: Bounds3D, clip: Bounds3D) {
        *self = Self::rest(pose, bounds, clip);
    }

    #[inline]
    fn clear_preserving_open(
        &mut self,
        pose: Transform3D,
        bounds: Bounds3D,
        clip: Bounds3D,
        open_scale: f32,
        unfurl_t: f32,
    ) {
        *self = Self::rest_with_open(pose, bounds, clip, open_scale, unfurl_t);
    }

    #[inline]
    fn any_active(&self) -> bool {
        self.translation.iter().any(SpringChannel::is_active)
            || self.rotation.iter().any(SpringChannel::is_active)
            || self.scale.is_active()
            || self.open_scale.is_active()
            || self.unfurl.is_active()
            || self.bounds.iter().any(SpringChannel::is_active)
            || self.clip_bounds.iter().any(SpringChannel::is_active)
    }
}

#[derive(Clone, Copy, Debug)]
struct WindowAnimState {
    pose: Transform3D,
    bounds: Bounds3D,
    clip_bounds: Bounds3D,
    springs: WindowSprings,
    opacity: f32,
    open_scale: f32,
    unfurl_t: f32,
    was_visible: bool,
    last_output: Option<OutputId>,
    last_workspace: Option<WorkspaceId>,
    last_focused: bool,
    last_floating: bool,
    last_fullscreen: bool,
    last_had_clip: bool,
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
                entry.springs.clear_preserving_open(
                    entry.pose,
                    entry.bounds,
                    entry.clip_bounds,
                    entry.open_scale,
                    entry.unfurl_t,
                );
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
            let target_clip = target_clip_bounds(win);
            let last_workspace = wm.window_workspace.get(&id).copied();
            let last_output = last_workspace
                .and_then(|ws| wm.workspaces.get(&ws))
                .map(|ws| ws.output);
            self.entries.insert(
                id,
                WindowAnimState {
                    pose: win.pose,
                    bounds: win.bounds,
                    clip_bounds: target_clip,
                    springs: WindowSprings::rest(win.pose, win.bounds, target_clip),
                    opacity: win.opacity,
                    open_scale: 1.0,
                    unfurl_t: 1.0,
                    was_visible: win.visible,
                    last_output,
                    last_workspace,
                    last_focused: win.flags.focused,
                    last_floating: win.flags.floating,
                    last_fullscreen: win.flags.fullscreen,
                    last_had_clip: win.clip.is_some(),
                    last_seen_frame: frame,
                },
            );
        }
        self.entries.retain(|_, e| e.last_seen_frame == frame);
    }

    /// Immediately snap a single live window to its authoritative `(pose, bounds, opacity)` so
    /// cross-output moves never interpolate across mismatched output world coordinates.
    pub fn snap_window(&mut self, wm: &WmState, id: WindowId) -> bool {
        let Some(win) = wm.windows.get(&id) else {
            return self.entries.remove(&id).is_some();
        };
        let target_clip = target_clip_bounds(win);
        let last_workspace = wm.window_workspace.get(&id).copied();
        let last_output = last_workspace
            .and_then(|ws| wm.workspaces.get(&ws))
            .map(|ws| ws.output);
        let next = WindowAnimState {
            pose: win.pose,
            bounds: win.bounds,
            clip_bounds: target_clip,
            springs: WindowSprings::rest(win.pose, win.bounds, target_clip),
            opacity: win.opacity,
            open_scale: 1.0,
            unfurl_t: 1.0,
            was_visible: win.visible,
            last_output,
            last_workspace,
            last_focused: win.flags.focused,
            last_floating: win.flags.floating,
            last_fullscreen: win.flags.fullscreen,
            last_had_clip: win.clip.is_some(),
            last_seen_frame: self.frame,
        };
        match self.entries.insert(id, next) {
            Some(prev) => {
                prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || (prev.opacity - next.opacity).abs() > 0.0
                    || (prev.open_scale - 1.0).abs() > 0.0
                    || (prev.unfurl_t - 1.0).abs() > 0.0
                    || prev.last_output != next.last_output
            }
            None => true,
        }
    }

    /// Immediately snap every live window on `workspace` to its authoritative `(pose, bounds,
    /// opacity)` so multi-pane direct drags (coupled split dividers, live dock width resize)
    /// track the pointer 1:1 with zero rubber-band lag. Returns `true` if any window moved.
    pub fn snap_workspace(&mut self, wm: &WmState, workspace: WorkspaceId) -> bool {
        let frame = self.frame;
        let ws_output = wm.workspaces.get(&workspace).map(|ws| ws.output);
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
                springs: WindowSprings::rest(win.pose, win.bounds, target_clip),
                opacity: win.opacity,
                open_scale: 1.0,
                unfurl_t: 1.0,
                was_visible: win.visible,
                last_output: ws_output,
                last_workspace: Some(workspace),
                last_focused: win.flags.focused,
                last_floating: win.flags.floating,
                last_fullscreen: win.flags.fullscreen,
                last_had_clip: win.clip.is_some(),
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || (prev.opacity - next.opacity).abs() > 0.0
                    || (prev.open_scale - 1.0).abs() > 0.0
                    || (prev.unfurl_t - 1.0).abs() > 0.0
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
            let last_workspace = wm.window_workspace.get(&id).copied();
            let on_output = last_workspace
                .and_then(|ws| wm.workspaces.get(&ws))
                .is_some_and(|ws| ws.output == output);
            if !on_output {
                continue;
            }
            let target_clip = target_clip_bounds(win);
            let next = WindowAnimState {
                pose: win.pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                springs: WindowSprings::rest(win.pose, win.bounds, target_clip),
                opacity: win.opacity,
                open_scale: 1.0,
                unfurl_t: 1.0,
                was_visible: win.visible,
                last_output: Some(output),
                last_workspace,
                last_focused: win.flags.focused,
                last_floating: win.flags.floating,
                last_fullscreen: win.flags.fullscreen,
                last_had_clip: win.clip.is_some(),
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || (prev.opacity - next.opacity).abs() > 0.0
                    || (prev.open_scale - 1.0).abs() > 0.0
                    || (prev.unfurl_t - 1.0).abs() > 0.0
                {
                    changed = true;
                }
            } else {
                changed = true;
            }
        }
        changed
    }

    /// Shift every tracked window's animated translation and in-flight translation spring segment
    /// on `output` uniformly by `delta` when `WmState` emits [`glyph_wm::WmEffect::WorldOriginShift`].
    ///
    /// Stationary windows stay screen-locked with zero visual jump, while any window already
    /// mid-flight (or moving into the newly prepended slot) preserves exact velocity without
    /// snapping.
    pub fn shift_output_poses(&mut self, wm: &WmState, output: OutputId, delta: Vec3) {
        if !delta.is_finite() || delta == Vec3::ZERO {
            return;
        }
        let d = delta.to_array();
        for (&id, entry) in &mut self.entries {
            let on_output = wm
                .window_workspace
                .get(&id)
                .and_then(|ws| wm.workspaces.get(ws))
                .map(|ws| ws.output)
                .or(entry.last_output)
                == Some(output);
            if !on_output {
                continue;
            }
            entry.pose.translation += delta;
            let cur = entry.pose.translation.to_array();
            for axis in 0..3 {
                if d[axis] == 0.0 {
                    continue;
                }
                let ch = &mut entry.springs.translation[axis];
                if ch.is_active() {
                    let vel = ch.current_vel();
                    let next_target = ch.seg.target + d[axis];
                    ch.seg = segment(ch.spring, cur[axis], vel, next_target);
                    ch.elapsed = 0.0;
                } else {
                    ch.snap(cur[axis]);
                }
            }
        }
    }

    /// Snapshot the last-drawn visual pose of a visible window before calling [`Self::forget`],
    /// used to spawn a visual-only closing-pane ghost without relying on `WmState::windows`
    /// (which already removed the window before emitting `WmEffect::CloseSurface`).
    #[must_use]
    pub(crate) fn closing_pose(&self, id: WindowId) -> Option<ClosingWindowPose> {
        let entry = self.entries.get(&id)?;
        if !entry.was_visible {
            return None;
        }
        let output_id = entry.last_output?;
        let has_open_scale = (entry.open_scale - 1.0).abs() > f32::EPSILON;
        let unfurling = entry.unfurl_t < 1.0;
        let visual_pose = if has_open_scale {
            pivot_centered_scale(entry.pose, entry.clip_bounds, entry.open_scale)
        } else {
            entry.pose
        };
        let clip = if unfurling {
            let unfurl_bounds = Bounds3D::volume(
                (entry.clip_bounds.width * entry.unfurl_t.clamp(0.0, 1.0)).max(0.0),
                entry.clip_bounds.height,
                entry.clip_bounds.depth,
            );
            Some(ClipBox::from_slab(visual_pose, unfurl_bounds))
        } else if entry.last_had_clip {
            Some(ClipBox::from_slab(visual_pose, entry.clip_bounds))
        } else {
            None
        };
        Some(ClosingWindowPose {
            output_id,
            workspace: entry.last_workspace,
            transform: visual_pose,
            bounds: entry.bounds,
            clip,
            focused: entry.last_focused,
            floating: entry.last_floating,
            fullscreen: entry.last_fullscreen,
            opacity: entry.opacity,
        })
    }

    /// Remove a single window from the animator.
    pub fn forget(&mut self, id: WindowId) {
        self.entries.remove(&id);
    }

    /// Whether any currently shown window on `output` has an unsettled pose, bounds, clip,
    /// active spring segment, or opacity animation (or needs an initial spawn / tab-reveal step).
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
                if direct_drag_window != Some(id)
                    && self.config.pane_transition != PaneTransitionMode::Off
                {
                    return true;
                }
                continue;
            };
            if !entry.was_visible {
                return true;
            }
            if (self.config.curve == AnimCurveMode::Spring && entry.springs.any_active())
                || vec3_pending(entry.pose.translation, win.pose.translation)
                || quat_pending(entry.pose.rotation, win.pose.rotation)
                || scalar_pending(entry.pose.scale, win.pose.scale)
                || scalar_pending(entry.open_scale, 1.0)
                || scalar_pending(entry.unfurl_t, 1.0)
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
            let win_workspace = wm.window_workspace.get(&id).copied();
            let on_output = win_workspace
                .and_then(|ws| wm.workspaces.get(&ws))
                .is_some_and(|ws| ws.output == output);
            if !on_output {
                continue;
            }
            let is_direct = direct_drag_window == Some(id);
            let shown = wm.window_shown(id);
            let z_fanout_origin = z_stack_fanout_origin(wm, id, win);
            let win_moved = step_one_window(
                &mut self.entries,
                id,
                win,
                Some(output),
                win_workspace,
                z_fanout_origin,
                is_direct || !shown,
                params,
            );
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
            let win_workspace = wm.window_workspace.get(&id).copied();
            let win_output = win_workspace
                .and_then(|ws| wm.workspaces.get(&ws))
                .map(|ws| ws.output);
            let z_fanout_origin = z_stack_fanout_origin(wm, id, win);
            let win_moved = step_one_window(
                &mut self.entries,
                id,
                win,
                win_output,
                win_workspace,
                z_fanout_origin,
                is_direct,
                params,
            );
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
        let has_open_scale = (entry.open_scale - 1.0).abs() > f32::EPSILON;
        let unfurling = entry.unfurl_t < 1.0;
        let visual_pose = if has_open_scale {
            pivot_centered_scale(entry.pose, entry.clip_bounds, entry.open_scale)
        } else {
            entry.pose
        };
        let settled = !has_open_scale
            && !unfurling
            && entry.pose == win.pose
            && entry.bounds == win.bounds
            && entry.clip_bounds == target_clip_bounds(win);
        let clip = if settled {
            win.clip
        } else if unfurling {
            let unfurl_bounds = Bounds3D::volume(
                (entry.clip_bounds.width * entry.unfurl_t.clamp(0.0, 1.0)).max(0.0),
                entry.clip_bounds.height,
                entry.clip_bounds.depth,
            );
            Some(ClipBox::from_slab(visual_pose, unfurl_bounds))
        } else {
            win.clip
                .map(|_| ClipBox::from_slab(visual_pose, entry.clip_bounds))
        };
        AnimatedWindow {
            transform: visual_pose,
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
    pane_transition: PaneTransitionMode,
    spring: Spring,
    spring_flat: Spring,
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
            pane_transition: cfg.pane_transition,
            spring,
            spring_flat: spring.flat(),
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

/// Resolve the front pane's world translation from which a newly revealed Z-stacked back layer
/// (`win.z_stack_depth > 0`) should fan out along `-Z`.
///
/// Prefers the live front pane (`wm.z_stack_front_of(id)`) when distinct from `id`, falling back
/// to `win.pose.translation.z + z_stack_depth * wm.z_stack_step` so isolated/synthetic layouts
/// animate identically.
fn z_stack_fanout_origin(wm: &WmState, id: WindowId, win: &Window) -> Option<Vec3> {
    if win.z_stack_depth == 0 {
        return None;
    }
    if let Some(front_id) = wm.z_stack_front_of(id).filter(|&f| f != id) {
        if let Some(front) = wm.windows.get(&front_id) {
            return Some(front.pose.translation);
        }
    }
    let step = if wm.z_stack_step.is_finite() && wm.z_stack_step > 0.0 {
        wm.z_stack_step
    } else {
        glyph_wm::WmConfig::default().z_stack_step
    };
    Some(Vec3::new(
        win.pose.translation.x,
        win.pose.translation.y,
        win.pose.translation.z + f32::from(win.z_stack_depth) * step,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal per-window animation step carrying WM placement context"
)]
fn step_one_window(
    entries: &mut HashMap<WindowId, WindowAnimState>,
    id: WindowId,
    win: &Window,
    win_output: Option<OutputId>,
    win_workspace: Option<WorkspaceId>,
    z_fanout_origin: Option<Vec3>,
    snap_directly: bool,
    p: StepParams,
) -> bool {
    let target_clip = target_clip_bounds(win);
    let entry = entries.entry(id).or_insert_with(|| {
        if snap_directly || !win.visible || p.pane_transition == PaneTransitionMode::Off {
            WindowAnimState {
                pose: win.pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                springs: WindowSprings::rest(win.pose, win.bounds, target_clip),
                opacity: win.opacity,
                open_scale: 1.0,
                unfurl_t: 1.0,
                was_visible: win.visible,
                last_output: win_output,
                last_workspace: win_workspace,
                last_focused: win.flags.focused,
                last_floating: win.flags.floating,
                last_fullscreen: win.flags.fullscreen,
                last_had_clip: win.clip.is_some(),
                last_seen_frame: p.frame,
            }
        } else {
            let (spawn_pose, open_scale, unfurl_t) = match p.pane_transition {
                PaneTransitionMode::ScaleFade => {
                    let mut pose = win.pose;
                    pose.translation += Vec3::new(0.0, p.spawn_y, p.spawn_z);
                    (pose, OPEN_SCALE_FADE_START, 1.0)
                }
                PaneTransitionMode::Unfurl => (win.pose, 1.0, OPEN_UNFURL_START),
                PaneTransitionMode::Pop3d => {
                    let mut pose = win.pose;
                    pose.translation += Vec3::new(0.0, p.spawn_y, p.spawn_z + OPEN_POP3D_EXTRA_Z);
                    let tilt = glam::Quat::from_rotation_x(OPEN_POP3D_TILT_DEG.to_radians());
                    pose.rotation = (tilt * win.pose.rotation).normalize();
                    (pose, OPEN_POP3D_SCALE_START, 1.0)
                }
                PaneTransitionMode::Off => (win.pose, 1.0, 1.0),
            };
            WindowAnimState {
                pose: spawn_pose,
                bounds: win.bounds,
                clip_bounds: target_clip,
                springs: WindowSprings::rest_with_open(
                    spawn_pose,
                    win.bounds,
                    target_clip,
                    open_scale,
                    unfurl_t,
                ),
                opacity: 0.0,
                open_scale,
                unfurl_t,
                was_visible: true,
                last_output: win_output,
                last_workspace: win_workspace,
                last_focused: win.flags.focused,
                last_floating: win.flags.floating,
                last_fullscreen: win.flags.fullscreen,
                last_had_clip: win.clip.is_some(),
                last_seen_frame: p.frame,
            }
        }
    });
    entry.last_seen_frame = p.frame;
    let moved_across_outputs =
        entry.last_output.is_some() && win_output.is_some() && entry.last_output != win_output;
    entry.last_output = win_output;
    entry.last_workspace = win_workspace;
    entry.last_focused = win.flags.focused;
    entry.last_floating = win.flags.floating;
    entry.last_fullscreen = win.flags.fullscreen;
    entry.last_had_clip = win.clip.is_some();
    let snap_directly = snap_directly || moved_across_outputs;

    // Hidden windows (inactive tabs) track WM state silently without waking the loop.
    if !win.visible {
        entry.pose = win.pose;
        entry.bounds = win.bounds;
        entry.clip_bounds = target_clip;
        entry.springs.clear(win.pose, win.bounds, target_clip);
        entry.opacity = win.opacity;
        entry.open_scale = 1.0;
        entry.unfurl_t = 1.0;
        entry.was_visible = false;
        return false;
    }

    // Tab reveal / 3D Z-stack fan-out transition:
    // - Z-stacked back layers (`z_stack_depth > 0`) fan out smoothly from their front pane's
    //   translation at opacity 0 -> win.opacity so toggling Flat -> 3D glides back layers along -Z.
    // - Regular hidden tabs cross-fade cleanly in place without flying in from Z.
    if !entry.was_visible {
        entry.was_visible = true;
        entry.bounds = win.bounds;
        entry.clip_bounds = target_clip;
        entry.open_scale = 1.0;
        entry.unfurl_t = 1.0;
        if !snap_directly && win.z_stack_depth > 0 {
            let mut fan_pose = win.pose;
            if let Some(origin) = z_fanout_origin {
                fan_pose.translation = origin;
            }
            entry.pose = fan_pose;
            entry.springs.clear(fan_pose, win.bounds, target_clip);
            entry.opacity = 0.0;
        } else {
            entry.pose = win.pose;
            entry.springs.clear(win.pose, win.bounds, target_clip);
            if snap_directly {
                entry.opacity = win.opacity;
            } else {
                entry.opacity = (win.opacity * p.tab_reveal).min(win.opacity);
            }
        }
    }

    let mut win_moved = false;
    if snap_directly {
        win_moved |= snap_vec3(&mut entry.pose.translation, win.pose.translation);
        win_moved |= snap_quat(&mut entry.pose.rotation, win.pose.rotation);
        win_moved |= snap_scalar(&mut entry.pose.scale, win.pose.scale);
        win_moved |= snap_scalar(&mut entry.open_scale, 1.0);
        win_moved |= snap_scalar(&mut entry.unfurl_t, 1.0);
        win_moved |= snap_scalar(&mut entry.bounds.width, win.bounds.width);
        win_moved |= snap_scalar(&mut entry.bounds.height, win.bounds.height);
        win_moved |= snap_scalar(&mut entry.bounds.depth, win.bounds.depth);
        win_moved |= snap_scalar(&mut entry.clip_bounds.width, target_clip.width);
        win_moved |= snap_scalar(&mut entry.clip_bounds.height, target_clip.height);
        win_moved |= snap_scalar(&mut entry.clip_bounds.depth, target_clip.depth);
        win_moved |= snap_scalar(&mut entry.opacity, win.opacity);
        entry
            .springs
            .clear(entry.pose, entry.bounds, entry.clip_bounds);
    } else {
        match p.curve {
            AnimCurveMode::Spring => {
                // Translation & rotation honor user `spring_bounce`.
                win_moved |= step_vec3_spring(
                    &mut entry.pose.translation,
                    &mut entry.springs.translation,
                    win.pose.translation,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                );
                win_moved |= step_quat_spring(
                    &mut entry.pose.rotation,
                    &mut entry.springs.rot_target,
                    &mut entry.springs.rotation,
                    win.pose.rotation,
                    p.spring,
                    p.spring_omega,
                    p.dt,
                    ROTATION_SNAP_RAD,
                );
                // Scale, open transitions, bounds, and clip_bounds use critically damped
                // `spring_flat` + non-negative floors so shrinking a slab never drives extents
                // negative or bleeds past slots.
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.pose.scale,
                    &mut entry.springs.scale,
                    win.pose.scale,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    SCALE_SNAP,
                    MIN_ANIM_SCALE,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.open_scale,
                    &mut entry.springs.open_scale,
                    1.0,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    SCALE_SNAP,
                    MIN_ANIM_SCALE,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.unfurl_t,
                    &mut entry.springs.unfurl,
                    1.0,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    UNFURL_SNAP,
                    0.0,
                );
                if entry.unfurl_t > 1.0 {
                    entry.unfurl_t = 1.0;
                }
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.bounds.width,
                    &mut entry.springs.bounds[0],
                    win.bounds.width,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.bounds.height,
                    &mut entry.springs.bounds[1],
                    win.bounds.height,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.bounds.depth,
                    &mut entry.springs.bounds[2],
                    win.bounds.depth,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.clip_bounds.width,
                    &mut entry.springs.clip_bounds[0],
                    target_clip.width,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.clip_bounds.height,
                    &mut entry.springs.clip_bounds[1],
                    target_clip.height,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
                );
                win_moved |= step_clamped_scalar_spring(
                    &mut entry.clip_bounds.depth,
                    &mut entry.springs.clip_bounds[2],
                    target_clip.depth,
                    p.spring_flat,
                    p.spring_omega,
                    p.dt,
                    p.geom_snap,
                    0.0,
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
                win_moved |= step_scalar(&mut entry.open_scale, 1.0, p.alpha_pose, SCALE_SNAP);
                win_moved |= step_scalar(&mut entry.unfurl_t, 1.0, p.alpha_pose, UNFURL_SNAP);
                entry.unfurl_t = entry.unfurl_t.clamp(0.0, 1.0);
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
    if !target.is_finite() {
        return false;
    }
    if !cur.is_finite() {
        return true;
    }
    // Treat antipodal double-cover quaternions (`q` and `-q`) as identical rotations.
    let aligned = if cur.dot(target) < 0.0 {
        -target
    } else {
        target
    };
    cur != aligned && cur.angle_between(aligned) > 0.0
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper factoring non-negative clamp around SpringChannel::step"
)]
fn step_clamped_scalar_spring(
    cur: &mut f32,
    ch: &mut SpringChannel,
    target: f32,
    spring: Spring,
    w: f32,
    dt: f32,
    snap: f32,
    min_val: f32,
) -> bool {
    let moved = ch.step(cur, target, spring, w, dt, snap);
    let floor = if target.is_finite() {
        min_val.min(target)
    } else {
        min_val
    };
    if cur.is_finite() && *cur < floor {
        *cur = floor;
    }
    moved
}

fn step_vec3_spring(
    cur: &mut Vec3,
    chs: &mut [SpringChannel; 3],
    target: Vec3,
    spring: Spring,
    w: f32,
    dt: f32,
    snap: f32,
) -> bool {
    if !target.is_finite() {
        for (ch, v) in chs.iter_mut().zip([cur.x, cur.y, cur.z]) {
            ch.snap(v);
        }
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        for (ch, v) in chs.iter_mut().zip([target.x, target.y, target.z]) {
            ch.snap(v);
        }
        return true;
    }
    let mx = chs[0].step(&mut cur.x, target.x, spring, w, dt, snap);
    let my = chs[1].step(&mut cur.y, target.y, spring, w, dt, snap);
    let mz = chs[2].step(&mut cur.z, target.z, spring, w, dt, snap);
    mx || my || mz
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper stepping 3 persistent tangent-space quaternion spring channels"
)]
fn step_quat_spring(
    cur: &mut glam::Quat,
    rot_target: &mut glam::Quat,
    chs: &mut [SpringChannel; 3],
    target: glam::Quat,
    spring: Spring,
    w: f32,
    dt: f32,
    snap_rad: f32,
) -> bool {
    if !target.is_finite() {
        for ch in chs.iter_mut() {
            ch.snap(0.0);
        }
        return false;
    }
    if !cur.is_finite() {
        *cur = target;
        *rot_target = target;
        for ch in chs.iter_mut() {
            ch.snap(0.0);
        }
        return true;
    }

    let aligned_target = if cur.dot(target) < 0.0 {
        -target
    } else {
        target
    };
    let same_target = rot_target.is_finite() && {
        let aligned_prev = if rot_target.dot(aligned_target) < 0.0 {
            -*rot_target
        } else {
            *rot_target
        };
        aligned_prev == aligned_target || (aligned_prev - aligned_target).length_squared() <= 1e-12
    };
    let active = chs.iter().any(SpringChannel::is_active);

    if !active {
        let offset = quat_offset_axis_angle(*cur, aligned_target);
        let angle = offset.length();
        if angle == 0.0 {
            *rot_target = aligned_target;
            return false;
        }
        if angle <= snap_rad {
            *cur = target;
            *rot_target = target;
            return true;
        }
        *rot_target = aligned_target;
        for (ch, axis_off) in chs.iter_mut().zip([offset.x, offset.y, offset.z]) {
            ch.seg = segment(spring, axis_off, 0.0, 0.0);
            ch.elapsed = 0.0;
            ch.spring = spring;
        }
    } else if !same_target || chs[0].spring != spring {
        let offset = quat_offset_axis_angle(*cur, aligned_target);
        let v_prev = [
            chs[0].current_vel(),
            chs[1].current_vel(),
            chs[2].current_vel(),
        ];
        *rot_target = aligned_target;
        for ((ch, axis_off), v0) in chs
            .iter_mut()
            .zip([offset.x, offset.y, offset.z])
            .zip(v_prev)
        {
            ch.seg = segment(spring, axis_off, v0, 0.0);
            ch.elapsed = 0.0;
            ch.spring = spring;
        }
    }

    let mut off = Vec3::ZERO;
    let mut vel = Vec3::ZERO;
    let mut any_max = true;
    for (i, ch) in chs.iter_mut().enumerate() {
        ch.elapsed += dt;
        let p = pose(ch.seg, ch.elapsed);
        off[i] = p.x;
        vel[i] = p.v;
        if ch.elapsed < glyph_motion::MAX_SETTLE {
            any_max = false;
        }
    }

    let vel_snap = snap_rad * w;
    if any_max || (off.length() <= snap_rad && vel.length() <= vel_snap) {
        *cur = target;
        *rot_target = target;
        for ch in chs.iter_mut() {
            ch.snap(0.0);
        }
    } else {
        *cur = (glam::Quat::from_scaled_axis(off) * aligned_target).normalize();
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
    fn oversized_bounds_preserves_slot_clamped_clip_and_nan_never_latches() {
        let mut wm = WmState::new();
        wm.add_output("out-1", (1600.0, 900.0), 1.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(10), "wide", "glyph.wayland"))
            .expect("w1");
        let _w2 = wm
            .open_window(WindowSpec::new(SurfaceId(11), "b", "glyph.terminal"))
            .expect("w2");
        // Simulate a window whose visual bounds exceed its slot-clamped ClipBox (e.g. a stubborn
        // client committing wider than its tiled slot): animator must preserve `win.clip` verbatim
        // rather than regenerating a wider clip from `win.bounds`.
        {
            let win1 = wm.windows.get_mut(&w1).unwrap();
            win1.bounds.width = win1.local_rect.width + 400.0;
        }
        let win1 = &wm.windows[&w1];
        assert!(
            win1.bounds.width > win1.local_rect.width,
            "simulated bounds exceed half-screen slot"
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
        assert!((mid_w3 - wm.windows[&w3].bounds.width).abs() > 1.0);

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
            (x_60 - x_240).abs() < 1e-3,
            "persistent Segment+elapsed must be frame-rate independent: 60Hz={x_60}, 240Hz={x_240}"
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
    fn underdamped_spring_bounces_translation_while_clamping_shrink_bounds_non_negative() {
        let (mut wm, w1, w2) = test_wm();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            curve: AnimCurveMode::Spring,
            spring_duration: 0.28,
            spring_bounce: 0.60,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        // 1. Translation move under bounce=0.60 overshoots target X and keeps output pending.
        let start_x = wm.windows[&w2].pose.translation.x;
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::MoveDir(Direction::Left));
        let target_x = wm.windows[&w2].pose.translation.x;
        assert!(target_x < start_x);

        let mut min_x = f32::INFINITY;
        let mut settled = false;
        for _ in 0..300 {
            let moving = anim.sync_and_step_output(&wm, out1, 1.0 / 120.0, None);
            min_x = min_x.min(anim.visual_window(&wm.windows[&w2]).transform.translation.x);
            if !moving {
                settled = true;
                break;
            }
        }
        assert!(settled, "bouncy translation must settle");
        assert!(
            min_x < target_x - 5.0,
            "bouncy translation should overshoot target_x={target_x}: min_x={min_x}"
        );
        assert!(!anim.has_pending_for_output(&wm, out1, None));

        // 2. Extreme shrink (1600 -> 120) with bounce=0.95 MUST NEVER go negative on bounds/clip/scale.
        anim.set_config(AnimConfig {
            curve: AnimCurveMode::Spring,
            spring_duration: 0.28,
            spring_bounce: 0.95,
            ..AnimConfig::default()
        });
        wm.windows.get_mut(&w1).unwrap().bounds.width = 1600.0;
        wm.windows.get_mut(&w1).unwrap().local_rect.width = 1600.0;
        anim.snap_all(&wm);
        wm.windows.get_mut(&w1).unwrap().bounds.width = 120.0;
        wm.windows.get_mut(&w1).unwrap().local_rect.width = 120.0;
        wm.windows.get_mut(&w1).unwrap().pose.scale = 0.05;

        for _ in 0..300 {
            let moving = anim.sync_and_step_output(&wm, out1, 1.0 / 120.0, None);
            let v = anim.visual_window(&wm.windows[&w1]);
            assert!(
                v.bounds.width >= 119.5 && v.bounds.height >= 0.0 && v.transform.scale > 0.0,
                "shrink under bounce=0.95 must stay critically damped and non-negative: {v:?}"
            );
            if !moving {
                break;
            }
        }
    }

    #[test]
    fn extreme_spring_config_settles_within_max_settle_horizon_via_c2_taper() {
        let (mut wm, w1, w2) = test_wm();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            curve: AnimCurveMode::Spring,
            spring_duration: 10.0,
            spring_bounce: 0.95,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::MoveDir(Direction::Left));

        // At 60 Hz, MAX_SETTLE = 4.0 s is 240 frames; must settle within <= 245 frames, never 233 s.
        let mut frames = 0usize;
        let mut settled = false;
        while frames < 260 {
            frames += 1;
            if !anim.sync_and_step_output(&wm, out1, 1.0 / 60.0, None) {
                settled = true;
                break;
            }
        }
        assert!(
            settled,
            "extreme spring (duration=10, bounce=0.95) must settle by MAX_SETTLE (4s), still moving after {frames} frames"
        );
        assert!(!anim.has_pending_for_output(&wm, out1, None));
        assert_eq!(
            anim.visual_window(&wm.windows[&w2]).transform.translation,
            wm.windows[&w2].pose.translation
        );
    }

    #[test]
    fn antipodal_quaternion_sign_flip_never_latches_has_pending() {
        let (mut wm, w1, _w2) = test_wm();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        // Flip quaternion sign in-place (`-q` represents the identical 3D rotation as `q`).
        let q = wm.windows[&w1].pose.rotation;
        wm.windows.get_mut(&w1).unwrap().pose.rotation = -q;
        assert!(!anim.has_pending_for_output(&wm, out1, None));
        assert!(!anim.sync_and_step_output(&wm, out1, 1.0 / 60.0, None));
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

    #[test]
    fn two_axis_rotation_spring_reaches_max_settle_without_resegmenting() {
        // Multi-axis unit quaternion where `q.angle_between(q)` can exceed `1e-6` in f32
        // due to `acos` precision loss near 1.0 (C1): must not re-segment every frame.
        let mut cur = glam::Quat::IDENTITY;
        let target = glam::Quat::from_euler(glam::EulerRot::YXZ, 0.73, -0.41, 0.29).normalize();
        let mut rot_target = glam::Quat::IDENTITY;
        let mut chs = [SpringChannel::rest(0.0); 3];
        let spring = Spring::new(10.0, 0.95);
        let w = spring.omega();
        let dt = 1.0 / 60.0;
        let mut elapsed = 0.0f32;
        let mut settled = false;
        for _ in 0..300 {
            let moved = step_quat_spring(
                &mut cur,
                &mut rot_target,
                &mut chs,
                target,
                spring,
                w,
                dt,
                ROTATION_SNAP_RAD,
            );
            elapsed += dt;
            if !moved || !quat_pending(cur, target) {
                settled = true;
                break;
            }
        }
        assert!(
            settled && elapsed <= glyph_motion::MAX_SETTLE + dt * 2.0,
            "two-axis rotation failed to reach MAX_SETTLE taper (settled={settled}, elapsed={elapsed})"
        );
    }

    #[test]
    fn clamped_scale_spring_settles_when_target_below_min_anim_scale() {
        // When target scale is below MIN_ANIM_SCALE (e.g. 0.0), clamping must not pin cur above
        // target and leave scalar_pending stuck true forever (C2).
        let mut cur = 1.0f32;
        let mut ch = SpringChannel::rest(1.0);
        let target = 0.0f32;
        let spring = Spring::new(SPRING_DURATION_DEFAULT, 0.0);
        let w = spring.omega();
        let dt = 1.0 / 60.0;
        let mut settled = false;
        for _ in 0..300 {
            let moved = step_clamped_scalar_spring(
                &mut cur,
                &mut ch,
                target,
                spring,
                w,
                dt,
                SCALE_SNAP,
                MIN_ANIM_SCALE,
            );
            if !moved && !scalar_pending(cur, target) {
                settled = true;
                break;
            }
        }
        assert!(settled, "scale spring stuck pending at cur={cur}");
        assert_eq!(cur, 0.0);
    }

    #[test]
    fn pivot_centered_scale_keeps_visual_center_invariant_for_flat_and_rotated_slabs() {
        let bounds = Bounds3D::flat(800.0, 600.0);
        let center_local = Vec3::new(bounds.width * 0.5, -bounds.height * 0.5, 0.0);

        for pose in [
            Transform3D {
                translation: Vec3::new(100.0, -50.0, 10.0),
                rotation: glam::Quat::IDENTITY,
                scale: 1.0,
            },
            Transform3D {
                translation: Vec3::new(-240.0, 180.0, -45.0),
                rotation: glam::Quat::from_euler(glam::EulerRot::YXZ, 0.35, -0.18, 0.12)
                    .normalize(),
                scale: 1.4,
            },
        ] {
            let orig_center = pose.transform_point(center_local);
            let scaled = pivot_centered_scale(pose, bounds, 0.92);
            assert!((scaled.scale - pose.scale * 0.92).abs() < 1e-5);
            assert_eq!(scaled.rotation, pose.rotation);
            let new_center = scaled.transform_point(center_local);
            assert!(
                (new_center - orig_center).length() < 1e-3,
                "centered scale must preserve visual center: orig={orig_center:?}, new={new_center:?}"
            );
            // Factor 1.0 is an exact no-op.
            assert_eq!(pivot_centered_scale(pose, bounds, 1.0), pose);
        }
    }

    fn empty_wm() -> (WmState, OutputId) {
        let mut wm = WmState::new();
        let (out, _) = wm.add_output("out-1", (1600.0, 1000.0), 1.0);
        (wm, out)
    }

    #[test]
    fn pane_transition_off_spawns_instantly_at_zero_hz() {
        let (mut wm, out) = empty_wm();
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            pane_transition: PaneTransitionMode::Off,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(30), "instant", "term"))
            .unwrap();

        assert!(!anim.has_pending_for_output(&wm, out, None));
        assert!(!anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));
        let vis = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(vis.transform, wm.windows[&w1].pose);
        assert_eq!(vis.bounds, wm.windows[&w1].bounds);
        assert_eq!(vis.clip, wm.windows[&w1].clip);
        assert_eq!(vis.opacity, wm.windows[&w1].opacity);
        assert!(!anim.has_pending_for_output(&wm, out, None));
    }

    #[test]
    fn pane_transition_scale_fade_blooms_symmetrically_around_center_and_settles() {
        let (mut wm, out) = empty_wm();
        let mut anim = WindowAnimator::new();
        // Zero spawn_y/spawn_z to assert exact visual center invariance from centered scaling.
        anim.set_config(AnimConfig {
            pane_transition: PaneTransitionMode::ScaleFade,
            spawn_y_offset: 0.0,
            spawn_z_offset: 0.0,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(31), "bloom", "term"))
            .unwrap();
        let target_win = wm.windows[&w1].clone();
        let target_center = target_win.pose.transform_point(Vec3::new(
            target_win.bounds.width * 0.5,
            -target_win.bounds.height * 0.5,
            0.0,
        ));

        assert!(anim.has_pending_for_output(&wm, out, None));
        assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));

        let mid = anim.visual_window(&wm.windows[&w1]);
        assert!(
            mid.transform.scale >= OPEN_SCALE_FADE_START
                && mid.transform.scale < target_win.pose.scale,
            "ScaleFade should bloom from 0.92 -> 1.0, got scale={}",
            mid.transform.scale
        );
        assert!(mid.opacity > 0.0 && mid.opacity < target_win.opacity);
        let mid_center = mid.transform.transform_point(Vec3::new(
            mid.bounds.width * 0.5,
            -mid.bounds.height * 0.5,
            0.0,
        ));
        assert!(
            (mid_center - target_center).length() < 1e-3,
            "ScaleFade bloom must stay symmetrically centered: mid={mid_center:?}, target={target_center:?}"
        );
        // Top-left shifted right (+X) and down (-Y) relative to final top-left.
        assert!(mid.transform.translation.x > target_win.pose.translation.x);
        assert!(mid.transform.translation.y < target_win.pose.translation.y);

        let mut settled = false;
        for _ in 0..180 {
            if !anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None) {
                settled = true;
                break;
            }
        }
        assert!(settled, "ScaleFade must settle to idle");
        assert!(!anim.has_pending_for_output(&wm, out, None));
        let done = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(done.transform, target_win.pose);
        assert_eq!(done.clip, target_win.clip);
        assert_eq!(done.opacity, target_win.opacity);
    }

    #[test]
    fn pane_transition_unfurl_reveals_clip_from_leading_edge_at_1_to_1_scale() {
        let (mut wm, out) = empty_wm();
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            pane_transition: PaneTransitionMode::Unfurl,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(32), "unfurl", "term"))
            .unwrap();
        let target_win = wm.windows[&w1].clone();

        assert!(anim.has_pending_for_output(&wm, out, None));
        assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));

        let mid = anim.visual_window(&wm.windows[&w1]);
        // Text remains 1:1 crisp scale at exact final pose with zero scaling distortion.
        assert_eq!(mid.transform, target_win.pose);
        assert!(mid.opacity > 0.0 && mid.opacity < target_win.opacity);

        let mid_clip = mid.clip.expect("unfurl clip");
        let left_probe =
            target_win
                .pose
                .transform_point(Vec3::new(12.0, -target_win.bounds.height * 0.5, 0.0));
        let right_probe = target_win.pose.transform_point(Vec3::new(
            target_win.bounds.width - 12.0,
            -target_win.bounds.height * 0.5,
            0.0,
        ));
        assert!(
            mid_clip.contains_world(left_probe),
            "leading left edge must be visible immediately during Unfurl"
        );
        assert!(
            !mid_clip.contains_world(right_probe),
            "trailing right edge must still be clipped early during Unfurl"
        );
        assert!(anim.has_pending_for_output(&wm, out, None));

        // Unfurl progresses monotonically and restores exact `win.clip` at 0 Hz idle.
        let mut prev_t = anim.entries[&w1].unfurl_t;
        let mut settled = false;
        for _ in 0..180 {
            let moving = anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None);
            let cur_t = anim.entries[&w1].unfurl_t;
            assert!(
                cur_t + 1e-6 >= prev_t && cur_t <= 1.0,
                "critically damped Unfurl must progress monotonically in [0.15, 1.0]: prev={prev_t}, cur={cur_t}"
            );
            prev_t = cur_t;
            assert_eq!(
                anim.visual_window(&wm.windows[&w1]).transform,
                target_win.pose
            );
            if !moving {
                settled = true;
                break;
            }
        }
        assert!(settled, "Unfurl must settle cleanly to 0 Hz idle");
        assert!(!anim.has_pending_for_output(&wm, out, None));
        let done = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(done.clip, target_win.clip);
        assert_eq!(done.opacity, target_win.opacity);
    }

    #[test]
    fn pane_transition_pop3d_tilts_dips_scales_and_settles() {
        let (mut wm, out) = empty_wm();
        let mut anim = WindowAnimator::new();
        anim.set_config(AnimConfig {
            pane_transition: PaneTransitionMode::Pop3d,
            ..AnimConfig::default()
        });
        anim.snap_all(&wm);

        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(33), "pop3d", "term"))
            .unwrap();
        let target_win = wm.windows[&w1].clone();

        assert!(anim.has_pending_for_output(&wm, out, None));
        assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));

        let mid = anim.visual_window(&wm.windows[&w1]);
        assert!(
            mid.transform.scale >= OPEN_POP3D_SCALE_START
                && mid.transform.scale < target_win.pose.scale,
            "Pop3d scale should ease from 0.90 -> 1.0, got {}",
            mid.transform.scale
        );
        assert!(
            mid.transform.translation.z < target_win.pose.translation.z - 15.0,
            "Pop3d should start noticeably recessed in Z: {} vs {}",
            mid.transform.translation.z,
            target_win.pose.translation.z
        );
        assert!(
            mid.transform
                .rotation
                .angle_between(target_win.pose.rotation)
                > 1e-2,
            "Pop3d should start with subtle 3D pitch tilt"
        );
        assert!(
            mid.transform.rotation.x > 0.0,
            "Pop3d pitch tilt should be +X"
        );
        assert!(mid.opacity > 0.0 && mid.opacity < target_win.opacity);

        let mut settled = false;
        for _ in 0..180 {
            if !anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None) {
                settled = true;
                break;
            }
        }
        assert!(settled, "Pop3d must settle cleanly to 0 Hz idle");
        assert!(!anim.has_pending_for_output(&wm, out, None));
        let done = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(done.transform, target_win.pose);
        assert_eq!(done.clip, target_win.clip);
        assert_eq!(done.opacity, target_win.opacity);
    }

    #[test]
    fn shift_output_poses_preserves_in_flight_open_transitions_and_snaps_clear_them() {
        for (idx, mode) in [
            PaneTransitionMode::ScaleFade,
            PaneTransitionMode::Unfurl,
            PaneTransitionMode::Pop3d,
        ]
        .into_iter()
        .enumerate()
        {
            let (mut wm, out) = empty_wm();
            let mut anim = WindowAnimator::new();
            anim.set_config(AnimConfig {
                pane_transition: mode,
                ..AnimConfig::default()
            });
            anim.snap_all(&wm);

            let w_new = wm
                .open_window(WindowSpec::new(
                    SurfaceId(40 + idx as u64),
                    "shift-open",
                    "term",
                ))
                .unwrap();
            assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));

            let before = anim.visual_window(&wm.windows[&w_new]);
            let before_open_scale = anim.entries[&w_new].open_scale;
            let before_unfurl = anim.entries[&w_new].unfurl_t;

            let delta = Vec3::new(900.0, -120.0, 0.0);
            wm.windows.get_mut(&w_new).unwrap().pose.translation += delta;
            anim.shift_output_poses(&wm, out, delta);

            let after = anim.visual_window(&wm.windows[&w_new]);
            assert!(
                (after.transform.translation - (before.transform.translation + delta)).length()
                    < 1e-3,
                "mode={mode:?}: shift_output_poses must shift mid-open pose uniformly by delta"
            );
            assert_eq!(anim.entries[&w_new].open_scale, before_open_scale);
            assert_eq!(anim.entries[&w_new].unfurl_t, before_unfurl);

            // Disabling animations mid-open snaps open_scale=1.0, unfurl_t=1.0, and settles cleanly.
            anim.set_config(AnimConfig {
                pane_transition: mode,
                enabled: false,
                ..AnimConfig::default()
            });
            assert!(!anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));
            let snapped = anim.visual_window(&wm.windows[&w_new]);
            assert_eq!(snapped.transform, wm.windows[&w_new].pose);
            assert_eq!(snapped.opacity, wm.windows[&w_new].opacity);
            assert_eq!(anim.entries[&w_new].open_scale, 1.0);
            assert_eq!(anim.entries[&w_new].unfurl_t, 1.0);
        }
    }

    #[test]
    fn exponential_curve_mode_steps_all_pane_open_transitions_to_idle() {
        for (idx, mode) in [
            PaneTransitionMode::ScaleFade,
            PaneTransitionMode::Unfurl,
            PaneTransitionMode::Pop3d,
        ]
        .into_iter()
        .enumerate()
        {
            let (mut wm, out) = empty_wm();
            let mut anim = WindowAnimator::new();
            anim.set_config(AnimConfig {
                curve: AnimCurveMode::Exponential,
                pane_transition: mode,
                ..AnimConfig::default()
            });
            anim.snap_all(&wm);

            let w_new = wm
                .open_window(WindowSpec::new(
                    SurfaceId(60 + idx as u64),
                    "exp-open",
                    "term",
                ))
                .unwrap();
            assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));

            let mut settled = false;
            for _ in 0..240 {
                if !anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None) {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "Exponential {mode:?} must settle to idle");
            assert!(!anim.has_pending_for_output(&wm, out, None));
            let done = anim.visual_window(&wm.windows[&w_new]);
            assert_eq!(done.transform, wm.windows[&w_new].pose);
            assert_eq!(done.clip, wm.windows[&w_new].clip);
            assert_eq!(done.opacity, wm.windows[&w_new].opacity);
        }
    }

    #[test]
    fn z_stack_back_layer_fans_out_smoothly_along_minus_z_when_revealed_in_3d() {
        for curve in [AnimCurveMode::Spring, AnimCurveMode::Exponential] {
            let (mut wm, out) = empty_wm();
            let front = wm
                .open_window(WindowSpec::new(SurfaceId(90), "term", "term"))
                .unwrap();
            let back = wm
                .open_window(WindowSpec::new(SurfaceId(91), "chat", "chat"))
                .unwrap();

            let front_pose = wm.windows[&front].pose;
            // Flat (Ortho) state: back layer shares front XY/Z=0 and is hidden (`visible = false`).
            {
                let b = wm.windows.get_mut(&back).unwrap();
                b.pose = front_pose;
                b.z_stack_depth = 1;
                b.visible = false;
            }

            let mut anim = WindowAnimator::new();
            anim.set_config(AnimConfig {
                curve,
                ..AnimConfig::default()
            });
            anim.snap_all(&wm);
            assert!(!anim.has_pending_for_output(&wm, out, None));

            // Switch Flat -> 3D: back layer becomes visible at `z = front.z - 72.0`.
            let target_z = front_pose.translation.z - 72.0;
            {
                let b = wm.windows.get_mut(&back).unwrap();
                b.visible = true;
                b.pose.translation.z = target_z;
            }
            assert!(anim.has_pending_for_output(&wm, out, None));

            // Frame 1 must glide from z=front.z toward -72 (never snap directly to -72) and fade 0 -> 1.
            assert!(anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None));
            let frame1 = anim.visual_window(&wm.windows[&back]);
            assert!(
                frame1.transform.translation.z < front_pose.translation.z
                    && frame1.transform.translation.z > target_z + 10.0,
                "curve={curve:?}: back layer must fan out smoothly from z={} -> {target_z}, got {}",
                front_pose.translation.z,
                frame1.transform.translation.z
            );
            assert!(
                frame1.opacity > 0.0 && frame1.opacity < 0.5,
                "curve={curve:?}: back layer opacity must fade in from 0, got {}",
                frame1.opacity
            );

            // Steps monotonically to settle cleanly at target Z and 0 Hz idle.
            let mut prev_z = frame1.transform.translation.z;
            let mut settled = false;
            for _ in 0..240 {
                let moving = anim.sync_and_step_output(&wm, out, 1.0 / 60.0, None);
                let cur_z = anim
                    .visual_window(&wm.windows[&back])
                    .transform
                    .translation
                    .z;
                assert!(
                    cur_z <= prev_z + 1e-4,
                    "curve={curve:?}: critically damped Z fan-out should move monotonically: prev={prev_z}, cur={cur_z}"
                );
                prev_z = cur_z;
                if !moving {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "curve={curve:?}: Z fan-out must settle cleanly");
            assert!(!anim.has_pending_for_output(&wm, out, None));
            let done = anim.visual_window(&wm.windows[&back]);
            assert_eq!(done.transform.translation.z, target_z);
            assert_eq!(done.opacity, wm.windows[&back].opacity);
        }
    }
}
