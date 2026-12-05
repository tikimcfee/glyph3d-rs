//! Plain cull and backdrop records and padding constants shared by layout,
//! repo, agent_transcript and `glyph_scene::cull`.

use bytemuck::{Pod, Zeroable};

/// Per-segment cull record, 48 B. One segment per FILE in repo mode; text
/// scenes stage a single segment covering the whole block. Bounds are
/// WORLD-space with the group offset already applied.
///
/// NOT a GPU struct, despite the `Pod` derive and the comment this replaced,
/// which claimed it mirrored a `SegCull` in cull.wgsl. It does not: that shader
/// declares only `BackdropInst` and `Camera`, culling is entirely CPU-side
/// (`cull_segments`), and this type is never uploaded to any buffer — no
/// `write_buffer`, no `cast_slice`, no test pinning its layout. The derive and
/// the old `_pad` lane were vestigial.
///
/// The z lanes replace that `_pad`, so the struct is still 48 B and `tint` is
/// still at offset 32. They exist because the old code did not merely lack
/// depth — it ASSERTED a false one, testing every segment as though it spanned
/// z ∈ [-1, 1]. That was true while all instances lived in the z=0 plane, and
/// WrapBack made it false by spending wraps in depth.
/// Stage F: one sub-file block for hierarchical frustum culling.
/// Divides large files (>512 glyphs) into localized chunks so off-screen lines
/// are culled on the CPU rather than dispatching tens of thousands of instances to the GPU.
/// Number of glyph instances per sub-segment block cull chunk.
pub const SUBSEG_BLOCK_SIZE: usize = 512;

/// World-unit safety padding margins applied to `BlockCull` AABBs [min_x, min_y, min_z].
/// Accommodates glyph visual overhang (italic slant, accents, descenders) past nominal cell bounds
/// to prevent visual popping or premature frustum clipping.
pub const BLOCK_CULL_PAD_MIN: [f32; 3] = [0.5, 0.5, 0.2];

/// World-unit safety padding margins applied to `BlockCull` AABBs [max_x, max_y, max_z].
pub const BLOCK_CULL_PAD_MAX: [f32; 3] = [0.8, 0.8, 0.2];

/// World-unit safety padding margins applied to file-level `SegCull` AABBs [min_x, min_y].
pub const SEG_CULL_PAD_MIN: [f32; 2] = [0.3, 0.5];

/// World-unit safety padding margins applied to file-level `SegCull` AABBs [max_x, max_y].
pub const SEG_CULL_PAD_MAX: [f32; 2] = [0.6, 0.75];

/// World-unit depth safety padding applied to file pick AABBs.
pub const PICK_AABB_PAD_Z: f32 = 0.1;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct BlockCull {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub slot_base: u32,
    pub slot_count: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SegCull {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub slot_base: u32,
    pub slot_count: u32,
    /// rgb = mean LINEAR ink color (sRGB bytes pow-2.2 decoded at staging);
    /// w = effective per-pixel ink coverage E at deep minification
    /// (`ink_frac × [lod] backdrop_gain`, clamped to 1) — the backdrop alpha.
    pub tint: [f32; 4],
    /// Sub-file blocks for large files, allowing fine-grained CPU frustum culling.
    pub blocks: Vec<BlockCull>,
}

/// Stage F — world cell footprint used for ink-density estimates: em advance
/// 1229/2320 ≈ 0.53 world units × 1.25 line pitch. Approximation only; it
/// feeds the backdrop haze alpha, never any layout decision.
pub const GLYPH_CELL_AREA: f32 = (1229.0 / 2320.0) * 1.25;

/// Stage F — one far-LOD backdrop quad, 48 B, mirrors `BackdropInst` in
/// cull.wgsl: world rect + premultiplied-ready color (rgb linear, a = E) + far-Z reading depth.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct BackdropInst {
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub rgba: [f32; 4],
    pub depth: [f32; 4],
}
