//! Smooth per-window animated transform & bounds interpolation for column moves, insertions,
//! resizes, tab switches, and floating window transitions.

use std::collections::HashMap;

use glam::Vec3;
use glyph_wm::{Bounds3D, ClipBox, Transform3D, Window, WindowId, WmState};
use serde::{Deserialize, Serialize};

use crate::screens::CAMERA_LERP_RATE;

/// Exponential easing rate (1/seconds) for window pose and bounds interpolation.
pub const POSE_EASE_RATE: f32 = 18.0;
/// Exponential easing rate (1/seconds) for window opacity interpolation.
pub const OPACITY_EASE_RATE: f32 = 16.0;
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
/// Upper bound on animation exponential rates (1/s) accepted by [`AnimConfig::validate`].
pub const MAX_ANIM_RATE: f32 = 1e4;
/// Upper bound on animation snap thresholds and spawn offsets (logical px / world units).
pub const MAX_ANIM_OFFSET_PX: f32 = 1e5;

/// Live-patchable motion and easing configuration for [`WindowAnimator`] and camera smoothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimConfig {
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
    /// Reject non-finite, non-positive, or out-of-range easing/snap/camera/offset parameters and
    /// out-of-range `tab_reveal_opacity`.
    pub fn validate(&self) -> Result<(), String> {
        for (name, v) in [
            ("pose_ease_rate", self.pose_ease_rate),
            ("opacity_ease_rate", self.opacity_ease_rate),
            ("camera_lerp_rate", self.camera_lerp_rate),
        ] {
            if !v.is_finite() || v <= 0.0 || v > MAX_ANIM_RATE {
                return Err(format!(
                    "anim.{name} must be finite and in (0, {MAX_ANIM_RATE}] (got {v})"
                ));
            }
        }
        if !self.geom_snap_px.is_finite()
            || self.geom_snap_px <= 0.0
            || self.geom_snap_px > MAX_ANIM_OFFSET_PX
        {
            return Err(format!(
                "anim.geom_snap_px must be finite and in (0, {MAX_ANIM_OFFSET_PX}] (got {})",
                self.geom_snap_px
            ));
        }
        for (name, v) in [
            ("spawn_z_offset", self.spawn_z_offset),
            ("spawn_y_offset", self.spawn_y_offset),
        ] {
            if !v.is_finite() || v.abs() > MAX_ANIM_OFFSET_PX {
                return Err(format!(
                    "anim.{name} must be finite with |v| <= {MAX_ANIM_OFFSET_PX} (got {v})"
                ));
            }
        }
        if !self.tab_reveal_opacity.is_finite() || !(0.0..=1.0).contains(&self.tab_reveal_opacity) {
            return Err(format!(
                "anim.tab_reveal_opacity must be finite and in [0.0, 1.0] (got {})",
                self.tab_reveal_opacity
            ));
        }
        Ok(())
    }
}

/// Partial JSON patch for [`AnimConfig`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnimConfigPatch {
    pub pose_ease_rate: Option<f32>,
    pub opacity_ease_rate: Option<f32>,
    pub geom_snap_px: Option<f32>,
    pub spawn_z_offset: Option<f32>,
    pub spawn_y_offset: Option<f32>,
    pub tab_reveal_opacity: Option<f32>,
    pub camera_lerp_rate: Option<f32>,
    pub enabled: Option<bool>,
}

impl AnimConfigPatch {
    /// Merge present fields onto `base` and validate the resulting [`AnimConfig`].
    pub fn apply_to(&self, base: &AnimConfig) -> Result<AnimConfig, String> {
        let mut next = base.clone();
        if let Some(v) = self.pose_ease_rate {
            next.pose_ease_rate = v;
        }
        if let Some(v) = self.opacity_ease_rate {
            next.opacity_ease_rate = v;
        }
        if let Some(v) = self.geom_snap_px {
            next.geom_snap_px = v;
        }
        if let Some(v) = self.spawn_z_offset {
            next.spawn_z_offset = v;
        }
        if let Some(v) = self.spawn_y_offset {
            next.spawn_y_offset = v;
        }
        if let Some(v) = self.tab_reveal_opacity {
            next.tab_reveal_opacity = v;
        }
        if let Some(v) = self.camera_lerp_rate {
            next.camera_lerp_rate = v;
        }
        if let Some(v) = self.enabled {
            next.enabled = v;
        }
        next.validate()?;
        Ok(next)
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

#[derive(Clone, Copy, Debug)]
struct WindowAnimState {
    pose: Transform3D,
    bounds: Bounds3D,
    clip_bounds: Bounds3D,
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

/// Per-window exponential animator tracking smooth transitions while allowing zero-lag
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

    /// Create an empty animator with an explicit validated [`AnimConfig`].
    pub fn with_config(config: AnimConfig) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            entries: HashMap::new(),
            frame: 0,
            config,
        })
    }

    /// Current animation configuration.
    #[must_use]
    pub fn config(&self) -> &AnimConfig {
        &self.config
    }

    /// Validate and replace the live animation configuration.
    pub fn set_config(&mut self, cfg: AnimConfig) -> Result<(), String> {
        cfg.validate()?;
        self.config = cfg;
        Ok(())
    }

    /// Number of windows currently tracked by the animator.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no windows are currently tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
                    opacity: win.opacity,
                    was_visible: win.visible,
                    last_seen_frame: frame,
                },
            );
        }
        self.entries.retain(|_, e| e.last_seen_frame == frame);
    }

    /// Remove a single window from the animator.
    pub fn forget(&mut self, id: WindowId) {
        self.entries.remove(&id);
    }

    /// Synchronize with `wm`, step all window animations by `dt_secs`, snap `direct_drag_window`
    /// with zero lag, and prune closed windows.
    ///
    /// When `!self.config.enabled`, snaps all windows immediately to their WM targets and returns
    /// `false` so animations never latch `ControlFlow::Poll`.
    ///
    /// Returns `true` while any visible window moved or still has remaining animation delta so
    /// the host can keep `ControlFlow::Poll` until settled and sleep at 0% CPU afterwards.
    pub fn sync_and_step(
        &mut self,
        wm: &WmState,
        dt_secs: f32,
        direct_drag_window: Option<WindowId>,
    ) -> bool {
        if !self.config.enabled {
            self.snap_all(wm);
            return false;
        }
        self.frame = self.frame.wrapping_add(1);
        let frame = self.frame;
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.1)
        } else {
            0.0
        };
        let alpha_pose = 1.0 - (-self.config.pose_ease_rate * dt).exp();
        let alpha_opacity = 1.0 - (-self.config.opacity_ease_rate * dt).exp();
        let geom_snap = self.config.geom_snap_px;
        let spawn_y = self.config.spawn_y_offset;
        let spawn_z = self.config.spawn_z_offset;
        let tab_reveal = self.config.tab_reveal_opacity;

        let mut animating = false;

        for (&id, win) in &wm.windows {
            let is_direct = direct_drag_window == Some(id);
            let target_clip = target_clip_bounds(win);

            let entry = self.entries.entry(id).or_insert_with(|| {
                if is_direct || !win.visible {
                    WindowAnimState {
                        pose: win.pose,
                        bounds: win.bounds,
                        clip_bounds: target_clip,
                        opacity: win.opacity,
                        was_visible: win.visible,
                        last_seen_frame: frame,
                    }
                } else {
                    let mut spawn_pose = win.pose;
                    spawn_pose.translation += Vec3::new(0.0, spawn_y, spawn_z);
                    WindowAnimState {
                        pose: spawn_pose,
                        bounds: win.bounds,
                        clip_bounds: target_clip,
                        opacity: 0.0,
                        was_visible: true,
                        last_seen_frame: frame,
                    }
                }
            });
            entry.last_seen_frame = frame;

            // Hidden windows (inactive tabs) track WM state silently without waking the loop.
            if !win.visible {
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                entry.opacity = win.opacity;
                entry.was_visible = false;
                continue;
            }

            // Tab reveal transition: start at a subtle cross-fade opacity without flying in from Z.
            if !entry.was_visible {
                entry.was_visible = true;
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                if !is_direct {
                    entry.opacity = (win.opacity * tab_reveal).min(win.opacity);
                }
            }

            // Direct manipulation window snaps 1:1 with zero rubber-band lag.
            if is_direct {
                let changed = entry.pose != win.pose
                    || entry.bounds != win.bounds
                    || entry.clip_bounds != target_clip
                    || (entry.opacity - win.opacity).abs() > 0.0;
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                entry.opacity = win.opacity;
                if changed {
                    animating = true;
                }
                continue;
            }

            animating |= step_vec3(
                &mut entry.pose.translation,
                win.pose.translation,
                alpha_pose,
                geom_snap,
            );
            animating |= step_quat(
                &mut entry.pose.rotation,
                win.pose.rotation,
                alpha_pose,
                ROTATION_SNAP_RAD,
            );
            animating |= step_scalar(
                &mut entry.pose.scale,
                win.pose.scale,
                alpha_pose,
                SCALE_SNAP,
            );
            animating |= step_scalar(
                &mut entry.bounds.width,
                win.bounds.width,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(
                &mut entry.bounds.height,
                win.bounds.height,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(
                &mut entry.bounds.depth,
                win.bounds.depth,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(
                &mut entry.clip_bounds.width,
                target_clip.width,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(
                &mut entry.clip_bounds.height,
                target_clip.height,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(
                &mut entry.clip_bounds.depth,
                target_clip.depth,
                alpha_pose,
                geom_snap,
            );
            animating |= step_scalar(&mut entry.opacity, win.opacity, alpha_opacity, OPACITY_SNAP);
        }

        // Prune closed windows automatically.
        self.entries.retain(|_, e| e.last_seen_frame == frame);
        animating
    }

    /// Alias for [`Self::sync_and_step`] matching `WmState::tick` naming.
    pub fn tick(
        &mut self,
        wm: &WmState,
        dt_secs: f32,
        direct_drag_window: Option<WindowId>,
    ) -> bool {
        self.sync_and_step(wm, dt_secs, direct_drag_window)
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
    *cur += diff * alpha;
    if (target - *cur).abs() <= snap {
        *cur = target;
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
    *cur += diff * alpha;
    if (target - *cur).length() <= snap {
        *cur = target;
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
    *cur = cur.slerp(aligned_target, alpha).normalize();
    if cur.angle_between(aligned_target) <= snap_rad {
        *cur = target;
    }
    true
}

#[cfg(test)]
mod tests {
    use glyph_wm::{Direction, SurfaceId, WindowSpec, WmAction};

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
        assert_eq!(anim.len(), 2);
        assert!(!anim.sync_and_step(&wm, 1.0 / 60.0, None));
        let v1 = anim.visual_window(&wm.windows[&w1]);
        assert_eq!(v1.transform, wm.windows[&w1].pose);
        assert_eq!(v1.bounds, wm.windows[&w1].bounds);
        assert_eq!(v1.opacity, 1.0);
        let v2 = anim.visual_window(&wm.windows[&w2]);
        assert_eq!(v2.transform, wm.windows[&w2].pose);
    }

    #[test]
    fn freshly_opened_window_fades_and_eases_into_place_then_sleeps() {
        let (mut wm, w1, _) = test_wm();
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
            "spawn should ease forward from SPAWN_Z_OFFSET"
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
    fn column_move_glides_smoothly_and_recomputes_clip_box() {
        let (mut wm, w1, w2) = test_wm();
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
    fn direct_drag_window_snaps_with_zero_lag_while_neighbors_glide() {
        let (mut wm, w1, w2) = test_wm();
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
            "neighboring tiled window should still be easing smoothly"
        );
    }

    #[test]
    fn closed_windows_are_pruned_and_forget_removes_entry() {
        let (mut wm, w1, w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        assert_eq!(anim.len(), 2);

        wm.dispatch(WmAction::CloseWindow(w2));
        anim.sync_and_step(&wm, 1.0 / 60.0, None);
        assert_eq!(anim.len(), 1);

        anim.forget(w1);
        assert!(anim.is_empty());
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
    fn anim_config_validation_and_patch_merge() {
        let base = AnimConfig::default();
        assert!(base.validate().is_ok());

        for bad in [
            AnimConfig {
                pose_ease_rate: 0.0,
                ..base.clone()
            },
            AnimConfig {
                pose_ease_rate: -1.0,
                ..base.clone()
            },
            AnimConfig {
                pose_ease_rate: f32::NAN,
                ..base.clone()
            },
            AnimConfig {
                opacity_ease_rate: 0.0,
                ..base.clone()
            },
            AnimConfig {
                geom_snap_px: 0.0,
                ..base.clone()
            },
            AnimConfig {
                camera_lerp_rate: f32::INFINITY,
                ..base.clone()
            },
            AnimConfig {
                spawn_z_offset: f32::NEG_INFINITY,
                ..base.clone()
            },
            AnimConfig {
                spawn_y_offset: f32::NAN,
                ..base.clone()
            },
            AnimConfig {
                tab_reveal_opacity: -0.01,
                ..base.clone()
            },
            AnimConfig {
                tab_reveal_opacity: 1.01,
                ..base.clone()
            },
            AnimConfig {
                pose_ease_rate: MAX_ANIM_RATE + 1.0,
                ..base.clone()
            },
            AnimConfig {
                camera_lerp_rate: 1.0e6,
                ..base.clone()
            },
            AnimConfig {
                geom_snap_px: MAX_ANIM_OFFSET_PX + 1.0,
                ..base.clone()
            },
            AnimConfig {
                spawn_z_offset: -MAX_ANIM_OFFSET_PX - 1.0,
                ..base.clone()
            },
        ] {
            assert!(bad.validate().is_err(), "expected invalid: {bad:?}");
        }

        let patch: AnimConfigPatch =
            serde_json::from_str(r#"{"pose_ease_rate": 32.0, "enabled": false}"#)
                .expect("valid patch");
        let merged = patch.apply_to(&base).expect("apply patch");
        assert_eq!(merged.pose_ease_rate, 32.0);
        assert!(!merged.enabled);
        assert_eq!(merged.opacity_ease_rate, base.opacity_ease_rate);

        // Unknown fields must be rejected by `deny_unknown_fields`.
        assert!(serde_json::from_str::<AnimConfigPatch>(r#"{"typo": 1.0}"#).is_err());

        // Invalid patch fails cleanly without mutating animator.
        let mut animator = WindowAnimator::new();
        assert!(animator
            .set_config(AnimConfig {
                geom_snap_px: -2.0,
                ..base.clone()
            })
            .is_err());
        assert_eq!(animator.config(), &base);
    }

    #[test]
    fn disabled_animator_snaps_immediately_on_tick_and_returns_false() {
        let (mut wm, w1, w2) = test_wm();
        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);

        anim.set_config(AnimConfig {
            enabled: false,
            ..AnimConfig::default()
        })
        .expect("disable animations");

        // Open a new window and move columns: tick() must snap immediately and return false.
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(3), "w3", "term"))
            .unwrap();
        wm.dispatch(WmAction::MoveDir(Direction::Left));

        assert!(!anim.tick(&wm, 1.0 / 60.0, None));
        for id in [w1, w2, w3] {
            let v = anim.visual_window(&wm.windows[&id]);
            assert_eq!(v.transform, wm.windows[&id].pose);
            assert_eq!(v.bounds, wm.windows[&id].bounds);
            assert_eq!(v.opacity, wm.windows[&id].opacity);
        }
        assert_eq!(anim.len(), 3);

        // Closing a window while disabled still prunes its entry cleanly.
        wm.dispatch(WmAction::CloseWindow(w3));
        assert!(!anim.tick(&wm, 1.0 / 60.0, None));
        assert_eq!(anim.len(), 2);

        // Re-enable, start a move mid-flight, then disable mid-flight: next tick snaps & stops.
        anim.set_config(AnimConfig::default()).expect("re-enable");
        let prev_w1_x = wm.windows[&w1].pose.translation.x;
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::MoveDir(Direction::Right));
        assert_ne!(wm.windows[&w1].pose.translation.x, prev_w1_x);
        assert!(anim.tick(&wm, 1.0 / 60.0, None));
        assert_ne!(
            anim.visual_window(&wm.windows[&w1]).transform,
            wm.windows[&w1].pose
        );
        anim.set_config(AnimConfig {
            enabled: false,
            ..AnimConfig::default()
        })
        .expect("disable mid-flight");
        assert!(!anim.tick(&wm, 1.0 / 60.0, None));
        for id in [w1, w2] {
            assert_eq!(
                anim.visual_window(&wm.windows[&id]).transform,
                wm.windows[&id].pose
            );
        }
    }
}
