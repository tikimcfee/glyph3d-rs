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
        let cos_p = self.pitch.cos();
        let offset = Vec3::new(
            self.yaw.sin() * cos_p,
            -self.pitch.sin(),
            self.yaw.cos() * cos_p,
        ) * self.distance.max(10.0);
        self.target + offset
    }

    /// Compute the reverse-Z view-projection matrix for logical viewport `(w, h)`.
    #[must_use]
    pub fn view_proj(&self, viewport: (f32, f32)) -> Mat4 {
        let vp_w = viewport.0.max(1.0);
        let vp_h = viewport.1.max(1.0);
        match self.projection {
            CameraProjection::Ortho => {
                let sx = 2.0 * self.zoom / vp_w;
                let sy = 2.0 * self.zoom / vp_h;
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
                let f = 1.0 / (self.fov_y * 0.5).tan();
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
