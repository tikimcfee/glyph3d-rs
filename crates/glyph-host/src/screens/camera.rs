//! Smooth velocity-conserving spring camera convergence, zero-pop `Perspective <-> Ortho`
//! transitions, snapping, defaults, and [`ScreenSet`] per-output camera control.

use glam::Vec3;
use glyph_compose::StageCamera;
use glyph_motion::{omega, pose, retarget_at, segment, Form, Segment, Spring, GLIDE};
use glyph_wm::{CameraProjection, OutputId};

use super::screen_set::{OutputScreen, ScreenSet};
use crate::anim::{AnimConfig, AnimCurveMode, SPRING_BOUNCE_DEFAULT, SPRING_DURATION_DEFAULT};
use crate::camera_framing::perspective_ortho_equivalent_distance;

/// Smooth exponential camera convergence rate (1/seconds).
pub const CAMERA_LERP_RATE: f32 = 14.0;
/// Snap threshold for pixel/world-unit camera coordinates (`target.{x,y,z}`, `distance`).
pub const CAMERA_POS_EPS: f32 = 0.25;
/// Snap threshold for unit-scale camera angles and zoom (`zoom`, `yaw`, `pitch`, `fov_y`).
pub const CAMERA_ANGLE_EPS: f32 = 1e-3;
/// Tight angle epsilon (radians) required before handing off a `Perspective -> Ortho` unwind so
/// viewport corners stay within `< 0.25` logical pixels across the projection switch.
pub const CAMERA_UNWIND_ANGLE_EPS: f32 = 2e-4;
/// Minimum safe ortho zoom scale floor.
const MIN_CAMERA_ZOOM: f32 = 0.05;
/// Minimum safe perspective eye distance floor.
const MIN_CAMERA_DISTANCE: f32 = 10.0;
/// Cap on converted zoom-to-distance seed velocity (`world units / s`) when crossing
/// `Ortho -> Perspective` mid-zoom.
const MAX_SEED_DISTANCE_VEL: f32 = 20_000.0;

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

/// Live camera motion parameters synced from [`AnimConfig`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraAnimParams {
    pub curve: AnimCurveMode,
    pub spring: Spring,
    pub lerp_rate: f32,
}

impl Default for CameraAnimParams {
    fn default() -> Self {
        Self {
            curve: AnimCurveMode::Spring,
            spring: Spring::new(SPRING_DURATION_DEFAULT, SPRING_BOUNCE_DEFAULT),
            lerp_rate: CAMERA_LERP_RATE,
        }
    }
}

impl CameraAnimParams {
    /// Extract sanitized camera motion parameters from `cfg`.
    #[must_use]
    pub fn from_anim_config(cfg: &AnimConfig) -> Self {
        let lerp_rate = if cfg.camera_lerp_rate.is_finite() && cfg.camera_lerp_rate > 0.0 {
            cfg.camera_lerp_rate
        } else {
            CAMERA_LERP_RATE
        };
        Self {
            curve: cfg.curve,
            spring: cfg.spring(),
            lerp_rate,
        }
    }
}

/// Persistent closed-form `glyph-motion` spring channel for one scalar camera parameter.
///
/// Stores `(seg, elapsed, spring)` so per-frame sampling accumulates zero integrator drift,
/// mid-flight retargets conserve exact `(position, velocity)` via `retarget_at`, and every
/// trajectory lands cleanly within `glyph_motion::MAX_SETTLE`.
#[derive(Clone, Copy, Debug)]
struct CameraSpringChannel {
    seg: Segment,
    elapsed: f32,
    spring: Spring,
}

impl CameraSpringChannel {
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

    /// Seed an active segment leaving `(x0, v0)` toward `target` with explicit initial velocity.
    fn seed_velocity(&mut self, x0: f32, v0: f32, target: f32, spring: Spring) {
        if !x0.is_finite() || !target.is_finite() {
            self.snap(if x0.is_finite() { x0 } else { 0.0 });
            return;
        }
        let vel = if v0.is_finite() { v0 } else { 0.0 };
        if (target - x0).abs() <= f32::EPSILON && vel == 0.0 {
            self.snap(target);
            return;
        }
        self.seg = segment(spring, x0, vel, target);
        self.elapsed = 0.0;
        self.spring = spring;
    }

    /// Uniformly translate the closed-form trajectory by `+delta` without altering velocity.
    #[inline]
    fn shift_by(&mut self, delta: f32) {
        if delta.is_finite() && delta != 0.0 {
            self.seg.x0 += delta;
            self.seg.target += delta;
        }
    }

    /// Advance this scalar channel toward `target` under `spring` by `dt`, returning `true` while
    /// moving or on the final landing frame.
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
        } else {
            let tracked = pose(self.seg, self.elapsed);
            if (*cur - tracked.x).abs() > snap.max(1e-3) * 0.5 {
                // External code directly overwrote `cur` (e.g. direct orbit seed): re-anchor cleanly.
                let diff = target - *cur;
                if diff.abs() <= snap {
                    *cur = target;
                    self.snap(target);
                    return diff != 0.0;
                }
                self.seg = segment(spring, *cur, 0.0, target);
                self.elapsed = 0.0;
                self.spring = spring;
            } else if self.seg.target != target || self.spring != spring {
                self.seg = retarget_at(spring, self.seg, self.elapsed, target);
                self.elapsed = 0.0;
                self.spring = spring;
            }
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

/// Velocity-conserving `glyph-motion` spring state for one output's [`StageCamera`].
///
/// Drives `target.{x,y,z}`, `yaw`, `pitch`, `distance`, `zoom`, and `fov_y` with closed-form
/// analytical springs and implements zero-pop `Ortho <-> Perspective` handoffs:
/// - **`Ortho -> Perspective`**: seeds straight-on perspective (`yaw = 0`, `pitch = 0`,
///   `zoom = 1.0`, `distance = perspective_ortho_equivalent_distance(logical_h / cur.zoom, fov)`)
///   while preserving in-flight `target` velocity and converting `zoom` velocity into matching
///   `distance` velocity.
/// - **`Perspective -> Ortho`**: stays in `Perspective` while unwinding `yaw -> 0`, `pitch -> 0`,
///   `target -> target.target`, and `distance -> perspective_ortho_equivalent_distance(logical_h /
///   target.zoom, fov)`, handing off `cur.projection = Ortho` and `cur.zoom = target.zoom` ONLY
///   once settled within [`CAMERA_UNWIND_ANGLE_EPS`] and [`CAMERA_POS_EPS`] (0-pixel handoff,
///   never popping to `zoom = 1.0`).
/// - **Mid-flight reversal** (`Perspective -> Ortho -> Perspective` mid-unwind): seamlessly
///   retargets springs from the live Perspective `(yaw, pitch, distance, target)` without snapping
///   back to `yaw = 0, pitch = 0`.
#[derive(Clone, Copy, Debug)]
pub struct CameraSpringState {
    target: [CameraSpringChannel; 3],
    yaw: CameraSpringChannel,
    pitch: CameraSpringChannel,
    distance: CameraSpringChannel,
    zoom: CameraSpringChannel,
    fov_y: CameraSpringChannel,
}

impl CameraSpringState {
    /// Construct a spring state at rest matching `cam`.
    #[must_use]
    pub fn rest(cam: &StageCamera) -> Self {
        Self {
            target: [
                CameraSpringChannel::rest(cam.target.x),
                CameraSpringChannel::rest(cam.target.y),
                CameraSpringChannel::rest(cam.target.z),
            ],
            yaw: CameraSpringChannel::rest(cam.yaw),
            pitch: CameraSpringChannel::rest(cam.pitch),
            distance: CameraSpringChannel::rest(cam.distance),
            zoom: CameraSpringChannel::rest(cam.zoom),
            fov_y: CameraSpringChannel::rest(cam.fov_y),
        }
    }

    /// Clear every spring channel to rest at `cam`.
    pub fn snap(&mut self, cam: &StageCamera) {
        *self = Self::rest(cam);
    }

    /// Shift in-flight target spring trajectories by `+delta` (for `WmEffect::WorldOriginShift`),
    /// preserving exact target velocity.
    pub fn shift_target_origin(&mut self, delta: Vec3) {
        self.target[0].shift_by(delta.x);
        self.target[1].shift_by(delta.y);
        self.target[2].shift_by(delta.z);
    }

    /// Live target velocity `(vx, vy, vz)` in world units per second.
    #[cfg(test)]
    #[must_use]
    pub fn target_velocity(&self) -> Vec3 {
        Vec3::new(
            self.target[0].current_vel(),
            self.target[1].current_vel(),
            self.target[2].current_vel(),
        )
    }

    /// Live `(yaw_vel, pitch_vel, distance_vel)` in `(rad/s, rad/s, world_units/s)`.
    #[cfg(test)]
    #[must_use]
    pub fn orbit_velocities(&self) -> (f32, f32, f32) {
        (
            self.yaw.current_vel(),
            self.pitch.current_vel(),
            self.distance.current_vel(),
        )
    }

    /// Whether the camera's `target.{x,y,z}` is currently in flight (either active spring segment
    /// or displaced past [`CAMERA_POS_EPS`]).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "called by ScreenSet::camera_target_is_moving integration hook"
        )
    )]
    #[must_use]
    pub fn target_is_moving(&self, cur: &StageCamera, target: &StageCamera) -> bool {
        self.target.iter().any(CameraSpringChannel::is_active)
            || (cur.target - target.target).length_squared() > CAMERA_POS_EPS * CAMERA_POS_EPS
    }

    /// Seed a straight-on `Perspective` pose on `cur` that is pixel-identical at `z = cur.target.z`
    /// to `cur`'s live `Ortho` view, preserving any in-flight `target.{x,y,z}` velocity and
    /// converting live `zoom` velocity into matching `distance` velocity.
    ///
    /// Returns `true` if `cur` transitioned from `Ortho` to `Perspective`, `false` if `cur` was
    /// already `Perspective` (e.g. mid-unwind reversal or active Alt-orbit drag).
    pub fn seed_perspective_from_ortho(
        &mut self,
        cur: &mut StageCamera,
        target: &StageCamera,
        logical_size: (f32, f32),
        spring: Spring,
    ) -> bool {
        if cur.projection != CameraProjection::Ortho {
            return false;
        }
        let fov = if target.fov_y.is_finite() {
            target.fov_y.clamp(0.05, 3.0)
        } else if cur.fov_y.is_finite() {
            cur.fov_y.clamp(0.05, 3.0)
        } else {
            StageCamera::default().fov_y
        };
        let cur_zoom = cur.zoom.clamp(0.08, 8.0);
        let vis_h = logical_size.1.max(1.0) / cur_zoom;
        let equiv_d = perspective_ortho_equivalent_distance(vis_h, fov);

        // Preserve apparent scale rate across `Ortho -> Perspective`:
        // `d(zoom) = K / zoom => dd/dt = -(d / zoom) * dzoom/dt`.
        let zoom_vel = self.zoom.current_vel();
        let dist_vel = if zoom_vel != 0.0 {
            (-(equiv_d / cur_zoom) * zoom_vel).clamp(-MAX_SEED_DISTANCE_VEL, MAX_SEED_DISTANCE_VEL)
        } else {
            0.0
        };

        cur.projection = CameraProjection::Perspective;
        cur.yaw = 0.0;
        cur.pitch = 0.0;
        cur.zoom = 1.0;
        cur.distance = equiv_d;
        cur.fov_y = fov;

        // Keep `self.target[0..3]` untouched so any in-flight pan velocity carries right into 3D!
        self.yaw.snap(0.0);
        self.pitch.snap(0.0);
        self.zoom.snap(1.0);
        self.fov_y.snap(fov);
        let target_dist = if target.distance.is_finite() {
            target.distance.max(MIN_CAMERA_DISTANCE)
        } else {
            equiv_d
        };
        if dist_vel != 0.0 {
            self.distance
                .seed_velocity(equiv_d, dist_vel, target_dist, spring.flat());
        } else {
            self.distance.snap(equiv_d);
        }
        true
    }

    /// Whether `cur` still needs to step toward `target` (checks active spring channels and
    /// projection-relevant parameters so idle frames cost 0% CPU).
    #[must_use]
    pub fn needs_step(&self, cur: &StageCamera, target: &StageCamera) -> bool {
        let f_diff = |a: f32, b: f32| b.is_finite() && (!a.is_finite() || a != b);
        if cur.projection != target.projection {
            return true;
        }
        if self.target.iter().any(CameraSpringChannel::is_active)
            || f_diff(cur.target.x, target.target.x)
            || f_diff(cur.target.y, target.target.y)
            || f_diff(cur.target.z, target.target.z)
            || f_diff(cur.near, target.near)
            || f_diff(cur.far, target.far)
        {
            return true;
        }
        match cur.projection {
            CameraProjection::Ortho => self.zoom.is_active() || f_diff(cur.zoom, target.zoom),
            CameraProjection::Perspective => {
                self.yaw.is_active()
                    || self.pitch.is_active()
                    || self.distance.is_active()
                    || self.fov_y.is_active()
                    || f_diff(cur.yaw, target.yaw)
                    || f_diff(cur.pitch, target.pitch)
                    || f_diff(cur.distance, target.distance)
                    || f_diff(cur.fov_y, target.fov_y)
                    || f_diff(cur.zoom, target.zoom)
            }
        }
    }

    /// Advance `cur` smoothly toward `target` over `dt_secs` with zero-pop `Ortho <-> Perspective`
    /// transitions, returning `true` while moving (or on the final landing frame).
    pub fn step_camera(
        &mut self,
        cur: &mut StageCamera,
        target: &StageCamera,
        logical_size: (f32, f32),
        dt_secs: f32,
        params: CameraAnimParams,
    ) -> bool {
        let dt = if dt_secs.is_finite() && dt_secs > 0.0 {
            dt_secs.min(0.1)
        } else {
            0.0
        };
        let spring = params.spring;
        let spring_flat = spring.flat();
        let w = omega(spring);
        let w_flat = omega(spring_flat);
        let exp_rate = if params.lerp_rate.is_finite() && params.lerp_rate > 0.0 {
            params.lerp_rate
        } else {
            CAMERA_LERP_RATE
        };
        let alpha = 1.0 - (-exp_rate * dt).exp();
        let use_spring = params.curve == AnimCurveMode::Spring;

        let mut changed = false;

        // `Ortho -> Perspective`: seed pixel-identical straight-on Perspective pose first,
        // preserving any in-flight target/zoom velocity.
        if cur.projection == CameraProjection::Ortho
            && target.projection == CameraProjection::Perspective
        {
            changed |= self.seed_perspective_from_ortho(cur, target, logical_size, spring);
        }

        // Sync clip planes immediately (discrete frustum bounds).
        if target.near.is_finite() && cur.near != target.near {
            cur.near = target.near;
            changed = true;
        }
        if target.far.is_finite() && cur.far != target.far {
            cur.far = target.far;
            changed = true;
        }

        // Step world-space `target.{x, y, z}` across every projection state.
        let mut target_arr = [cur.target.x, cur.target.y, cur.target.z];
        let dest_arr = [target.target.x, target.target.y, target.target.z];
        for i in 0..3 {
            if use_spring {
                changed |= self.target[i].step(
                    &mut target_arr[i],
                    dest_arr[i],
                    spring,
                    w,
                    dt,
                    CAMERA_POS_EPS,
                );
            } else {
                self.target[i].snap(target_arr[i]);
                changed |=
                    lerp_scalar_exp(&mut target_arr[i], dest_arr[i], alpha, dt, CAMERA_POS_EPS);
            }
        }
        cur.target = Vec3::from_array(target_arr);

        match (cur.projection, target.projection) {
            (CameraProjection::Ortho, CameraProjection::Ortho) => {
                let target_zoom = if target.zoom.is_finite() {
                    target.zoom.max(MIN_CAMERA_ZOOM)
                } else {
                    1.0
                };
                if use_spring {
                    changed |= self.zoom.step(
                        &mut cur.zoom,
                        target_zoom,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_ANGLE_EPS,
                    );
                } else {
                    self.zoom.snap(cur.zoom);
                    changed |=
                        lerp_scalar_exp(&mut cur.zoom, target_zoom, alpha, dt, CAMERA_ANGLE_EPS);
                }
                cur.zoom = cur.zoom.max(MIN_CAMERA_ZOOM);
                self.yaw.snap(cur.yaw);
                self.pitch.snap(cur.pitch);
                self.distance.snap(cur.distance);
                self.fov_y.snap(cur.fov_y);
            }
            (CameraProjection::Perspective, CameraProjection::Perspective) => {
                if use_spring {
                    changed |=
                        self.yaw
                            .step(&mut cur.yaw, target.yaw, spring, w, dt, CAMERA_ANGLE_EPS);
                    changed |= self.pitch.step(
                        &mut cur.pitch,
                        target.pitch,
                        spring,
                        w,
                        dt,
                        CAMERA_ANGLE_EPS,
                    );
                    let target_dist = if target.distance.is_finite() {
                        target.distance.max(MIN_CAMERA_DISTANCE)
                    } else {
                        cur.distance.max(MIN_CAMERA_DISTANCE)
                    };
                    changed |= self.distance.step(
                        &mut cur.distance,
                        target_dist,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_POS_EPS,
                    );
                    let target_fov = if target.fov_y.is_finite() {
                        target.fov_y.clamp(0.05, 3.0)
                    } else {
                        cur.fov_y.clamp(0.05, 3.0)
                    };
                    changed |= self.fov_y.step(
                        &mut cur.fov_y,
                        target_fov,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_ANGLE_EPS,
                    );
                } else {
                    self.yaw.snap(cur.yaw);
                    self.pitch.snap(cur.pitch);
                    self.distance.snap(cur.distance);
                    self.fov_y.snap(cur.fov_y);
                    changed |=
                        lerp_scalar_exp(&mut cur.yaw, target.yaw, alpha, dt, CAMERA_ANGLE_EPS);
                    changed |=
                        lerp_scalar_exp(&mut cur.pitch, target.pitch, alpha, dt, CAMERA_ANGLE_EPS);
                    let target_dist = if target.distance.is_finite() {
                        target.distance.max(MIN_CAMERA_DISTANCE)
                    } else {
                        cur.distance.max(MIN_CAMERA_DISTANCE)
                    };
                    changed |=
                        lerp_scalar_exp(&mut cur.distance, target_dist, alpha, dt, CAMERA_POS_EPS);
                    let target_fov = if target.fov_y.is_finite() {
                        target.fov_y.clamp(0.05, 3.0)
                    } else {
                        cur.fov_y.clamp(0.05, 3.0)
                    };
                    changed |=
                        lerp_scalar_exp(&mut cur.fov_y, target_fov, alpha, dt, CAMERA_ANGLE_EPS);
                }
                cur.distance = cur.distance.max(MIN_CAMERA_DISTANCE);
                cur.fov_y = cur.fov_y.clamp(0.05, 3.0);
                if target.zoom.is_finite() && cur.zoom != target.zoom {
                    cur.zoom = target.zoom;
                    changed = true;
                }
                self.zoom.snap(cur.zoom);
            }
            (CameraProjection::Perspective, CameraProjection::Ortho) => {
                // STAY in `Perspective` while unwinding straight onto the exact pixel-equivalent
                // straight-on distance for `target.zoom` (critically damped so angles never wobble
                // through 0 before the 0-pixel Ortho handoff).
                let target_zoom = if target.zoom.is_finite() {
                    target.zoom.clamp(0.08, 8.0)
                } else {
                    1.0
                };
                let fov = if cur.fov_y.is_finite() {
                    cur.fov_y.clamp(0.05, 3.0)
                } else {
                    StageCamera::default().fov_y
                };
                let unwind_distance = perspective_ortho_equivalent_distance(
                    logical_size.1.max(1.0) / target_zoom,
                    fov,
                );

                if use_spring {
                    changed |= self.yaw.step(
                        &mut cur.yaw,
                        0.0,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_UNWIND_ANGLE_EPS,
                    );
                    changed |= self.pitch.step(
                        &mut cur.pitch,
                        0.0,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_UNWIND_ANGLE_EPS,
                    );
                    changed |= self.distance.step(
                        &mut cur.distance,
                        unwind_distance,
                        spring_flat,
                        w_flat,
                        dt,
                        CAMERA_POS_EPS,
                    );
                } else {
                    self.yaw.snap(cur.yaw);
                    self.pitch.snap(cur.pitch);
                    self.distance.snap(cur.distance);
                    changed |=
                        lerp_scalar_exp(&mut cur.yaw, 0.0, alpha, dt, CAMERA_UNWIND_ANGLE_EPS);
                    changed |=
                        lerp_scalar_exp(&mut cur.pitch, 0.0, alpha, dt, CAMERA_UNWIND_ANGLE_EPS);
                    changed |= lerp_scalar_exp(
                        &mut cur.distance,
                        unwind_distance,
                        alpha,
                        dt,
                        CAMERA_POS_EPS,
                    );
                }
                cur.distance = cur.distance.max(MIN_CAMERA_DISTANCE);
                self.fov_y.snap(cur.fov_y);

                let yaw_settled = !self.yaw.is_active() && cur.yaw.abs() <= CAMERA_UNWIND_ANGLE_EPS;
                let pitch_settled =
                    !self.pitch.is_active() && cur.pitch.abs() <= CAMERA_UNWIND_ANGLE_EPS;
                let dist_settled = !self.distance.is_active()
                    && (cur.distance - unwind_distance).abs() <= CAMERA_POS_EPS;
                if yaw_settled && pitch_settled && dist_settled {
                    // Pixel-identical 0-pixel handoff: `Perspective(yaw=0, pitch=0, d=equiv_d)`
                    // projects every `z = target.z` point identically to `Ortho(zoom=target_zoom)`.
                    cur.projection = CameraProjection::Ortho;
                    cur.zoom = target_zoom;
                    cur.yaw = 0.0;
                    cur.pitch = 0.0;
                    cur.distance = unwind_distance;
                    self.yaw.snap(0.0);
                    self.pitch.snap(0.0);
                    self.distance.snap(unwind_distance);
                    self.zoom.snap(target_zoom);
                    changed = true;
                }
            }
            (CameraProjection::Ortho, CameraProjection::Perspective) => {
                // Handled above by `seed_perspective_from_ortho`.
                unreachable!("Ortho -> Perspective seeded into Perspective above");
            }
        }

        changed
    }
}

fn lerp_scalar_exp(a: &mut f32, b: f32, alpha: f32, dt: f32, eps: f32) -> bool {
    if !b.is_finite() {
        return false;
    }
    if !a.is_finite() {
        *a = b;
        return true;
    }
    let diff = b - *a;
    if diff.abs() <= eps {
        if diff != 0.0 {
            *a = b;
            return true;
        }
        false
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
        true
    }
}

/// Stateless exponential interpolation of `cur` toward `target` over `dt_secs` with an explicit
/// convergence `rate` (1/seconds); retained for direct unit tests in `screens/tests.rs`.
/// Live outputs step via [`CameraSpringState::step_camera`].
#[cfg(test)]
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

    changed |= lerp_scalar_exp(
        &mut cur.target.x,
        target.target.x,
        alpha,
        dt,
        CAMERA_POS_EPS,
    );
    changed |= lerp_scalar_exp(
        &mut cur.target.y,
        target.target.y,
        alpha,
        dt,
        CAMERA_POS_EPS,
    );
    changed |= lerp_scalar_exp(
        &mut cur.target.z,
        target.target.z,
        alpha,
        dt,
        CAMERA_POS_EPS,
    );
    changed |= lerp_scalar_exp(&mut cur.zoom, target.zoom, alpha, dt, CAMERA_ANGLE_EPS);
    changed |= lerp_scalar_exp(&mut cur.yaw, target.yaw, alpha, dt, CAMERA_ANGLE_EPS);
    changed |= lerp_scalar_exp(&mut cur.pitch, target.pitch, alpha, dt, CAMERA_ANGLE_EPS);
    changed |= lerp_scalar_exp(
        &mut cur.distance,
        target.distance,
        alpha,
        dt,
        CAMERA_POS_EPS,
    );
    changed |= lerp_scalar_exp(&mut cur.fov_y, target.fov_y, alpha, dt, CAMERA_ANGLE_EPS);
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
    pub(super) camera_springs: CameraSpringState,
    pub(super) pre_fit_all_distance: Option<f32>,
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

    /// Read live `(camera, logical_size)` for `output_id` (including headless test cameras).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "called by StageApp floor_grid_alpha/neighbor/empty_slot integration hooks"
        )
    )]
    #[must_use]
    pub fn live_camera(&self, output_id: OutputId) -> Option<(StageCamera, (f32, f32))> {
        if let Some(screen) = self.screens.get(&output_id) {
            return Some((screen.camera, screen.logical_size));
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return Some((tc.camera, tc.logical_size));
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

    /// Whether `output_id`'s camera currently differs from its `target_camera` or carries live
    /// spring velocity.
    #[must_use]
    pub fn camera_needs_step(&self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            return screen
                .camera_springs
                .needs_step(&screen.camera, &screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return tc.camera_springs.needs_step(&tc.camera, &tc.target_camera);
        }
        false
    }

    /// Whether `output_id`'s camera `target.{x,y,z}` is currently in flight (active spring
    /// trajectory or displaced from `target_camera.target`).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "called by StageApp::camera_shows_neighbor_workspaces integration hook"
        )
    )]
    #[must_use]
    pub fn camera_target_is_moving(&self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get(&output_id) {
            return screen
                .camera_springs
                .target_is_moving(&screen.camera, &screen.target_camera);
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return tc
                .camera_springs
                .target_is_moving(&tc.camera, &tc.target_camera);
        }
        false
    }

    /// Seed straight-on perspective on `output_id` when currently in `Ortho`, conserving target
    /// and zoom velocities across `Ortho -> Perspective` transitions.
    pub fn seed_perspective_from_ortho(&mut self, output_id: OutputId) -> bool {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            return screen.seed_perspective_from_ortho();
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            return tc.camera_springs.seed_perspective_from_ortho(
                &mut tc.camera,
                &tc.target_camera,
                tc.logical_size,
                self.camera_anim.spring,
            );
        }
        false
    }

    /// Uniformly shift `output_id`'s live camera target, target camera target, and in-flight
    /// target spring segments by `+delta` (for `WmEffect::WorldOriginShift`).
    pub fn shift_camera_origin(&mut self, output_id: OutputId, delta: Vec3) -> bool {
        if !delta.is_finite() || delta == Vec3::ZERO {
            return false;
        }
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.shift_camera_origin(delta);
            return true;
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            tc.camera.target += delta;
            tc.target_camera.target += delta;
            tc.camera_springs.shift_target_origin(delta);
            return true;
        }
        false
    }

    /// Saved orbited 3D distance before entering Fit-All Overview on `output_id`.
    #[must_use]
    pub fn pre_fit_all_distance(&self, output_id: OutputId) -> Option<f32> {
        if let Some(screen) = self.screens.get(&output_id) {
            return screen.pre_fit_all_distance;
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get(&output_id) {
            return tc.pre_fit_all_distance;
        }
        None
    }

    /// Set or clear `output_id`'s saved pre-Fit-All 3D orbit distance.
    pub fn set_pre_fit_all_distance(&mut self, output_id: OutputId, distance: Option<f32>) {
        let clean = distance.filter(|d| d.is_finite() && *d >= MIN_CAMERA_DISTANCE);
        if let Some(screen) = self.screens.get_mut(&output_id) {
            screen.pre_fit_all_distance = clean;
        } else {
            #[cfg(test)]
            if let Some(tc) = self.test_cameras.get_mut(&output_id) {
                tc.pre_fit_all_distance = clean;
            }
        }
    }

    /// Take and clear `output_id`'s saved pre-Fit-All 3D orbit distance.
    pub fn take_pre_fit_all_distance(&mut self, output_id: OutputId) -> Option<f32> {
        if let Some(screen) = self.screens.get_mut(&output_id) {
            return screen.pre_fit_all_distance.take();
        }
        #[cfg(test)]
        if let Some(tc) = self.test_cameras.get_mut(&output_id) {
            return tc.pre_fit_all_distance.take();
        }
        None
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
            let anim = self.camera_anim;
            self.test_cameras.get_mut(&output_id).is_some_and(|tc| {
                tc.camera_springs.step_camera(
                    &mut tc.camera,
                    &tc.target_camera,
                    tc.logical_size,
                    dt_secs,
                    anim,
                )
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
            self.test_cameras.get_mut(&output_id).is_some_and(|tc| {
                let changed = snap_camera_to_target(&mut tc.camera, &tc.target_camera);
                let had_vel = tc.camera_springs.needs_step(&tc.camera, &tc.target_camera);
                tc.camera_springs.snap(&tc.camera);
                changed || had_vel
            })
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
        } else {
            #[cfg(test)]
            if let Some(tc) = self.test_cameras.get_mut(&output_id) {
                let proj = tc.target_camera.projection;
                let mut reset = default_camera_for_viewport(tc.logical_size);
                reset.projection = proj;
                tc.target_camera = reset;
                tc.pre_fit_all_distance = None;
                self.mark_redraw(output_id);
            }
        }
    }

    /// Sync camera spring/curve parameters (`spring_duration`, `spring_bounce`, `curve`,
    /// `camera_lerp_rate`) from [`AnimConfig`] across every live output and future outputs.
    pub fn set_camera_anim_config(&mut self, cfg: &AnimConfig) {
        let next = CameraAnimParams::from_anim_config(cfg);
        if self.camera_anim == next {
            return;
        }
        self.camera_anim = next;
        self.camera_lerp_rate = next.lerp_rate;
        for screen in self.screens.values_mut() {
            screen.camera_anim = next;
            screen.camera_lerp_rate = next.lerp_rate;
        }
    }

    /// Update the smooth camera convergence rate on every live output (and future outputs).
    pub fn set_camera_lerp_rate(&mut self, rate: f32) -> Result<(), String> {
        validate_camera_lerp_rate(rate)?;
        self.camera_lerp_rate = rate;
        self.camera_anim.lerp_rate = rate;
        for screen in self.screens.values_mut() {
            screen.camera_lerp_rate = rate;
            screen.camera_anim.lerp_rate = rate;
        }
        Ok(())
    }

    /// Opt a headless test output into real `target_camera` / `camera` / `camera_springs` tracking
    /// so camera transition and OS-resize tests exercise the production camera path.
    #[cfg(test)]
    pub fn register_test_camera(&mut self, output_id: OutputId, logical_size: (f32, f32)) {
        let cam = default_camera_for_viewport(logical_size);
        self.test_cameras.insert(
            output_id,
            TestOutputCamera {
                logical_size,
                camera: cam,
                target_camera: cam,
                camera_springs: CameraSpringState::rest(&cam),
                pre_fit_all_distance: None,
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

    #[cfg(test)]
    #[must_use]
    pub fn test_camera_target_velocity(&self, output_id: OutputId) -> Option<Vec3> {
        self.test_cameras
            .get(&output_id)
            .map(|tc| tc.camera_springs.target_velocity())
    }
}

#[cfg(test)]
mod spring_tests {
    use glam::Vec2;

    use super::*;
    use crate::camera_framing::effective_camera_zoom;

    const VP: (f32, f32) = (1440.0, 900.0);
    const DT60: f32 = 1.0 / 60.0;

    fn project_px(cam: &StageCamera, world: Vec3, vp: (f32, f32)) -> Vec2 {
        let ndc = cam.view_proj(vp).project_point3(world);
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    fn max_corner_pixel_diff(a: &StageCamera, b: &StageCamera, vp: (f32, f32)) -> f32 {
        let z = a.target.z;
        let corners = [
            Vec3::new(a.target.x - vp.0 * 0.5, a.target.y + vp.1 * 0.5, z),
            Vec3::new(a.target.x + vp.0 * 0.5, a.target.y + vp.1 * 0.5, z),
            Vec3::new(a.target.x - vp.0 * 0.5, a.target.y - vp.1 * 0.5, z),
            Vec3::new(a.target.x + vp.0 * 0.5, a.target.y - vp.1 * 0.5, z),
            Vec3::new(a.target.x, a.target.y, z),
        ];
        corners
            .into_iter()
            .map(|p| (project_px(a, p, vp) - project_px(b, p, vp)).length())
            .fold(0.0_f32, f32::max)
    }

    #[test]
    fn spring_camera_conserves_velocity_across_mid_flight_retarget_and_honors_anim_config() {
        let mut cur = default_camera_for_viewport(VP);
        let mut target = cur;
        target.target.x += 900.0;
        let mut springs = CameraSpringState::rest(&cur);
        let params = CameraAnimParams::default();

        // Advance 6 frames (~100 ms): camera should build strong positive X velocity.
        for _ in 0..6 {
            assert!(springs.step_camera(&mut cur, &target, VP, DT60, params));
        }
        let x_before = cur.target.x;
        let v_before = springs.target_velocity().x;
        assert!(
            v_before > 1000.0,
            "expected substantial positive X velocity mid-flight, got {v_before}"
        );

        // Retarget abruptly back to the starting X: a velocity-conserving spring continues
        // briefly in +X (momentum carry) before curving smoothly back, rather than instantaneously
        // reversing on frame 1 like exponential lerp!
        target.target.x = default_camera_for_viewport(VP).target.x;
        assert!(springs.step_camera(&mut cur, &target, VP, DT60, params));
        assert!(
            cur.target.x > x_before,
            "velocity conservation must carry momentum forward on the first tiny step after reversal ({} vs {x_before})",
            cur.target.x
        );

        // Eventually settles cleanly on the reversed target and goes idle.
        let mut settled = false;
        for _ in 0..240 {
            if !springs.step_camera(&mut cur, &target, VP, DT60, params) {
                settled = true;
                break;
            }
        }
        assert!(settled, "spring camera must settle without spinning");
        assert_eq!(cur.target, target.target);
        assert!(!springs.needs_step(&cur, &target));

        // Longer `spring_duration` moves slower than shorter `spring_duration`, and positive
        // `spring_bounce` produces controlled overshoot on `target.x`.
        let fast_cfg = AnimConfig {
            spring_duration: 0.16,
            ..AnimConfig::default()
        };
        let slow_cfg = AnimConfig {
            spring_duration: 0.60,
            ..AnimConfig::default()
        };
        let bounce_cfg = AnimConfig {
            spring_duration: 0.30,
            spring_bounce: 0.35,
            ..AnimConfig::default()
        };

        let start = default_camera_for_viewport(VP);
        let dest = StageCamera {
            target: Vec3::new(start.target.x + 500.0, start.target.y, 0.0),
            ..start
        };
        let (mut c_fast, mut s_fast) = (start, CameraSpringState::rest(&start));
        let (mut c_slow, mut s_slow) = (start, CameraSpringState::rest(&start));
        for _ in 0..5 {
            s_fast.step_camera(
                &mut c_fast,
                &dest,
                VP,
                DT60,
                CameraAnimParams::from_anim_config(&fast_cfg),
            );
            s_slow.step_camera(
                &mut c_slow,
                &dest,
                VP,
                DT60,
                CameraAnimParams::from_anim_config(&slow_cfg),
            );
        }
        assert!(
            c_fast.target.x > c_slow.target.x + 50.0,
            "shorter spring_duration must advance faster: fast={} slow={}",
            c_fast.target.x,
            c_slow.target.x
        );

        let (mut c_bounce, mut s_bounce) = (start, CameraSpringState::rest(&start));
        let mut max_x = start.target.x;
        for _ in 0..180 {
            s_bounce.step_camera(
                &mut c_bounce,
                &dest,
                VP,
                DT60,
                CameraAnimParams::from_anim_config(&bounce_cfg),
            );
            max_x = max_x.max(c_bounce.target.x);
        }
        assert!(
            max_x > dest.target.x + 10.0,
            "positive spring_bounce must overshoot target before settling (max_x={max_x}, dest={})",
            dest.target.x
        );
        assert_eq!(c_bounce.target, dest.target);
    }

    #[test]
    fn ortho_to_perspective_seed_is_pixel_identical_and_preserves_target_velocity() {
        for start_zoom in [1.0_f32, 0.55] {
            let mut cur = StageCamera {
                projection: CameraProjection::Ortho,
                target: Vec3::new(720.0, -450.0, 0.0),
                zoom: start_zoom,
                ..StageCamera::default()
            };
            let mut target = StageCamera {
                target: Vec3::new(1520.0, -450.0, 0.0),
                zoom: start_zoom,
                ..cur
            };
            let mut springs = CameraSpringState::rest(&cur);
            let params = CameraAnimParams::default();

            // Build live horizontal pan velocity in Ortho before toggling to 3D Perspective.
            for _ in 0..5 {
                springs.step_camera(&mut cur, &target, VP, DT60, params);
            }
            let vel_before = springs.target_velocity();
            assert!(vel_before.x > 500.0, "expected live pan velocity");
            let ortho_before = cur;

            // Toggle to Perspective landing.
            target.projection = CameraProjection::Perspective;
            target.yaw = 16.0_f32.to_radians();
            target.pitch = -19.5_f32.to_radians();
            target.distance = 3100.0;
            target.zoom = 1.0;

            assert!(springs.seed_perspective_from_ortho(&mut cur, &target, VP, params.spring));
            assert_eq!(cur.projection, CameraProjection::Perspective);
            assert_eq!(cur.yaw, 0.0);
            assert_eq!(cur.pitch, 0.0);
            assert_eq!(cur.zoom, 1.0);
            assert!(
                max_corner_pixel_diff(&ortho_before, &cur, VP) < 1e-2,
                "Ortho(zoom={start_zoom}) -> Perspective seed must be pixel-identical at z=0"
            );
            assert!(
                (springs.target_velocity() - vel_before).length() < 1e-3,
                "Ortho -> Perspective seed must preserve live target velocity: before={vel_before:?} after={:?}",
                springs.target_velocity()
            );
        }
    }

    #[test]
    fn perspective_to_ortho_3d_to_flat_unwinds_with_zero_pixel_handoff_and_no_frame0_flip() {
        let mut cur = StageCamera {
            projection: CameraProjection::Perspective,
            target: Vec3::new(1000.0, -700.0, 0.0),
            zoom: 1.0,
            yaw: 16.0_f32.to_radians(),
            pitch: -19.5_f32.to_radians(),
            distance: 3200.0,
            ..StageCamera::default()
        };
        let target = StageCamera {
            projection: CameraProjection::Ortho,
            target: Vec3::new(720.0, -450.0, 0.0),
            zoom: 1.0,
            ..StageCamera::default()
        };
        let mut springs = CameraSpringState::rest(&cur);
        let params = CameraAnimParams::default();

        // Frame 0 MUST stay in Perspective (never flip immediately to Ortho!).
        assert!(springs.step_camera(&mut cur, &target, VP, DT60, params));
        assert_eq!(
            cur.projection,
            CameraProjection::Perspective,
            "Frame 0 of 3D -> Flat must stay in Perspective"
        );

        let mut prev_cam = cur;
        let mut handoff_diff = None;
        let mut persp_frames = 1usize;
        for _ in 0..240 {
            let moved = springs.step_camera(&mut cur, &target, VP, DT60, params);
            if prev_cam.projection == CameraProjection::Perspective
                && cur.projection == CameraProjection::Ortho
            {
                handoff_diff = Some(max_corner_pixel_diff(&prev_cam, &cur, VP));
            }
            if cur.projection == CameraProjection::Perspective {
                persp_frames += 1;
            }
            prev_cam = cur;
            if !moved {
                break;
            }
        }
        assert!(
            persp_frames >= 10,
            "3D -> Flat unwind should animate smoothly in Perspective for multiple frames, got {persp_frames}"
        );
        let diff = handoff_diff.expect("must hand off from Perspective to Ortho");
        assert!(
            diff < 0.35,
            "3D -> Flat Perspective -> Ortho handoff jumped by {diff:.4} px"
        );
        assert_eq!(cur.projection, CameraProjection::Ortho);
        assert_eq!(cur.zoom, 1.0);
        assert_eq!(cur.target, target.target);
        assert!(!springs.needs_step(&cur, &target));
    }

    #[test]
    fn perspective_fit_all_to_flat_overview_never_pops_to_zoom_one_mid_flight() {
        let overview_zoom = 0.28_f32;
        let fov = StageCamera::default().fov_y;
        let fit_all_d = perspective_ortho_equivalent_distance(VP.1 / overview_zoom, fov) * 1.12;
        let mut cur = StageCamera {
            projection: CameraProjection::Perspective,
            target: Vec3::new(1200.0, -900.0, 0.0),
            zoom: 1.0,
            yaw: 16.0_f32.to_radians(),
            pitch: -19.5_f32.to_radians(),
            distance: fit_all_d,
            fov_y: fov,
            ..StageCamera::default()
        };
        let target = StageCamera {
            projection: CameraProjection::Ortho,
            target: Vec3::new(1150.0, -880.0, 0.0),
            zoom: overview_zoom,
            fov_y: fov,
            ..StageCamera::default()
        };
        let mut springs = CameraSpringState::rest(&cur);
        let params = CameraAnimParams::default();

        let mut prev_cam = cur;
        let mut handoff_diff = None;
        for frame in 0..240 {
            let moved = springs.step_camera(&mut cur, &target, VP, DT60, params);
            // Apparent zoom MUST stay zoomed out near `overview_zoom` on EVERY single frame —
            // NEVER snapping to `1.0`!
            let eff_zoom = effective_camera_zoom(&cur, VP.1);
            assert!(
                (0.22..=0.35).contains(&eff_zoom),
                "frame {frame}: apparent zoom popped out of Fit-All band ({eff_zoom:.4}, proj={:?}, cur.zoom={}, cur.dist={})",
                cur.projection,
                cur.zoom,
                cur.distance
            );
            if cur.projection == CameraProjection::Ortho {
                assert!(
                    (cur.zoom - overview_zoom).abs() < 1e-4,
                    "once in Ortho, zoom must land directly at overview_zoom={overview_zoom}, got {}",
                    cur.zoom
                );
            }
            if prev_cam.projection == CameraProjection::Perspective
                && cur.projection == CameraProjection::Ortho
            {
                handoff_diff = Some(max_corner_pixel_diff(&prev_cam, &cur, VP));
            }
            prev_cam = cur;
            if !moved {
                break;
            }
        }
        let diff = handoff_diff.expect("must hand off from Perspective to Flat Overview Ortho");
        assert!(
            diff < 0.35,
            "3D Fit-All -> Flat Overview handoff jumped by {diff:.4} px"
        );
        assert_eq!(cur.projection, CameraProjection::Ortho);
        assert!((cur.zoom - overview_zoom).abs() < 1e-4);
        assert!(!springs.needs_step(&cur, &target));
    }

    #[test]
    fn mid_unwind_reversal_perspective_ortho_perspective_never_snaps_to_zero_angles() {
        let landing = StageCamera {
            projection: CameraProjection::Perspective,
            target: Vec3::new(900.0, -500.0, 0.0),
            zoom: 1.0,
            yaw: 16.0_f32.to_radians(),
            pitch: -19.5_f32.to_radians(),
            distance: 3100.0,
            ..StageCamera::default()
        };
        let flat = StageCamera {
            projection: CameraProjection::Ortho,
            target: Vec3::new(720.0, -450.0, 0.0),
            zoom: 1.0,
            ..StageCamera::default()
        };
        let mut cur = landing;
        let mut springs = CameraSpringState::rest(&cur);
        let params = CameraAnimParams::default();

        // Unwind partway (~100 ms = 6 frames): still in Perspective with non-zero yaw/pitch.
        for _ in 0..6 {
            assert!(springs.step_camera(&mut cur, &flat, VP, DT60, params));
        }
        assert_eq!(cur.projection, CameraProjection::Perspective);
        let mid_yaw = cur.yaw;
        let mid_pitch = cur.pitch;
        let mid_dist = cur.distance;
        assert!(mid_yaw > 0.05 && mid_yaw < landing.yaw);
        assert!(mid_pitch < -0.05 && mid_pitch > landing.pitch);
        let (vy_before, vp_before, vd_before) = springs.orbit_velocities();
        assert!(vy_before < -0.1 && vp_before > 0.1 && vd_before < -500.0);

        // Reverse mid-flight back to 3D Perspective: `seed_perspective_from_ortho` is a no-op,
        // live angles do NOT snap to (0, 0), and spring velocities reverse smoothly!
        assert!(!springs.seed_perspective_from_ortho(&mut cur, &landing, VP, params.spring));
        assert_eq!(cur.yaw, mid_yaw);
        assert_eq!(cur.pitch, mid_pitch);
        assert_eq!(cur.distance, mid_dist);

        // First step after reversal preserves continuity (small delta, never jumps to 0).
        assert!(springs.step_camera(&mut cur, &landing, VP, DT60, params));
        assert!(
            cur.yaw > 0.03 && (cur.yaw - mid_yaw).abs() < 0.08,
            "reversal jumped yaw: mid={mid_yaw} next={}",
            cur.yaw
        );
        assert!(
            cur.pitch < -0.03 && (cur.pitch - mid_pitch).abs() < 0.08,
            "reversal jumped pitch: mid={mid_pitch} next={}",
            cur.pitch
        );

        // Settles cleanly back onto full 3D landing pose.
        for _ in 0..240 {
            if !springs.step_camera(&mut cur, &landing, VP, DT60, params) {
                break;
            }
        }
        assert_eq!(cur.projection, CameraProjection::Perspective);
        assert!((cur.yaw - landing.yaw).abs() < 1e-4);
        assert!((cur.pitch - landing.pitch).abs() < 1e-4);
        assert!((cur.distance - landing.distance).abs() < 0.1);
        assert!(!springs.needs_step(&cur, &landing));
    }

    #[test]
    fn world_origin_shift_preserves_relative_view_and_in_flight_spring_velocity() {
        let mut screens = ScreenSet::new();
        let out = OutputId(42);
        screens.register_test_camera(out, VP);

        // Kick off a horizontal pan so the camera has live in-flight spring velocity.
        screens.target_camera_mut(out).unwrap().target.x += 800.0;
        for _ in 0..5 {
            assert!(screens.step_camera(out, DT60));
        }
        let (cam_before, target_before) = screens.test_camera(out).unwrap();
        let vel_before = screens.test_camera_target_velocity(out).unwrap();
        assert!(vel_before.x > 500.0);

        // Simulate `WmEffect::WorldOriginShift { delta: [1560, -1020, 0] }`.
        let delta = Vec3::new(1560.0, -1020.0, 0.0);
        assert!(screens.shift_camera_origin(out, delta));

        let (cam_after, target_after) = screens.test_camera(out).unwrap();
        let vel_after = screens.test_camera_target_velocity(out).unwrap();
        assert_eq!(cam_after.target, cam_before.target + delta);
        assert_eq!(target_after.target, target_before.target + delta);
        assert!(
            (vel_after - vel_before).length() < 1e-3,
            "origin shift must preserve live spring velocity: before={vel_before:?} after={vel_after:?}"
        );

        // Next spring frame advances smoothly by the same relative displacement as an unshifted
        // camera (zero discontinuity!).
        let mut unshifted_cam = default_camera_for_viewport(VP);
        let mut unshifted_springs = CameraSpringState::rest(&unshifted_cam);
        for _ in 0..5 {
            unshifted_springs.step_camera(
                &mut unshifted_cam,
                &target_before,
                VP,
                DT60,
                CameraAnimParams::default(),
            );
        }
        assert!(
            (unshifted_cam.target - cam_before.target).length() < 1e-4,
            "control camera must match pre-shift camera"
        );
        unshifted_springs.step_camera(
            &mut unshifted_cam,
            &target_before,
            VP,
            DT60,
            CameraAnimParams::default(),
        );
        assert!(screens.step_camera(out, DT60));
        let (cam_next, _) = screens.test_camera(out).unwrap();
        assert!(
            ((cam_next.target - delta) - unshifted_cam.target).length() < 1e-3,
            "post-shift spring trajectory diverged from unshifted: shifted={:?} unshifted={:?}",
            cam_next.target - delta,
            unshifted_cam.target
        );
    }
}
