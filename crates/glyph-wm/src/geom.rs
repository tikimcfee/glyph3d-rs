//! 2D and 3D spatial geometry primitives for the window manager.
//!
//! World space is right-handed (`+X` right, `+Y` up, `+Z` toward the viewer).
//! Local window coordinates have origin at the window's top-left corner (`+X` right, `+Y` down)
//! so 2D content and pointer coordinates map naturally onto 3D slabs.

use glam::{Mat3, Mat4, Quat, Vec2, Vec3, Vec4};
use serde::{Deserialize, Serialize};

/// Axis-aligned 2D rectangle in logical pixels or workspace-local units (top-left origin, +Y down).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect2D {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect2D {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    #[must_use]
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    #[must_use]
    pub fn center(self) -> Vec2 {
        Vec2::new(self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    #[must_use]
    pub fn contains(self, pt: Vec2) -> bool {
        pt.x >= self.x && pt.x <= self.right() && pt.y >= self.y && pt.y <= self.bottom()
    }

    #[must_use]
    pub fn inset(self, pad: f32) -> Self {
        Self {
            x: self.x + pad,
            y: self.y + pad,
            width: (self.width - 2.0 * pad).max(0.0),
            height: (self.height - 2.0 * pad).max(0.0),
        }
    }
}

/// 3D similarity pose of a workspace or window slab in world space.
///
/// Stored as plain float arrays when serialized so `glyph-wm` stays independent of
/// `glam`'s optional `serde` feature.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform3D {
    /// World-space position of the slab's top-left-front anchor.
    pub translation: Vec3,
    /// World-space orientation (unit quaternion).
    pub rotation: Quat,
    /// Uniform scale factor (`1.0` = 1 logical unit per world unit).
    pub scale: f32,
}

impl Default for Transform3D {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Transform3D {
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
        scale: 1.0,
    };

    #[must_use]
    pub const fn from_translation(translation: Vec3) -> Self {
        Self {
            translation,
            rotation: Quat::IDENTITY,
            scale: 1.0,
        }
    }

    /// Model matrix transforming slab-local coordinates (`+X` right, `+Y` up, `+Z` out) into world space.
    #[must_use]
    pub fn to_mat4(self) -> Mat4 {
        Mat4::from_scale_rotation_translation(
            Vec3::splat(self.scale),
            self.rotation,
            self.translation,
        )
    }

    /// Transform a point from slab-local space into world space.
    #[must_use]
    pub fn transform_point(self, local: Vec3) -> Vec3 {
        self.translation + self.rotation * (local * self.scale)
    }

    /// Transform a world-space point into slab-local space.
    #[must_use]
    pub fn inverse_transform_point(self, world: Vec3) -> Vec3 {
        let inv_scale = if self.scale.abs() > 1e-6 {
            1.0 / self.scale
        } else {
            0.0
        };
        (self.rotation.conjugate() * (world - self.translation)) * inv_scale
    }

    /// Transform a world-space direction vector into slab-local space (ignores translation).
    #[must_use]
    pub fn inverse_transform_dir(self, dir: Vec3) -> Vec3 {
        self.rotation.conjugate() * dir
    }
}

#[derive(Serialize, Deserialize)]
struct Transform3DWire {
    translation: [f32; 3],
    rotation: [f32; 4],
    scale: f32,
}

impl Serialize for Transform3D {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Transform3DWire {
            translation: self.translation.to_array(),
            rotation: self.rotation.to_array(),
            scale: self.scale,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Transform3D {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = Transform3DWire::deserialize(deserializer)?;
        let raw_q = Quat::from_array(w.rotation);
        let rotation = if raw_q.is_finite() && raw_q.length_squared() > 1e-12 {
            raw_q.normalize()
        } else {
            Quat::IDENTITY
        };
        let scale = if w.scale.is_finite() { w.scale } else { 1.0 };
        Ok(Self {
            translation: Vec3::from_array(w.translation),
            rotation,
            scale,
        })
    }
}

/// 3D extents of a window slab.
///
/// Flat 2D surfaces (terminals, 2D UI, video) have `depth == 0.0`.
/// True 3D scenes (e.g. `glyph-engine` Repo views) have `depth > 0.0` extending into `-Z`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bounds3D {
    pub width: f32,
    pub height: f32,
    pub depth: f32,
}

impl Bounds3D {
    #[must_use]
    pub const fn flat(width: f32, height: f32) -> Self {
        Self {
            width,
            height,
            depth: 0.0,
        }
    }

    #[must_use]
    pub const fn volume(width: f32, height: f32, depth: f32) -> Self {
        Self {
            width,
            height,
            depth,
        }
    }
}

/// Oriented 3D clipping box mapping world-space coordinates into unit cube `[-1, 1]^3`.
///
/// Fragment shaders discard any point `p = (world_to_unit * vec4(world_pos, 1.0)).xyz`
/// where `any(abs(p) > 1.0)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipBox {
    pub world_to_unit: Mat4,
}

impl ClipBox {
    /// Build a clip box covering a slab anchored at top-left-front `transform` with `bounds`:
    /// local X in `[0, width]`, local Y in `[-height, 0]`, local Z in `[-depth - back_pad, +16]`.
    /// Both flat and volumetric slabs receive a front `+Z` margin so compositor sub-layers
    /// (content, titlebar, focus frame) on the front face are never clipped out.
    #[must_use]
    pub fn from_slab(transform: Transform3D, bounds: Bounds3D) -> Self {
        if !transform.scale.is_finite() || transform.scale.abs() < 1e-6 {
            // Degenerate zero-scale transform: map every world point outside [-1, 1]^3 without
            // inverting a singular matrix.
            return Self {
                world_to_unit: Mat4::from_cols(
                    glam::Vec4::ZERO,
                    glam::Vec4::ZERO,
                    glam::Vec4::ZERO,
                    glam::Vec4::new(2.0, 2.0, 2.0, 1.0),
                ),
            };
        }
        const FRONT_Z_PAD: f32 = 16.0;
        let depth = bounds.depth.max(0.0);
        let back_z = if depth > 1e-4 {
            -(depth + 1.0)
        } else {
            -FRONT_Z_PAD
        };
        let front_z = FRONT_Z_PAD;
        let hx = (bounds.width * 0.5).max(1e-4);
        let hy = (bounds.height * 0.5).max(1e-4);
        let hz = ((front_z - back_z) * 0.5).max(1e-4);
        let local_center = Vec3::new(
            bounds.width * 0.5,
            -bounds.height * 0.5,
            (front_z + back_z) * 0.5,
        );
        let inv_h = Vec3::new(1.0 / hx, 1.0 / hy, 1.0 / hz);
        let inv_sh = inv_h / transform.scale;
        let t = transform.translation;
        // Analytic inverse of `T(t) * R(q) * S(s) * T(local_center) * S(h)`:
        // `S(1/h) * T(-local_center) * S(1/s) * R(q)^T * T(-t)`.
        let world_to_unit = if transform.rotation == Quat::IDENTITY {
            Mat4::from_cols(
                Vec4::new(inv_sh.x, 0.0, 0.0, 0.0),
                Vec4::new(0.0, inv_sh.y, 0.0, 0.0),
                Vec4::new(0.0, 0.0, inv_sh.z, 0.0),
                Vec4::new(
                    -t.x * inv_sh.x - local_center.x * inv_h.x,
                    -t.y * inv_sh.y - local_center.y * inv_h.y,
                    -t.z * inv_sh.z - local_center.z * inv_h.z,
                    1.0,
                ),
            )
        } else {
            let r_inv = Mat3::from_quat(transform.rotation.conjugate());
            let rt = r_inv * t;
            Mat4::from_cols(
                (r_inv.x_axis * inv_sh).extend(0.0),
                (r_inv.y_axis * inv_sh).extend(0.0),
                (r_inv.z_axis * inv_sh).extend(0.0),
                (-rt * inv_sh - local_center * inv_h).extend(1.0),
            )
        };
        Self { world_to_unit }
    }

    /// Test whether a world-space point falls inside this oriented clip box.
    #[must_use]
    pub fn contains_world(&self, world_pt: Vec3) -> bool {
        let p = self.world_to_unit.transform_point3(world_pt);
        p.x.abs() <= 1.0001 && p.y.abs() <= 1.0001 && p.z.abs() <= 1.0001
    }

    /// Export column-major `[[f32; 4]; 4]` for GPU uniforms.
    #[must_use]
    pub fn to_cols_array_2d(&self) -> [[f32; 4]; 4] {
        self.world_to_unit.to_cols_array_2d()
    }
}

/// Ray in world space used for pointer picking in both orthographic and perspective modes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ray3D {
    pub origin: Vec3,
    pub dir: Vec3,
}

impl Ray3D {
    #[must_use]
    pub fn new(origin: Vec3, dir: Vec3) -> Self {
        Self {
            origin,
            dir: dir.normalize_or_zero(),
        }
    }

    /// Intersect this ray with the front plane (`local z == 0`) of a slab anchored at top-left
    /// `transform` with local X in `[0, width]` and local Y in `[-height, 0]`.
    ///
    /// Returns `(distance_t, local_xy)` where `local_xy` is top-left-origin `+Y` down in
    /// `[0..width] × [0..height]`.
    #[must_use]
    pub fn intersect_slab_front(
        self,
        transform: Transform3D,
        bounds: Bounds3D,
    ) -> Option<(f32, Vec2)> {
        if !transform.scale.is_finite() || transform.scale.abs() < 1e-6 {
            return None;
        }
        let local_origin = transform.inverse_transform_point(self.origin);
        let local_dir = transform.inverse_transform_dir(self.dir);
        if local_dir.z.abs() < 1e-6 {
            return None;
        }
        let t_local = -local_origin.z / local_dir.z;
        if t_local < 0.0 {
            return None;
        }
        let hit = local_origin + local_dir * t_local;
        let x = hit.x;
        let y_down = -hit.y;
        if x >= 0.0 && x <= bounds.width && y_down >= 0.0 && y_down <= bounds.height {
            let world_hit = transform.transform_point(hit);
            let dist = (world_hit - self.origin).dot(self.dir);
            if dist >= 0.0 {
                return Some((dist, Vec2::new(x, y_down)));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_clip_matrix(transform: Transform3D, bounds: Bounds3D) -> Mat4 {
        const FRONT_Z_PAD: f32 = 16.0;
        let depth = bounds.depth.max(0.0);
        let back_z = if depth > 1e-4 {
            -(depth + 1.0)
        } else {
            -FRONT_Z_PAD
        };
        let hx = (bounds.width * 0.5).max(1e-4);
        let hy = (bounds.height * 0.5).max(1e-4);
        let hz = ((FRONT_Z_PAD - back_z) * 0.5).max(1e-4);
        let local_center = Vec3::new(
            bounds.width * 0.5,
            -bounds.height * 0.5,
            (FRONT_Z_PAD + back_z) * 0.5,
        );
        (transform.to_mat4()
            * Mat4::from_translation(local_center)
            * Mat4::from_scale(Vec3::new(hx, hy, hz)))
        .inverse()
    }

    #[test]
    fn clip_box_analytic_inverse_matches_mat4_inverse() {
        let cases = [
            (
                Transform3D::from_translation(Vec3::new(320.0, -180.0, 0.0)),
                Bounds3D::flat(800.0, 600.0),
            ),
            (
                Transform3D {
                    translation: Vec3::new(-120.5, 44.25, -80.0),
                    rotation: Quat::from_euler(glam::EulerRot::YXZ, 0.42, -0.25, 0.13),
                    scale: 1.75,
                },
                Bounds3D::volume(640.0, 480.0, 120.0),
            ),
            (
                Transform3D {
                    translation: Vec3::new(10.0, 20.0, 30.0),
                    rotation: Quat::from_rotation_z(-0.9),
                    scale: -0.5,
                },
                Bounds3D::volume(200.0, 150.0, 0.0),
            ),
        ];
        for (transform, bounds) in cases {
            let analytic = ClipBox::from_slab(transform, bounds)
                .world_to_unit
                .to_cols_array();
            let reference = reference_clip_matrix(transform, bounds).to_cols_array();
            for (a, b) in analytic.iter().zip(reference.iter()) {
                assert!(
                    (a - b).abs() < 1e-4,
                    "analytic {analytic:?} differed from reference {reference:?} for {transform:?} {bounds:?}"
                );
            }
        }
    }
}
