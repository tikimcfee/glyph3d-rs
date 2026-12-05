//! Prepared frame payload and the plain cost, uniform, region and range
//! records carried by [`FrameData`].

use std::cell::Ref;
use std::ops::Range;

use bytemuck::{Pod, Zeroable};

use super::cull::BackdropInst;
#[cfg(feature = "wgpu")]
use super::instance::FrameUniform;
use super::instance::{GroupRow, Params};
use super::mesh::MeshInstance;

/// `struct Env` in environment.wgsl: two mat4 then eleven vec4, 304 B. Pinned
/// on both sides — here and in `native/tests/wgsl.rs` (naga's span).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct EnvUniform {
    /// The inverse of proj × view-rotation (camera-relative), column-major.
    pub inv_vp_rel: [f32; 16],
    pub vp_rel: [f32; 16],
    /// xyz = eye (world), w = ground_y.
    pub eye: [f32; 4],
    pub grid_origin: [f32; 4],
    pub spacing: [f32; 4],
    pub fade: [f32; 4],
    pub ground: [f32; 4],
    pub minor_line: [f32; 4],
    pub major_line: [f32; 4],
    pub axis_x: [f32; 4],
    pub axis_z: [f32; 4],
    pub sky_horizon: [f32; 4],
    pub sky_zenith: [f32; 4],
}

/// What one host table's upload did and cost (the instruments:
/// `GLYPH_LIBRARY_TIMING`, the profiler's CPU scopes).
#[derive(Clone, Copy, Debug, Default)]
pub struct UploadCost {
    /// Rows whose bytes changed.
    pub rows: usize,
    /// Bytes the runs cover (whole runs: a run may carry clean rows).
    pub bytes: usize,
    /// Host time: rebuilding the rows, planning and queueing the writes.
    pub ms: f64,
}

/// The instance library_regions.wgsl draws (its vertex attributes), 64 B.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable, PartialEq)]
pub struct RegionInstance {
    pub col0: [f32; 4],
    pub col1: [f32; 4],
    pub col2: [f32; 4],
    pub color: [f32; 4],
}

const _: () = assert!(
    std::mem::size_of::<RegionInstance>() == 64,
    "library_regions.wgsl draws 64 B instances"
);

/// The region draw's dials: `RegionParams` in library_regions.wgsl less its
/// picked index and count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionParams {
    pub edge_opacity: f32,
    pub edge_px: f32,
    pub picked_opacity: f32,
    pub picked_edge_opacity: f32,
}

/// What one frame's region work did and cost on the CPU (`REGIONTIME`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RegionCost {
    /// Refit slots taken from the tree cull (any library node).
    pub refits: usize,
    /// Instances recomposed (a refit box or a resolved directory).
    pub composed: usize,
    /// Instances whose bytes changed, and the bytes written for them.
    pub uploaded: usize,
    pub bytes: usize,
    pub ms: f64,
}

/// Slot ranges per chunk, chunk-major and ascending within a chunk (the
/// order the glyph pass records, so the within-pixel blend order is fixed):
/// one flat list and each chunk's start in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChunkRanges {
    ranges: Vec<Range<u32>>,
    /// `starts[k]..starts[k + 1]` are chunk k's ranges (`chunk_count() + 1`
    /// entries).
    starts: Vec<usize>,
}

impl ChunkRanges {
    /// From (chunk, range) pairs in chunk-major order over `chunk_count`
    /// chunks (a pair past the last chunk is refused).
    pub(crate) fn from_pairs(pairs: &[(u32, Range<u32>)], chunk_count: u32) -> Self {
        let mut starts = Vec::with_capacity(chunk_count as usize + 1);
        let mut ranges = Vec::with_capacity(pairs.len());
        starts.push(0);
        for k in 0..chunk_count {
            ranges.extend(
                pairs
                    .iter()
                    .filter(|(c, _)| *c == k)
                    .map(|(_, r)| r.clone()),
            );
            starts.push(ranges.len());
        }
        assert_eq!(
            ranges.len(),
            pairs.len(),
            "every glyph range names a chunk below {chunk_count}"
        );
        Self { ranges, starts }
    }

    pub fn chunk_count(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    /// Chunk `k`'s ranges (empty past the last chunk).
    pub fn chunk(&self, k: usize) -> &[Range<u32>] {
        match (self.starts.get(k), self.starts.get(k + 1)) {
            (Some(&a), Some(&b)) => &self.ranges[a..b],
            _ => &[],
        }
    }

    /// Every chunk's ranges, in chunk order (`G3FrameInputs::chunk_ranges`).
    pub fn per_chunk(&self) -> Vec<&[Range<u32>]> {
        (0..self.chunk_count()).map(|k| self.chunk(k)).collect()
    }

    /// (chunk, range) pairs in record order (the wgpu glyph pass's form).
    pub fn pairs(&self) -> Vec<(u32, Range<u32>)> {
        (0..self.chunk_count())
            .flat_map(|k| self.chunk(k).iter().map(move |r| (k as u32, r.clone())))
            .collect()
    }

    /// Ranges over every chunk.
    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    /// Slots over every range.
    pub fn slot_count(&self) -> u64 {
        self.ranges.iter().map(|r| u64::from(r.end - r.start)).sum()
    }
}

/// The selection a frame highlights: the selected glyphs' slot ranges per
/// chunk (drawn into the mask) and the tint the composite adds where the
/// mask covers.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameSelection {
    pub ranges: ChunkRanges,
    /// rgb (linear) and strength: `[glyph_scene] selection_tint`.
    pub tint: [f32; 4],
}

/// What the CPU half cost, for the instruments the drawing half reports
/// (`GLYPH_PROFILE`'s CPU scopes, `REGIONTIME`).
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameCosts {
    pub rows: UploadCost,
    pub faces: UploadCost,
    pub regions: RegionCost,
    /// The CPU cull, when the scene culls (0 under --no-cull).
    pub cull_ms: f32,
    /// The library animation's last step before this frame: its ease and
    /// its move notes, ms (0, 0 when nothing animated).
    pub library: (f64, f64),
}

/// One frame, prepared: see `glyph_scene::frame`'s module header.
pub struct FrameData<'a> {
    // ── every frame ──
    pub viewport: [u32; 2],
    pub time: f32,
    /// proj × view, column-major, reverse-Z (depth clears to 0.0 and tests
    /// GREATER_OR_EQUAL).
    pub view_proj: [f32; 16],
    pub eye: [f32; 3],
    /// Pixels per world unit at distance 1 (height / 2·tan(fov/2)).
    pub px_scale: f32,
    /// The pass's clear colour (`[glyph_scene] clear_color`, linear).
    pub clear_color: [f64; 4],
    /// The environment's uniform (environment.wgsl `Env`); None: off.
    pub env: Option<EnvUniform>,
    /// The CPU cull's backdrop survivors.
    pub backdrops: Vec<BackdropInst>,
    /// The glyph slot ranges to draw, per chunk (empty for a field that
    /// culls itself).
    pub glyph_ranges: ChunkRanges,
    pub selection: Option<FrameSelection>,
    /// The library's region instances (empty without a library or with
    /// `[library] regions` off), the runs that changed this frame, the
    /// draw's dials and the picked region.
    pub regions: Option<Ref<'a, Vec<RegionInstance>>>,
    pub region_runs: Vec<Range<u32>>,
    pub region_params: Option<RegionParams>,
    pub picked_region: Option<usize>,
    // ── slow groups ──
    pub params_generation: u64,
    pub params: Params,
    /// The group table (96 B rows) and the runs changed this frame.
    pub groups_generation: u64,
    pub group_rows: Ref<'a, Vec<GroupRow>>,
    pub group_runs: Vec<Range<u32>>,
    /// The library's page faces and the runs changed this frame (None
    /// without a library or with `[library] page_faces` off).
    pub faces_generation: u64,
    pub faces: Option<Ref<'a, Vec<MeshInstance>>>,
    pub face_runs: Vec<Range<u32>>,
    /// The layout controller's scene meshes (quads, then cubes).
    pub meshes_generation: u64,
    pub quads: &'a [MeshInstance],
    pub cubes: &'a [MeshInstance],
    // ── what a renderer draws the glyphs from (2026-10-26; the wgpu half
    // syncs its device copy from the field itself, 2026-10-31) ──
    /// The field's slots on the host, in blocks that are its chunks. A
    /// consumer holding the blocks' `Arc`s sees a written block as a new
    /// one; one holding none reads `HostSlots::version`.
    pub slots: Ref<'a, glyph_field::HostSlots>,
    /// The Derived field's group overrides table (index 0 unused), and its
    /// version, bumped by every write to it.
    pub group_overrides: Ref<'a, [u32]>,
    pub group_overrides_version: u64,
    /// The item table the Derived shader reads, fixed for the scene's life.
    pub item_table: &'a [glyph_field::ItemParamsGpu],
    /// The atlas the scene was staged against (glyph map, curves, advances,
    /// the emoji sheet's levels), fixed for the scene's life: a host
    /// renderer's static tables, held by the `Arc` as long as it needs them.
    pub atlas: &'a std::sync::Arc<crate::atlas::Atlas>,
    // ── for the wgpu half only ──
    pub costs: FrameCosts,
    #[cfg(feature = "wgpu")]
    /// The frame uniform the stored fields' shaders read.
    pub(crate) uniform: FrameUniform,
}

#[cfg(test)]
mod tests {
    use super::{ChunkRanges, EnvUniform};

    #[test]
    fn env_uniform_is_304_bytes() {
        // Two mat4 (128) + eleven vec4 (176); naga's span for `struct Env`
        // is pinned to the same figure in native/tests/wgsl.rs.
        assert_eq!(std::mem::size_of::<EnvUniform>(), 304);
    }

    #[test]
    fn chunk_ranges_keep_record_order_and_hand_out_per_chunk_slices() {
        let pairs = vec![(0, 0..4), (0, 9..12), (2, 1..2)];
        let c = ChunkRanges::from_pairs(&pairs, 3);
        assert_eq!(c.chunk_count(), 3);
        assert_eq!(c.chunk(0), &[0..4, 9..12]);
        assert!(c.chunk(1).is_empty());
        assert_eq!(c.chunk(2), std::slice::from_ref(&(1..2)));
        assert!(c.chunk(7).is_empty());
        assert_eq!(c.pairs(), pairs);
        assert_eq!(c.per_chunk().len(), 3);
        assert_eq!((c.range_count(), c.slot_count()), (3, 8));
        assert_eq!(ChunkRanges::from_pairs(&[], 0).chunk_count(), 0);
    }
}
