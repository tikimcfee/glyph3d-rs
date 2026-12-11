//! Unified 3D camera supporting both pixel-exact orthographic mode and perspective 3D orbit.
//!
//! Coordinates are right-handed (`+X` right, `+Y` up, `+Z` toward viewer) with WebGPU
//! reverse-Z depth (`Depth32Float`, clear `0.0`, compare `GreaterEqual`).

use glam::{Mat4, Vec2, Vec3, Vec4};
use glyph_wm::{CameraProjection, Ray3D};

/// Default reverse-Z ortho depth range.
pub const DEFAULT_Z_MIN: f32 = -4000.0;
pub const DEFAULT_Z_MAX: f32 = 4000.0;

/// Unified 3D stage camera driving one output viewport.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageCamera {
    pub projection: CameraProjection,
    /// World point the camera looks at (in ortho mode, XY center of the viewport).
    pub target: Vec3,
    /// Ortho zoom: logical pixels per world unit (`1.0` = 1:1 logical pixel mapping).
    pub zoom: f32,
    /// Perspective orbit yaw in radians (`0.0` = looking along `-Z`).
    pub yaw: f32,
    /// Perspective orbit pitch in radians (`0.0` = level, negative = looking slightly down).
    pub pitch: f32,
    /// Perspective eye distance from `target` in world units.
    pub distance: f32,
    /// Vertical field of view in radians for perspective mode.
    pub fov_y: f32,
    /// Near plane for perspective mode (reverse-Z infinite/far projection).
    pub near: f32,
    /// Far plane for perspective mode.
    pub far: f32,
}

impl Default for StageCamera {
    fn default() -> Self {
        Self {
            projection: CameraProjection::Ortho,
            target: Vec3::new(640.0, -400.0, 0.0),
            zoom: 1.0,
            yaw: 0.0,
            pitch: -0.22,
            distance: 1100.0,
            fov_y: 50.0_f32.to_radians(),
            near: 1.0,
            far: 20000.0,
        }
    }
}

impl StageCamera {
    /// Compute the perspective camera eye position in world space.
    #[must_use]
    pub fn eye_position(&self) -> Vec3 {
        let pitch = self.pitch.clamp(-1.55, 1.55);
        let cos_p = pitch.cos();
        let offset = Vec3::new(self.yaw.sin() * cos_p, -pitch.sin(), self.yaw.cos() * cos_p)
            * self.distance.max(10.0);
        self.target + offset
    }

    /// Compute the reverse-Z view-projection matrix for logical viewport `(w, h)`.
    #[must_use]
    pub fn view_proj(&self, viewport: (f32, f32)) -> Mat4 {
        let vp_w = viewport.0.max(1.0);
        let vp_h = viewport.1.max(1.0);
        match self.projection {
            CameraProjection::Ortho => {
                let zoom = self.zoom.max(1e-4);
                let sx = 2.0 * zoom / vp_w;
                let sy = 2.0 * zoom / vp_h;
                let z_span = (DEFAULT_Z_MAX - DEFAULT_Z_MIN).max(1.0);
                let sz = 1.0 / z_span;
                let tx = -self.target.x * sx;
                let ty = -self.target.y * sy;
                let tz = -DEFAULT_Z_MIN * sz;
                Mat4::from_cols(
                    Vec4::new(sx, 0.0, 0.0, 0.0),
                    Vec4::new(0.0, sy, 0.0, 0.0),
                    Vec4::new(0.0, 0.0, sz, 0.0),
                    Vec4::new(tx, ty, tz, 1.0),
                )
            }
            CameraProjection::Perspective => {
                let eye = self.eye_position();
                let view = glam::camera::rh::view::look_at_mat4(eye, self.target, Vec3::Y);
                let aspect = vp_w / vp_h;
                // Reverse-Z finite perspective (near -> 1.0, far -> 0.0) for WebGPU [0, 1] depth.
                let fov_y = self.fov_y.clamp(0.05, 3.0);
                let f = 1.0 / (fov_y * 0.5).tan();
                let near = self.near.max(0.1);
                let far = self.far.max(near + 1.0);
                let c = near / (far - near);
                let proj = Mat4::from_cols(
                    Vec4::new(f / aspect, 0.0, 0.0, 0.0),
                    Vec4::new(0.0, f, 0.0, 0.0),
                    Vec4::new(0.0, 0.0, c, -1.0),
                    Vec4::new(0.0, 0.0, far * c, 0.0),
                );
                proj * view
            }
        }
    }

    /// Cast a world-space picking ray through logical screen pixel `(x, y)` (top-left origin, +Y down).
    #[must_use]
    pub fn screen_ray(&self, screen_px: Vec2, viewport: (f32, f32)) -> Ray3D {
        let vp_w = viewport.0.max(1.0);
        let vp_h = viewport.1.max(1.0);
        match self.projection {
            CameraProjection::Ortho => {
                let wx = self.target.x + (screen_px.x - vp_w * 0.5) / self.zoom.max(1e-4);
                let wy = self.target.y - (screen_px.y - vp_h * 0.5) / self.zoom.max(1e-4);
                Ray3D::new(Vec3::new(wx, wy, DEFAULT_Z_MAX - 1.0), Vec3::NEG_Z)
            }
            CameraProjection::Perspective => {
                let ndc_x = (screen_px.x / vp_w) * 2.0 - 1.0;
                let ndc_y = 1.0 - (screen_px.y / vp_h) * 2.0;
                let inv_vp = self.view_proj(viewport).inverse();
                let near_h = inv_vp * Vec4::new(ndc_x, ndc_y, 1.0, 1.0);
                let far_h = inv_vp * Vec4::new(ndc_x, ndc_y, 0.001, 1.0);
                let near_w = near_h.truncate() / near_h.w.max(1e-6);
                let far_w = far_h.truncate() / far_h.w.max(1e-6);
                Ray3D::new(near_w, far_w - near_w)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::Quat;
    use glyph_wm::{Bounds3D, Transform3D};

    const VP: (f32, f32) = (1280.0, 800.0);

    /// NDC -> top-left-origin logical pixel.
    fn ndc_to_px(ndc: Vec3, vp: (f32, f32)) -> Vec2 {
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    fn ortho() -> StageCamera {
        StageCamera::default()
    }

    fn perspective() -> StageCamera {
        StageCamera {
            projection: CameraProjection::Perspective,
            yaw: 0.35,
            pitch: -0.25,
            ..StageCamera::default()
        }
    }

    #[test]
    fn ortho_maps_world_units_to_logical_pixels_exactly() {
        let cam = ortho();
        let vp = cam.view_proj(VP);
        // Default target (640, -400) puts world (0, 0) at the top-left pixel corner.
        let tl = vp.project_point3(Vec3::ZERO);
        assert!(
            (tl.x + 1.0).abs() < 1e-6 && (tl.y - 1.0).abs() < 1e-6,
            "{tl}"
        );
        let br = vp.project_point3(Vec3::new(1280.0, -800.0, 0.0));
        assert!(
            (br.x - 1.0).abs() < 1e-6 && (br.y + 1.0).abs() < 1e-6,
            "{br}"
        );
        // Every whole world unit is one logical pixel: pixel centres land on half-units.
        for (wx, wy) in [(0.5, -0.5), (100.5, -37.5), (1279.5, -799.5)] {
            let px = ndc_to_px(vp.project_point3(Vec3::new(wx, wy, 0.0)), VP);
            assert!((px - Vec2::new(wx, -wy)).length() < 1e-3, "{px}");
        }
        // Zoom 2 doubles the pixel span of a world unit about the target.
        let z2 = StageCamera { zoom: 2.0, ..cam };
        let a = ndc_to_px(
            z2.view_proj(VP)
                .project_point3(Vec3::new(640.0, -400.0, 0.0)),
            VP,
        );
        let b = ndc_to_px(
            z2.view_proj(VP)
                .project_point3(Vec3::new(650.0, -400.0, 0.0)),
            VP,
        );
        assert!((a - Vec2::new(640.0, 400.0)).length() < 1e-3);
        assert!((b.x - a.x - 20.0).abs() < 1e-3);
    }

    #[test]
    fn ortho_depth_is_reverse_z_toward_the_viewer() {
        let vp = ortho().view_proj(VP);
        let back = vp.project_point3(Vec3::new(0.0, 0.0, DEFAULT_Z_MIN)).z;
        let mid = vp.project_point3(Vec3::new(0.0, 0.0, 0.0)).z;
        let front = vp.project_point3(Vec3::new(0.0, 0.0, DEFAULT_Z_MAX)).z;
        assert!(
            back.abs() < 1e-6 && (front - 1.0).abs() < 1e-6,
            "{back} {front}"
        );
        assert!(back < mid && mid < front);
    }

    #[test]
    fn perspective_depth_is_reverse_z_and_orders_by_distance() {
        let cam = perspective();
        let vp = cam.view_proj(VP);
        let eye = cam.eye_position();
        let fwd = (cam.target - eye).normalize();
        let depth = |d: f32| vp.project_point3(eye + fwd * d).z;
        assert!(
            (depth(cam.near) - 1.0).abs() < 1e-4,
            "near {}",
            depth(cam.near)
        );
        assert!(depth(cam.far).abs() < 1e-4, "far {}", depth(cam.far));
        let (d_near, d_target, d_far) = (depth(200.0), depth(cam.distance), depth(5000.0));
        assert!(
            d_near > d_target && d_target > d_far,
            "{d_near} {d_target} {d_far}"
        );
        assert!(d_target > 0.0 && d_target < 1.0);
        // The target sits at the viewport centre.
        let c = ndc_to_px(vp.project_point3(cam.target), VP);
        assert!((c - Vec2::new(640.0, 400.0)).length() < 1e-2, "{c}");
    }

    /// Project a slab's local point to the screen, cast `screen_ray` back through that pixel,
    /// and land on the same local point.
    fn assert_round_trip(cam: &StageCamera, slab: Transform3D, bounds: Bounds3D) {
        let vp = cam.view_proj(VP);
        for local in [
            Vec2::new(120.0, 80.0),
            Vec2::new(10.0, 10.0),
            Vec2::new(390.0, 290.0),
        ] {
            let world = slab.transform_point(Vec3::new(local.x, -local.y, 0.0));
            let px = ndc_to_px(vp.project_point3(world), VP);
            let ray = cam.screen_ray(px, VP);
            let (t, hit) = ray.intersect_slab_front(slab, bounds).unwrap_or_else(|| {
                panic!("{:?}: ray through {px} missed the slab", cam.projection)
            });
            assert!(t > 0.0);
            assert!(
                (hit - local).length() < 0.05,
                "{:?}: {local} -> px {px} -> {hit}",
                cam.projection
            );
        }
        // A pixel well off the slab misses it.
        assert!(cam
            .screen_ray(Vec2::new(2.0, 790.0), VP)
            .intersect_slab_front(slab, bounds)
            .is_none());
    }

    #[test]
    fn screen_ray_round_trips_onto_a_slab_in_ortho() {
        let slab = Transform3D::from_translation(Vec3::new(300.0, -200.0, 0.0));
        assert_round_trip(&ortho(), slab, Bounds3D::flat(400.0, 300.0));
    }

    #[test]
    fn screen_ray_round_trips_onto_a_rotated_slab_in_perspective() {
        let slab = Transform3D {
            translation: Vec3::new(450.0, -250.0, 40.0),
            rotation: Quat::from_rotation_y(-0.3),
            scale: 1.0,
        };
        assert_round_trip(&perspective(), slab, Bounds3D::flat(400.0, 300.0));
    }
}
