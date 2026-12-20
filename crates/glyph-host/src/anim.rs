//! Smooth per-window animated transform & bounds interpolation for column moves, insertions,
//! resizes, tab switches, and floating window transitions.

use std::collections::HashMap;

use glam::Vec3;
use glyph_wm::{Bounds3D, ClipBox, OutputId, Transform3D, Window, WindowId, WmState, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::screens::CAMERA_LERP_RATE;

/// Exponential easing rate (1/seconds) for window pose and bounds interpolation.
pub const POSE_EASE_RATE: f32 = 18.0;
/// Exponential easing rate (1/seconds) for window opacity interpolation.
pub const OPACITY_EASE_RATE: f32 = 16.0;
/// Snap threshold for translation and size deltas (logical pixels / world units).
pub const GEOM_SNAP_PX: f32 = 0.5;
/// Near-target settle threshold (logical px) for [`WindowAnimator::is_size_easing`]. Once a
/// slab's animated width and height are both within this threshold of its WM target, staged
/// terminal screens and fullscreen titlebar transitions swap atomically.
pub const SIZE_EASE_SETTLE_PX: f32 = 2.0;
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

/// Animated render-time visual state for one window slab.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimatedWindow {
    pub transform: Transform3D,
    pub bounds: Bounds3D,
    pub clip: Option<ClipBox>,
    pub opacity: f32,
    /// Fullscreen presentation state aligned with size-easing transitions so toggling fullscreen
    /// never pops the titlebar onto Frame 0 while the slab is still easing from its old size.
    pub fullscreen: bool,
}

#[derive(Clone, Copy, Debug)]
struct WindowAnimState {
    pose: Transform3D,
    bounds: Bounds3D,
    target_bounds: Bounds3D,
    clip_bounds: Bounds3D,
    opacity: f32,
    displayed_fullscreen: bool,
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

    /// Replace the live animation configuration (validated by its owner).
    pub fn set_config(&mut self, cfg: AnimConfig) {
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
                    target_bounds: win.bounds,
                    clip_bounds: target_clip_bounds(win),
                    opacity: win.opacity,
                    displayed_fullscreen: win.flags.fullscreen,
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
                target_bounds: win.bounds,
                clip_bounds: target_clip,
                opacity: win.opacity,
                displayed_fullscreen: win.flags.fullscreen,
                was_visible: win.visible,
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || prev.displayed_fullscreen != next.displayed_fullscreen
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
    /// opacity, fullscreen)` so OS window resizes track the swapchain 1:1 with zero rubber-banding.
    /// Leaves windows on other outputs untouched. Returns `true` if any window moved.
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
                target_bounds: win.bounds,
                clip_bounds: target_clip,
                opacity: win.opacity,
                displayed_fullscreen: win.flags.fullscreen,
                was_visible: win.visible,
                last_seen_frame: frame,
            };
            if let Some(prev) = self.entries.insert(id, next) {
                if prev.pose != next.pose
                    || prev.bounds != next.bounds
                    || prev.clip_bounds != next.clip_bounds
                    || prev.displayed_fullscreen != next.displayed_fullscreen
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

    /// Whether `win_id`'s animated `(width, height)` currently differs from its last synced target
    /// `(width, height)` by more than [`SIZE_EASE_SETTLE_PX`]. Pure position translation (strip
    /// scrolling, equal-size column swaps, camera panning) returns `false`.
    #[must_use]
    pub fn is_size_easing(&self, win_id: WindowId) -> bool {
        if !self.config.enabled {
            return false;
        }
        let Some(entry) = self.entries.get(&win_id) else {
            return false;
        };
        (entry.bounds.width - entry.target_bounds.width).abs() > SIZE_EASE_SETTLE_PX
            || (entry.bounds.height - entry.target_bounds.height).abs() > SIZE_EASE_SETTLE_PX
    }

    /// Whether `win`'s animated `(width, height)` differs from `win.bounds` by more than
    /// [`SIZE_EASE_SETTLE_PX`]. Works immediately at `t = 0` right after `WmState` mutates
    /// `win.bounds`, even before the next [`Self::sync_and_step_outputs`] tick runs.
    #[must_use]
    pub fn is_window_size_easing(&self, win: &Window) -> bool {
        if !self.config.enabled {
            return false;
        }
        let Some(entry) = self.entries.get(&win.id) else {
            return false;
        };
        (entry.bounds.width - win.bounds.width).abs() > SIZE_EASE_SETTLE_PX
            || (entry.bounds.height - win.bounds.height).abs() > SIZE_EASE_SETTLE_PX
    }

    /// Remove a single window from the animator.
    pub fn forget(&mut self, id: WindowId) {
        self.entries.remove(&id);
    }

    /// Synchronize with `wm`, step all window animations by `dt_secs`, snap `direct_drag_window`
    /// with zero lag, and prune closed windows.
    ///
    /// Returns `(animating, moved_outputs)` where `moved_outputs` lists each unique [`OutputId`]
    /// that currently shows a window whose animated pose, bounds, or opacity changed on this tick.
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
        let mut moved_outputs = Vec::new();

        for (&id, win) in &wm.windows {
            let is_direct = direct_drag_window == Some(id);
            let target_clip = target_clip_bounds(win);

            let entry = self.entries.entry(id).or_insert_with(|| {
                if is_direct || !win.visible {
                    WindowAnimState {
                        pose: win.pose,
                        bounds: win.bounds,
                        target_bounds: win.bounds,
                        clip_bounds: target_clip,
                        opacity: win.opacity,
                        displayed_fullscreen: win.flags.fullscreen,
                        was_visible: win.visible,
                        last_seen_frame: frame,
                    }
                } else {
                    let mut spawn_pose = win.pose;
                    spawn_pose.translation += Vec3::new(0.0, spawn_y, spawn_z);
                    WindowAnimState {
                        pose: spawn_pose,
                        bounds: win.bounds,
                        target_bounds: win.bounds,
                        clip_bounds: target_clip,
                        opacity: 0.0,
                        displayed_fullscreen: win.flags.fullscreen,
                        was_visible: true,
                        last_seen_frame: frame,
                    }
                }
            });
            entry.last_seen_frame = frame;
            entry.target_bounds = win.bounds;

            // Hidden windows (inactive tabs) track WM state silently without waking the loop.
            if !win.visible {
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                entry.opacity = win.opacity;
                entry.displayed_fullscreen = win.flags.fullscreen;
                entry.was_visible = false;
                continue;
            }

            // Tab reveal transition: start at a subtle cross-fade opacity without flying in from Z.
            if !entry.was_visible {
                entry.was_visible = true;
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                entry.displayed_fullscreen = win.flags.fullscreen;
                if !is_direct {
                    entry.opacity = (win.opacity * tab_reveal).min(win.opacity);
                }
            }

            let mut win_moved = false;
            // Direct manipulation window snaps 1:1 with zero rubber-band lag.
            if is_direct {
                win_moved = entry.pose != win.pose
                    || entry.bounds != win.bounds
                    || entry.clip_bounds != target_clip
                    || entry.displayed_fullscreen != win.flags.fullscreen
                    || (entry.opacity - win.opacity).abs() > 0.0;
                entry.pose = win.pose;
                entry.bounds = win.bounds;
                entry.clip_bounds = target_clip;
                entry.opacity = win.opacity;
                entry.displayed_fullscreen = win.flags.fullscreen;
            } else {
                win_moved |= step_vec3(
                    &mut entry.pose.translation,
                    win.pose.translation,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_quat(
                    &mut entry.pose.rotation,
                    win.pose.rotation,
                    alpha_pose,
                    ROTATION_SNAP_RAD,
                );
                win_moved |= step_scalar(
                    &mut entry.pose.scale,
                    win.pose.scale,
                    alpha_pose,
                    SCALE_SNAP,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.width,
                    win.bounds.width,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.height,
                    win.bounds.height,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.bounds.depth,
                    win.bounds.depth,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.width,
                    target_clip.width,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.height,
                    target_clip.height,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |= step_scalar(
                    &mut entry.clip_bounds.depth,
                    target_clip.depth,
                    alpha_pose,
                    geom_snap,
                );
                win_moved |=
                    step_scalar(&mut entry.opacity, win.opacity, alpha_opacity, OPACITY_SNAP);
                let size_easing = (entry.bounds.width - win.bounds.width).abs()
                    > SIZE_EASE_SETTLE_PX
                    || (entry.bounds.height - win.bounds.height).abs() > SIZE_EASE_SETTLE_PX;
                if !size_easing && entry.displayed_fullscreen != win.flags.fullscreen {
                    entry.displayed_fullscreen = win.flags.fullscreen;
                    win_moved = true;
                }
            }

            if win_moved {
                animating = true;
                if wm.window_shown(id) {
                    if let Some(out_id) = wm
                        .window_workspace
                        .get(&id)
                        .and_then(|ws| wm.workspaces.get(ws))
                        .map(|ws| ws.output)
                    {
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
    /// When `!self.config.enabled`, snaps all windows immediately to their WM targets and returns
    /// `false` so animations never latch `ControlFlow::Poll`.
    ///
    /// Returns `true` while any visible window moved or still has remaining animation delta so
    /// the host can keep `ControlFlow::Poll` until settled and sleep at 0% CPU afterwards.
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

    /// Canonical displayed fullscreen presentation state for `win`: holds the prior fullscreen
    /// presentation (and titlebar visibility) while `win` is actively size-easing, and flips
    /// atomically to `win.flags.fullscreen` on settle (or immediately when animations are
    /// disabled). Shared by rendering (`visual_window`), pointer hit-testing, and drag handling.
    #[must_use]
    pub fn displayed_fullscreen(&self, win: &Window) -> bool {
        if !self.config.enabled {
            return win.flags.fullscreen;
        }
        let Some(entry) = self.entries.get(&win.id) else {
            return win.flags.fullscreen;
        };
        if self.is_window_size_easing(win) {
            entry.displayed_fullscreen
        } else {
            win.flags.fullscreen
        }
    }

    /// Return the animated transform, bounds, slot-clamped [`ClipBox`], opacity, and settle-synced
    /// fullscreen presentation flag for `win`.
    #[must_use]
    pub fn visual_window(&self, win: &Window) -> AnimatedWindow {
        let Some(entry) = self.entries.get(&win.id) else {
            return AnimatedWindow {
                transform: win.pose,
                bounds: win.bounds,
                clip: win.clip,
                opacity: win.opacity,
                fullscreen: win.flags.fullscreen,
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
        let fullscreen = self.displayed_fullscreen(win);
        AnimatedWindow {
            transform: entry.pose,
            bounds: entry.bounds,
            clip,
            opacity: entry.opacity,
            fullscreen,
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

        // Re-enable, start a move mid-flight, then disable mid-flight: next tick snaps & stops.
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
    fn size_easing_ignores_pure_translation_syncs_fullscreen_titlebar_and_snaps_per_output() {
        let (mut wm, w1, w2) = test_wm();
        let (out2, ws2) = wm.add_output("out-2", (1200.0, 800.0), 1.0);
        let mut spec3 = WindowSpec::new(SurfaceId(3), "w3", "term");
        spec3.workspace = Some(ws2);
        let w3 = wm.open_window(spec3).unwrap();
        let out1 = wm.workspaces[&wm.window_workspace[&w1]].output;

        let mut anim = WindowAnimator::new();
        anim.snap_all(&wm);
        assert!(!anim.is_size_easing(w1));
        assert!(!anim.is_size_easing(w2));

        // 1. Pure position translation (swapping equal-width columns) NEVER triggers size_easing.
        wm.dispatch(WmAction::FocusWindow(w2));
        wm.dispatch(WmAction::MoveDir(Direction::Left));
        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, None));
        assert!(
            !anim.is_size_easing(w1) && !anim.is_size_easing(w2),
            "pure horizontal column swap must not report is_size_easing"
        );
        anim.snap_all(&wm);

        // 2. Fullscreen toggle changes bounds -> is_size_easing == true while easing, and
        //    visual_window.fullscreen stays aligned with the old state until settle!
        wm.dispatch(WmAction::FocusWindow(w1));
        wm.dispatch(WmAction::ToggleFullscreen);
        assert!(wm.windows[&w1].flags.fullscreen);
        assert!(anim.is_window_size_easing(&wm.windows[&w1]));
        assert!(
            !anim.visual_window(&wm.windows[&w1]).fullscreen,
            "entering fullscreen must not drop titlebar on Frame 0 before slab settles"
        );
        assert!(anim.sync_and_step(&wm, 1.0 / 60.0, None));
        assert!(anim.is_size_easing(w1));
        assert!(!anim.visual_window(&wm.windows[&w1]).fullscreen);

        // Step until is_size_easing flips false -> fullscreen flips on that exact tick!
        let mut flipped = false;
        for _ in 0..180 {
            let _ = anim.sync_and_step(&wm, 1.0 / 60.0, None);
            if !anim.is_size_easing(w1) {
                assert!(
                    anim.visual_window(&wm.windows[&w1]).fullscreen,
                    "fullscreen titlebar state must flip on the exact tick is_size_easing settles"
                );
                flipped = true;
                break;
            }
            assert!(!anim.visual_window(&wm.windows[&w1]).fullscreen);
        }
        assert!(flipped, "fullscreen ease must settle");

        // Exit fullscreen -> stays fullscreen visually while shrinking, flips false on settle.
        wm.dispatch(WmAction::ToggleFullscreen);
        assert!(!wm.windows[&w1].flags.fullscreen);
        assert!(anim.is_window_size_easing(&wm.windows[&w1]));
        assert!(
            anim.visual_window(&wm.windows[&w1]).fullscreen,
            "exiting fullscreen must not pop titlebar onto Frame 0 before slab shrinks"
        );

        // 3. snap_output(out1) snaps w1 immediately while leaving an easing window on out2 untouched.
        wm.dispatch(WmAction::FocusWindow(w3));
        wm.dispatch(WmAction::CycleWidthPreset { forward: true });
        let _ = anim.sync_and_step(&wm, 1.0 / 60.0, None);
        assert!(anim.is_size_easing(w1));
        assert!(anim.is_size_easing(w3));

        assert!(anim.snap_output(&wm, out1));
        assert!(
            !anim.is_size_easing(w1),
            "snap_output(out1) must snap w1 bounds immediately"
        );
        assert_eq!(
            anim.visual_window(&wm.windows[&w1]).bounds,
            wm.windows[&w1].bounds
        );
        assert!(!anim.visual_window(&wm.windows[&w1]).fullscreen);
        assert!(
            anim.is_size_easing(w3),
            "snap_output(out1) must not disturb easing windows on out2 ({out2:?})"
        );
    }
}
