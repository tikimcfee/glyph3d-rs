//! Plain mesh instance/vertex records and the library page-face builder.

use bytemuck::{Pod, Zeroable};

/// A single vertex of a generic 3D mesh.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct MeshVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
}

/// Instance data for rendering a generic 3D mesh.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct MeshInstance {
    pub world_col0: [f32; 4],
    pub world_col1: [f32; 4],
    pub world_col2: [f32; 4],
    pub color: [f32; 4],
    pub material_params: [f32; 4],
}

impl MeshInstance {
    /// Create instance data from an affine transform, color, and material parameters.
    pub fn from_affine(affine: glam::Affine3A, color: [f32; 4], material_params: [f32; 4]) -> Self {
        Self {
            world_col0: [
                affine.matrix3.x_axis.x,
                affine.matrix3.x_axis.y,
                affine.matrix3.x_axis.z,
                affine.translation.x,
            ],
            world_col1: [
                affine.matrix3.y_axis.x,
                affine.matrix3.y_axis.y,
                affine.matrix3.y_axis.z,
                affine.translation.y,
            ],
            world_col2: [
                affine.matrix3.z_axis.x,
                affine.matrix3.z_axis.y,
                affine.matrix3.z_axis.z,
                affine.translation.z,
            ],
            color,
            material_params,
        }
    }
}

/// The unit geometry to render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitMesh {
    /// A quad centered at origin, lying in the XY plane (Z=0), size 1x1.
    Quad,
    /// A cube centered at origin, size 1x1x1.
    Cube,
}

/// The page face behind every sheet: a quad `size` wide centred on the
/// sheet, `gap` behind its plane (`[library] page_faces`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FaceSpec {
    pub size: [f32; 2],
    pub gap: f32,
    pub color: [f32; 4],
}

/// The face of a sheet whose world is `sheet`: bevy's extraction of the
/// face as it was spawned — a child of the sheet at (0, 0, -gap), drawing a
/// unit quad scaled to the page and centred on `origin + size / 2` —
/// written as the similarity it is: the translation is the sheet's plus the
/// offset carried through the sheet's rotation and scale, the matrix the
/// sheet's rotation (glam's `Mat3::from_quat`) times its scale times the
/// page size. For the library's sheets, which never rotate, every product
/// is with 1 or 0 and every sum is with 0 except the offset's, so the
/// instance comes out bit for bit as bevy's extraction made it.
pub(crate) fn face_instance(
    sheet: &glyph_scene_graph::Similarity,
    spec: &FaceSpec,
) -> MeshInstance {
    let s = sheet.scale;
    let q = sheet.rotation;
    let off = [0.0, 0.0, -spec.gap];
    let r = glyph_scene_graph::transform::rotate(q, [off[0] * s, off[1] * s, off[2] * s]);
    let t = [
        sheet.translation[0] + r[0],
        sheet.translation[1] + r[1],
        sheet.translation[2] + r[2],
    ];
    let (x2, y2, z2) = (q[0] + q[0], q[1] + q[1], q[2] + q[2]);
    let (xx, xy, xz) = (q[0] * x2, q[0] * y2, q[0] * z2);
    let (yy, yz, zz) = (q[1] * y2, q[1] * z2, q[2] * z2);
    let (wx, wy, wz) = (q[3] * x2, q[3] * y2, q[3] * z2);
    let mx = [(1.0 - (yy + zz)) * s, (xy + wz) * s, (xz - wy) * s];
    let my = [(xy - wz) * s, (1.0 - (xx + zz)) * s, (yz + wx) * s];
    let mz = [(xz + wy) * s, (yz - wx) * s, (1.0 - (xx + yy)) * s];
    // bevy's extraction skipped a face whose world had (almost) no scale; a
    // zero instance draws nothing.
    let dot = |v: [f32; 3]| v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if dot(mx) + dot(my) + dot(mz) < 1e-6 {
        return MeshInstance::zeroed();
    }
    let (size, origin) = (spec.size, [-spec.size[0] / 2.0, -spec.size[1] / 2.0]);
    let centre = [origin[0] + size[0] * 0.5, origin[1] + size[1] * 0.5];
    let at = [0, 1, 2].map(|k| t[k] + (mx[k] * centre[0] + my[k] * centre[1]));
    MeshInstance {
        world_col0: [mx[0] * size[0], mx[1] * size[0], mx[2] * size[0], at[0]],
        world_col1: [my[0] * size[1], my[1] * size[1], my[2] * size[1], at[1]],
        world_col2: [mz[0], mz[1], mz[2], at[2]],
        color: spec.color,
        material_params: [0.0; 4],
    }
}
