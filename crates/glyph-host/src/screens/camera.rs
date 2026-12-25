//! Smooth camera convergence, snapping, defaults, and [`ScreenSet`] per-output camera control.

use glam::Vec3;
use glyph_compose::StageCamera;
use glyph_wm::OutputId;

use super::screen_set::{OutputScreen, ScreenSet};

/// Smooth exponential camera convergence rate (1/seconds).
pub const CAMERA_LERP_RATE: f32 = 14.0;
/// Snap threshold for pixel/world-unit camera coordinates (`target.{x,y,z}`, `distance`).
pub const CAMERA_POS_EPS: f32 = 0.25;
/// Snap threshold for unit-scale camera angles and zoom (`zoom`, `yaw`, `pitch`, `fov_y`).
pub const CAMERA_ANGLE_EPS: f32 = 1e-3;

/// Validate a live-configured camera convergence rate (must be finite and strictly positive).
pub fn validate_camera_lerp_rate(rate: f32) -> Result<(), String> {
    if !rate.is_finite() || rate <= 0.0 {
        return Err(format!(
            "camera_lerp_rate must be finite and > 0 (got {rate})"
        ));
    }
    Ok(())
}

/// Build the default centered orthographic camera for a logical viewport `(w, h)`.
#[must_use]
pub fn default_camera_for_viewport(logical_size: (f32, f32)) -> StageCamera {
    StageCamera {
        target: Vec3::new(logical_size.0 * 0.5, -logical_size.1 * 0.5, 0.0),
        ..StageCamera::default()
    }
}

/// Immediately snap `cur` to `target`, returning `true` if any camera parameter changed.
pub fn snap_camera_to_target(cur: &mut StageCamera, target: &StageCamera) -> bool {
    if *cur == *target {
        return false;
    }
    *cur = *target;
    true
}

pub(super) fn camera_needs_step_pair(cur: &StageCamera, target: &StageCamera) -> bool {
    let f_diff = |a: f32, b: f32| b.is_finite() && (!a.is_finite() || a != b);
    cur.projection != target.projection
        || f_diff(cur.target.x, target.target.x)
        || f_diff(cur.target.y, target.target.y)
        || f_diff(cur.target.z, target.target.z)
        || f_diff(cur.zoom, target.zoom)
        || f_diff(cur.yaw, target.yaw)
        || f_diff(cur.pitch, target.pitch)
        || f_diff(cur.distance, target.distance)
        || f_diff(cur.fov_y, target.fov_y)
        || f_diff(cur.near, target.near)
        || f_diff(cur.far, target.far)
}

/// Exponentially interpolate `cur` toward `target` over `dt_secs` with an explicit convergence
/// `rate` (1/seconds); returns `true` while moving.
pub fn smooth_step_camera_with_rate(
    cur: &mut StageCamera,
    target: &StageCamera,
    dt_secs: f32,
    rate: f32,
) -> bool {
    let mut changed = false;
    if cur.projection != target.projection {
        cur.projection = target.projection;
        changed = true;
    }
    let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
        dt_secs.min(0.1)
    } else {
        0.0
    };
    let effective_rate = if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        CAMERA_LERP_RATE
    };
    let alpha = 1.0 - (-effective_rate * dt).exp();

    let lerp_f32 = |a: &mut f32, b: f32, eps: f32, flag: &mut bool| {
        if !b.is_finite() {
            return;
        }
        if !a.is_finite() {
            *a = b;
            *flag = true;
            return;
        }
        let diff = b - *a;
        if diff.abs() <= eps {
            if diff != 0.0 {
                *a = b;
                *flag = true;
            }
        } else {
            let prev = *a;
            let next = prev + diff * alpha;
            // Guard against IEEE-754 f32 ULP stalls where `diff * alpha < 0.5 ULP(prev)` rounds
            // back to `prev` unchanged and would otherwise latch animations forever.
            if (dt > 0.0 && next == prev) || (b - next).abs() <= eps {
                *a = b;
            } else {
                *a = next;
            }
            *flag = true;
        }
    };

    lerp_f32(
        &mut cur.target.x,
        target.target.x,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(
        &mut cur.target.y,
        target.target.y,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(
        &mut cur.target.z,
        target.target.z,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(&mut cur.zoom, target.zoom, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(&mut cur.yaw, target.yaw, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(&mut cur.pitch, target.pitch, CAMERA_ANGLE_EPS, &mut changed);
    lerp_f32(
        &mut cur.distance,
        target.distance,
        CAMERA_POS_EPS,
        &mut changed,
    );
    lerp_f32(&mut cur.fov_y, target.fov_y, CAMERA_ANGLE_EPS, &mut changed);
    if target.near.is_finite() && cur.near != target.near {
        cur.near = target.near;
        changed = true;
    }
    if target.far.is_finite() && cur.far != target.far {
        cur.far = target.far;
        changed = true;
    }
    changed
}

#[cfg(test)]
pub(super) struct TestOutputCamera {
    pub(super) logical_size: (f32, f32),
    pub(super) camera: StageCamera,
    pub(super) target_camera: StageCamera,
}

impl ScreenSet {
    /// Read `(logical_size, &target_camera)` for `output_id` (including headless test cameras).
    #[must_use]
    pub fn camera_target_info(&self, output_id: OutputId) -> Option<((f32, f32), &StageCamera)> {
        if let Some(screen) = self.screens.get(&output_id) {
            return Some((screen.logical_size, &screen.target_camera));
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return Some((tc.logical_size, &tc.target_camera));
        }
        None
    }

    /// Mutable access to `output_id`'s `target_camera` (including headless test cameras).
    pub fn target_camera_mut(&mut self, output_id: OutputId) -> Option<&mut StageCamera> {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            return Some(&mut screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            return Some(&mut tc.target_camera);
        }
        None
    }

    /// Whether `output_id`'s camera currently differs from its `target_camera`.
    #[must_use]
    pub fn camera_needs_step(&self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            return camera_needs_step_pair(&screen.camera, &screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return camera_needs_step_pair(&tc.camera, &tc.target_camera);
        }
        false
    }

    /// Advance `output_id`'s camera smoothly toward `target_camera` without requesting an extra
    /// redraw (called right before rendering `output_id`).
    pub fn step_camera_without_redraw(&mut self, output_id: OutputId, dt_secs: f32) -> bool {
        let screen_moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(|s| s.step_camera(dt_secs));
        #[cfg(test)]
        let moved = if screen_moved {
            true
        } else {
            let rate = self.camera_lerp_rate;
            self.test_cameras.get_mut(&output_id).is_some_and(|tc| {
                smooth_step_camera_with_rate(&mut tc.camera, &tc.target_camera, dt_secs, rate)
            })
        };
        #[cfg(not(test))]
        let moved = screen_moved;
        moved
    }

    /// Snap `output_id`'s camera to `target_camera` without requesting an extra redraw.
    pub fn snap_camera_without_redraw(&mut self, output_id: OutputId) -> bool {
        let screen_moved = self
            .screens
            .get_mut(&output_id)
            .is_some_and(OutputScreen::snap_camera);
        #[cfg(test)]
        let moved = if screen_moved {
            true
        } else {
            self.test_cameras
                .get_mut(&output_id)
                .is_some_and(|tc| snap_camera_to_target(&mut tc.camera, &tc.target_camera))
        };
        #[cfg(not(test))]
        let moved = screen_moved;
        moved
    }

    /// Advance `output_id`'s camera smoothly toward `target_camera`; marks ONLY `output_id`
    /// dirty if it moved.
    #[cfg(test)]
    pub fn step_camera(&mut self, output_id: OutputId, dt_secs: f32) -> bool {
        let moved = self.step_camera_without_redraw(output_id, dt_secs);
        if moved {
            self.mark_redraw(output_id);
        }
        moved
    }

    /// Snap `output_id`'s camera to `target_camera`; marks ONLY `output_id` dirty if it moved.
    pub fn snap_camera(&mut self, output_id: OutputId) -> bool {
        let moved = self.snap_camera_without_redraw(output_id);
        if moved {
            self.mark_redraw(output_id);
        }
        moved
    }

    /// Reset `output_id`'s camera target to defaults and mark ONLY `output_id` dirty.
    pub fn reset_camera(&mut self, output_id: OutputId) {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.reset_camera();
            self.mark_redraw(output_id);
        }
    }

    /// Update the smooth camera convergence rate on every live output (and future outputs).
    pub fn set_camera_lerp_rate(&mut self, rate: f32) -> Result<(), String> {
        validate_camera_lerp_rate(rate)?;
        self.camera_lerp_rate = rate;
        for screen in self.screens.values_mut() {
            screen.camera_lerp_rate = rate;
        }
        Ok(())
    }

    /// Opt a headless test output into real `target_camera` / `camera` tracking so OS-resize
    /// camera snap tests exercise the production `sync_output_camera_target` + `snap_camera` path.
    #[cfg(test)]
    pub fn register_test_camera(&mut self, output_id: OutputId, logical_size: (f32, f32)) {
        let cam = default_camera_for_viewport(logical_size);
        self.test_cameras.insert(
            output_id,
            TestOutputCamera {
                logical_size,
                camera: cam,
                target_camera: cam,
            },
        );
    }

    #[cfg(test)]
    pub fn update_test_camera_size(&mut self, output_id: OutputId, logical_size: (f32, f32)) {
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            tc.logical_size = logical_size;
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn test_camera(&self, output_id: OutputId) -> Option<(StageCamera, StageCamera)> {
        self.test_cameras
            .get(&output_id)
            .map(|tc| (tc.camera, tc.target_camera))
    }
}
