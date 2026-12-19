//! Prepared frame payload and the plain cost, uniform, region and range
//! records carried by [`FrameData`].

use std::cell::Ref;
use std::ops::Range;

use bytemuck::{Pod, Zeroable};

use super::cull::BackdropInst;
use super::instance::{FieldParams, FrameUniform, GroupRow};
use super::mesh::MeshInstance;

/// `struct Env` in environment.wgsl: two mat4 then eleven vec4, 304 B. Pinned
/// on both sides — here and in `crates/glyph-engine/tests/wgsl.rs` (naga's span).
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
/// one flat `(chunk, range)` slice and each chunk's start offset in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChunkRanges {
    pairs: Vec<(u32, Range<u32>)>,
    /// `starts[k]..starts[k + 1]` are chunk k's entries (`chunk_count() + 1`
    /// entries).
    starts: Vec<usize>,
}

impl ChunkRanges {
    /// From `(chunk, range)` pairs over `chunk_count` chunks in O(`chunk_count` + `pairs.len()`),
    /// preserving within-chunk order (a pair past the last chunk panics).
    pub fn from_pairs(pairs: &[(u32, Range<u32>)], chunk_count: u32) -> Self {
        let n = chunk_count as usize;
        let mut starts = vec![0usize; n + 1];
        let mut prev_chunk = 0u32;
        let mut in_order = true;
        for &(c, _) in pairs {
            assert!(
                c < chunk_count,
                "every glyph range names a chunk below {chunk_count}"
            );
            if c < prev_chunk {
                in_order = false;
            }
            prev_chunk = c;
            starts[c as usize + 1] += 1;
        }
        for k in 1..=n {
            starts[k] += starts[k - 1];
        }
        let sorted = if in_order {
            pairs.to_vec()
        } else {
            let mut out = vec![(0u32, 0u32..0u32); pairs.len()];
            let mut write_pos = starts[..n].to_vec();
            for (c, r) in pairs {
                let idx = &mut write_pos[*c as usize];
                out[*idx] = (*c, r.clone());
                *idx += 1;
            }
            out
        };
        Self {
            pairs: sorted,
            starts,
        }
    }

    /// Take ownership of `pairs` over `chunk_count` chunks in O(`chunk_count` + `pairs.len()`):
    /// zero extra allocation/copy when `pairs` is already chunk-major (the common cull output).
    pub fn from_vec(pairs: Vec<(u32, Range<u32>)>, chunk_count: u32) -> Self {
        let n = chunk_count as usize;
        let mut starts = vec![0usize; n + 1];
        let mut prev_chunk = 0u32;
        let mut in_order = true;
        for &(c, _) in &pairs {
            assert!(
                c < chunk_count,
                "every glyph range names a chunk below {chunk_count}"
            );
            if c < prev_chunk {
                in_order = false;
            }
            prev_chunk = c;
            starts[c as usize + 1] += 1;
        }
        for k in 1..=n {
            starts[k] += starts[k - 1];
        }
        let sorted = if in_order {
            pairs
        } else {
            let mut out = vec![(0u32, 0u32..0u32); pairs.len()];
            let mut write_pos = starts[..n].to_vec();
            for (c, r) in pairs {
                let idx = &mut write_pos[c as usize];
                out[*idx] = (c, r);
                *idx += 1;
            }
            out
        };
        Self {
            pairs: sorted,
            starts,
        }
    }

    pub fn chunk_count(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    /// Chunk `k`'s `(chunk, range)` entries (empty past the last chunk).
    pub fn chunk_pairs(&self, k: usize) -> &[(u32, Range<u32>)] {
        match (self.starts.get(k), self.starts.get(k + 1)) {
            (Some(&a), Some(&b)) => &self.pairs[a..b],
            _ => &[],
        }
    }

    /// Zero-allocation iterator over chunk `k`'s slot ranges (empty past the last chunk).
    pub fn chunk(
        &self,
        k: usize,
    ) -> impl DoubleEndedIterator<Item = &Range<u32>> + ExactSizeIterator + '_ {
        self.chunk_pairs(k).iter().map(|(_, r)| r)
    }

    /// `(chunk, range)` slice in record order — zero allocation per frame, directly
    /// passable to `GlyphFieldGpu::record_draws`.
    #[inline]
    pub fn pairs(&self) -> &[(u32, Range<u32>)] {
        &self.pairs
    }

    /// Ranges over every chunk.
    pub fn range_count(&self) -> usize {
        self.pairs.len()
    }

    /// Slots over every range.
    pub fn slot_count(&self) -> u64 {
        self.pairs
            .iter()
            .map(|(_, r)| u64::from(r.end - r.start))
            .sum()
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
    pub params: FieldParams,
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
    // ── glyph field & live trie snapshot ──
    /// The glyph field backing this frame (`GlyphFieldGpu::sync` syncs dirty
    /// slot sub-ranges, item table, and group overrides directly from it).
    pub field: &'a dyn glyph_field::GlyphField,
    /// The live lock-free `TrieSnapshot` (primary font metrics + resolved
    /// codepoints/sequences) the scene was staged against.
    pub trie: &'a std::sync::Arc<glyph_text::TrieSnapshot>,
    // ── for the wgpu half only ──
    pub costs: FrameCosts,
    /// The 112 B frame uniform (`@group(0) @binding(0)`).
    pub uniform: FrameUniform,
}

#[cfg(test)]
mod tests {
    use super::{ChunkRanges, EnvUniform};

    #[test]
    fn env_uniform_is_304_bytes() {
        // Two mat4 (128) + eleven vec4 (176); naga's span for `struct Env`
        // is pinned to the same figure in crates/glyph-engine/tests/wgsl.rs.
        assert_eq!(std::mem::size_of::<EnvUniform>(), 304);
    }

    #[test]
    fn chunk_ranges_keep_record_order_and_zero_alloc_pairs_slice() {
        let pairs = vec![(0, 0..4), (0, 9..12), (2, 1..2)];
        let c = ChunkRanges::from_pairs(&pairs, 3);
        assert_eq!(c.chunk_count(), 3);
        assert_eq!(c.chunk(0).cloned().collect::<Vec<_>>(), vec![0..4, 9..12]);
        assert_eq!(c.chunk(1).len(), 0);
        assert_eq!(c.chunk(2).cloned().collect::<Vec<_>>(), vec![1..2]);
        assert_eq!(c.chunk(7).len(), 0);
        assert_eq!(c.pairs(), pairs.as_slice());
        // Calling pairs() twice returns the exact same slice pointer (zero allocation).
        assert_eq!(c.pairs().as_ptr(), c.pairs().as_ptr());
        assert_eq!((c.range_count(), c.slot_count()), (3, 8));
        assert_eq!(ChunkRanges::from_pairs(&[], 0).chunk_count(), 0);
    }

    #[test]
    fn chunk_ranges_linear_sort_handles_out_of_order_and_zero_copy_from_vec() {
        // Out-of-order input must bucket into chunk-major order preserving within-chunk order.
        let unsorted = vec![(2, 10..20), (0, 1..3), (2, 30..40), (0, 5..8), (1, 0..1)];
        let expected = vec![(0, 1..3), (0, 5..8), (1, 0..1), (2, 10..20), (2, 30..40)];
        let from_slice = ChunkRanges::from_pairs(&unsorted, 3);
        let from_owned = ChunkRanges::from_vec(unsorted, 3);
        assert_eq!(from_slice, from_owned);
        assert_eq!(from_slice.pairs(), expected.as_slice());

        // In-order `from_vec` reuses the exact caller Vec allocation (zero copy).
        let in_order = vec![(0, 0..10), (1, 5..9), (3, 2..6)];
        let orig_ptr = in_order.as_ptr();
        let reused = ChunkRanges::from_vec(in_order, 4);
        assert_eq!(reused.pairs().as_ptr(), orig_ptr);
        assert_eq!(reused.chunk_pairs(2).len(), 0);
        assert_eq!(reused.chunk_pairs(3), &[(3, 2..6)]);
    }

    #[test]
    #[should_panic(expected = "every glyph range names a chunk below 2")]
    fn chunk_ranges_rejects_out_of_bounds_chunk() {
        let _ = ChunkRanges::from_pairs(&[(2, 0..1)], 2);
    }
}
