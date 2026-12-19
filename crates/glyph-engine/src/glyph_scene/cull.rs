//! Stage F — the cull/LOD cluster: the CPU segment cull, the far-LOD
//! backdrop stream (compacted quad list + flat-tint pipeline), and the
//! per-segment record type the staging code fills. Extracted from
//! `glyph_scene.rs` in the 2026-09 code-shape refactor — a pure move;
//! `pub(super)` stands in for the same-module privacy these items had
//! (the scene's render and group-edit paths drive `CullState`'s fields
//! directly). See the crate module header for why the cull is CPU-side.

use glam::{Mat4, Vec3};
use std::cell::Cell;

use glyph_scene_data::{BackdropInst, BlockCull, GroupRow, SegCull};

// The LOD threshold and backdrop gain are settings: `[lod] min_px` and
// `[lod] backdrop_gain` in config/defaults.toml, which carries their
// rationale (the gain's fit against the pre-LOD render, STAGE_F_REPORT.md).

#[cfg(feature = "wgpu")]
/// Stage L (L2): draw phases — re_renderer's DrawPhase borrow (a flat enum
/// partitioning draw order, per-phase work lists, no render graph).
/// Recording iterates phases in declaration order: Backdrop first, Glyphs
/// second — exactly the Stage F order. Stage L (L4) adds Selection: it
/// renders selected glyph quads into a separate MASK target after the glyph
/// field pass — own target ⇒ own pass, so it is not an in-pass arm; the
/// variant marks the phase ordering (Selection renders after Glyphs) and
/// gates the mask pass. (`Overlay` arrives WITH its phase; no dead
/// variants — Stage J rule.)
pub(super) enum Phase {
    /// Far-LOD backdrop quads (one instanced draw over the compacted list).
    Backdrop,
    /// The glyph instances (per-chunk range draws).
    Glyphs,
    /// Stage L (L4): the selection mask (selected segments' glyph quads).
    Selection,
}

/// Stage L (L2): one frame's draw work, partitioned by phase. Built during
/// cull (culled path) or straight from the chunk counts (legacy --no-cull
/// path).
pub(super) struct PhaseDraws {
    /// Backdrop phase: the compacted far-LOD quads.
    pub(super) backdrops: Vec<BackdropInst>,
    /// Glyphs phase: (chunk, chunk-local slot range), CHUNK-major —
    /// ascending chunk, arena-ascending ranges within a chunk — so the
    /// record order (and thus the within-pixel blend order) is identical to
    /// the pre-L2 per-chunk loops.
    pub(super) glyph_ranges: Vec<(u32, std::ops::Range<u32>)>,
}

/// Per-frame, view-derived cull inputs (everything the segment table doesn't
/// provide). Bundled so `cull_segments` stays under the argument-count lint.
pub(super) struct CullView {
    pub(super) planes: [[f32; 4]; 6],
    pub(super) eye: Vec3,
    /// px per world unit at distance 1 (height / 2·tan(fov/2)).
    pub(super) px_scale: f32,
    /// Stage K (K4): the LOD threshold (px/em) is per-frame data (was the
    /// LOD_MIN_PX const read directly) so windowed runs can tune it live;
    /// offscreen always carries the `[lod] show_glyphs_px` setting (see CullState::lod_min_px).
    pub(super) lod_min_px: f32,
    /// Whether to render file background bounding quads behind glyphs when near.
    pub(super) file_backgrounds: bool,
    /// RGBA color for near file background cards.
    pub(super) file_bg_color: [f32; 4],
    /// Where a far-LOD backdrop sits in depth: the segment's FRONT
    /// (`max[2]`, its reading surface) when true, its far z (`min[2]`)
    /// otherwise. The library sets it (`CullState::backdrop_at_front`).
    pub(super) backdrop_at_front: bool,
}

/// Stage F — CPU cull convenience wrapper (allocates fresh scratch per call; tests only).
#[cfg(test)]
pub(super) fn cull_segments(
    segments: &[SegCull],
    hidden: &[bool],
    em_scale: &[f32],
    view: &CullView,
    chunk_cap: u32,
    chunk_count: u32,
) -> PhaseDraws {
    let mut scratch = CullScratch::default();
    cull_segments_with_scratch(
        segments,
        hidden,
        em_scale,
        view,
        chunk_cap,
        chunk_count,
        &mut scratch,
    )
}

/// Stage F — CPU cull: frustum + LOD over the segment table, reusing per-chunk
/// draw scratch allocations across frames. Returns the frame's draw work as
/// phase lists (Stage L, L2): the Backdrop phase's compacted quad list and the
/// Glyphs phase's (chunk, chunk-local range) list — chunk-major, arena-ascending
/// within a chunk, so blending matches the legacy full draws exactly. Stage G:
/// `hidden` (parallel to `segments`, empty = nothing hidden) skips user-hidden
/// groups entirely — no glyph draws AND no backdrop.
pub(super) fn cull_segments_with_scratch(
    segments: &[SegCull],
    hidden: &[bool],
    em_scale: &[f32],
    view: &CullView,
    chunk_cap: u32,
    chunk_count: u32,
    scratch: &mut CullScratch,
) -> PhaseDraws {
    let mut acc = CullAcc::with_scratch(scratch, chunk_cap, chunk_count);
    for (si, seg) in segments.iter().enumerate() {
        if hidden.get(si).copied().unwrap_or(false) {
            continue;
        }
        let em = em_scale.get(si).copied().unwrap_or(1.0);
        acc.segment(
            view,
            seg.min,
            seg.max,
            seg.tint,
            seg.slot_base,
            seg.slot_count,
            Blocks::World(&seg.blocks),
            em,
        );
    }
    acc.finish()
}

/// A segment's sub-file blocks as the cull tests them: world boxes as
/// stored, or LOCAL boxes carried through a group's offset and per-axis
/// scale on the spot — `sync_segment`'s arithmetic, term for term, so a
/// block computed here has the bits a synced one would (the library's tree
/// cull computes moved files' blocks only when a segment straddles the
/// frustum, instead of re-syncing every block of every moved file).
pub(super) enum Blocks<'a> {
    World(&'a [BlockCull]),
    Local {
        blocks: &'a [BlockCull],
        offset: [f32; 3],
        scale: [f32; 3],
    },
}

impl Blocks<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Blocks::World(b) => b.is_empty(),
            Blocks::Local { blocks, .. } => blocks.is_empty(),
        }
    }

    fn for_each(&self, mut f: impl FnMut(&BlockCull)) {
        match self {
            Blocks::World(bs) => bs.iter().for_each(f),
            Blocks::Local {
                blocks,
                offset: o,
                scale: s,
            } => {
                for lb in *blocks {
                    f(&BlockCull {
                        min: [
                            lb.min[0] * s[0] + o[0],
                            lb.min[1] * s[1] + o[1],
                            lb.min[2] * s[2] + o[2],
                        ],
                        max: [
                            lb.max[0] * s[0] + o[0],
                            lb.max[1] * s[1] + o[1],
                            lb.max[2] * s[2] + o[2],
                        ],
                        slot_base: lb.slot_base,
                        slot_count: lb.slot_count,
                    })
                }
            }
        }
    }
}

/// Reusable per-chunk draw buffers owned by [`CullState`] so per-frame culling
/// performs zero per-chunk heap allocations across steady-state frames.
#[derive(Default)]
pub(super) struct CullScratch {
    draws: Vec<Vec<std::ops::Range<u32>>>,
    last_backdrops_len: usize,
}

/// One frame's cull output under construction: segments go in ascending
/// segment order (the order the glyph ranges and backdrops are recorded in,
/// which is the blend order), `finish` flattens it into the phase lists.
pub(super) struct CullAcc<'a> {
    scratch: &'a mut CullScratch,
    backdrops: Vec<BackdropInst>,
    chunk_cap: u32,
    chunk_count: u32,
}

impl<'a> CullAcc<'a> {
    pub(super) fn with_scratch(
        scratch: &'a mut CullScratch,
        chunk_cap: u32,
        chunk_count: u32,
    ) -> Self {
        let count = chunk_count as usize;
        if scratch.draws.len() < count {
            scratch.draws.resize_with(count, Vec::new);
        }
        for ranges in &mut scratch.draws[..count] {
            ranges.clear();
        }
        let backdrops = Vec::with_capacity(scratch.last_backdrops_len);
        Self {
            scratch,
            backdrops,
            chunk_cap,
            chunk_count,
        }
    }

    /// Frustum + LOD for one (non-hidden) segment: its world box, backdrop
    /// tint, slot range, blocks and em scale (`CullState::em_scale`).
    #[expect(
        clippy::too_many_arguments,
        reason = "the segment's fields, unbundled so a computed box needs no SegCull"
    )]
    pub(super) fn segment(
        &mut self,
        view: &CullView,
        seg_min: [f32; 3],
        seg_max: [f32; 3],
        tint: [f32; 4],
        slot_base: u32,
        slot_count: u32,
        blocks: Blocks<'_>,
        em: f32,
    ) {
        let CullView {
            planes,
            eye,
            px_scale,
            lod_min_px,
            file_backgrounds,
            file_bg_color,
            backdrop_at_front,
        } = *view;
        let (chunk_cap, chunk_count) = (self.chunk_cap, self.chunk_count);
        // Frustum: positive-vertex test per plane, over the segment's real AABB.
        // Also tracks whether the entire file is fully inside the frustum volume.
        let mut visible = true;
        let mut fully_inside = true;
        for pl in planes {
            let px = if pl[0] >= 0.0 { seg_max[0] } else { seg_min[0] };
            let py = if pl[1] >= 0.0 { seg_max[1] } else { seg_min[1] };
            let pz = if pl[2] >= 0.0 { seg_max[2] } else { seg_min[2] };
            if pl[0] * px + pl[1] * py + pl[2] * pz + pl[3] < 0.0 {
                visible = false;
                break;
            }
            if fully_inside {
                let nx = if pl[0] >= 0.0 { seg_min[0] } else { seg_max[0] };
                let ny = if pl[1] >= 0.0 { seg_min[1] } else { seg_max[1] };
                let nz = if pl[2] >= 0.0 { seg_min[2] } else { seg_max[2] };
                if pl[0] * nx + pl[1] * ny + pl[2] * nz + pl[3] < 0.0 {
                    fully_inside = false;
                }
            }
        }
        if !visible {
            return;
        }
        // LOD: em-cell pixel height at the AABB's nearest point to the eye
        // (conservative — a segment only drops to backdrop when even its
        // CLOSEST glyphs are subpixel).
        let nx = eye.x.clamp(seg_min[0], seg_max[0]);
        let ny = eye.y.clamp(seg_min[1], seg_max[1]);
        // Clamped into the segment, like x and y. Clamping into the old ±1 slab
        // computed the distance to a place the segment is not, understating it
        // whenever the content had depth — so far content measured near, and
        // was drawn at full detail instead of collapsing to a backdrop.
        let nz = eye.z.clamp(seg_min[2], seg_max[2]);
        let dist = ((eye.x - nx).powi(2) + (eye.y - ny).powi(2) + (eye.z - nz).powi(2))
            .sqrt()
            .max(0.001);
        // At scale 1 (every group no verb or layout scaled) this is the
        // unscaled `px_scale / dist` bit for bit.
        let glyph_px = px_scale * em / dist;
        if glyph_px < lod_min_px {
            if slot_count > 0 {
                // Backdrops are flat quads anchored at the file space's
                // far-Z reading surface (seg.min[2]) — except in the library,
                // where every page has a face just behind the content's FRONT
                // that writes depth: a backdrop at the far z of a file with a
                // wrap staircase sat behind its own face, and the page read
                // BLANK until a pick drew its glyphs into the selection mask
                // (2026-10-10, observed on the kernel tree).
                let z = if backdrop_at_front {
                    seg_max[2]
                } else {
                    seg_min[2]
                };
                self.backdrops.push(BackdropInst {
                    min: [seg_min[0], seg_min[1]],
                    max: [seg_max[0], seg_max[1]],
                    rgba: tint,
                    depth: [z, 0.0, 0.0, 0.0],
                });
            }
            return;
        }
        // Near reading mode: if file_backgrounds is enabled, push a background quad
        // behind the glyphs anchored slightly behind far-Z to avoid Z-fighting.
        if file_backgrounds && slot_count > 0 {
            self.backdrops.push(BackdropInst {
                min: [seg_min[0], seg_min[1]],
                max: [seg_max[0], seg_max[1]],
                rgba: file_bg_color,
                depth: [seg_min[2] - 0.02, 0.0, 0.0, 0.0],
            });
        }
        // Glyph stream: if the file has sub-blocks and crosses the frustum boundary,
        // perform hierarchical block culling; otherwise add the entire file's slot range.
        if !blocks.is_empty() && !fully_inside {
            let draws = &mut self.scratch.draws[..chunk_count as usize];
            blocks.for_each(|block| {
                let mut block_visible = true;
                for pl in planes {
                    let px = if pl[0] >= 0.0 {
                        block.max[0]
                    } else {
                        block.min[0]
                    };
                    let py = if pl[1] >= 0.0 {
                        block.max[1]
                    } else {
                        block.min[1]
                    };
                    let pz = if pl[2] >= 0.0 {
                        block.max[2]
                    } else {
                        block.min[2]
                    };
                    if pl[0] * px + pl[1] * py + pl[2] * pz + pl[3] < 0.0 {
                        block_visible = false;
                        break;
                    }
                }
                if block_visible && block.slot_count > 0 {
                    add_slot_range(
                        draws,
                        block.slot_base,
                        block.slot_base + block.slot_count,
                        chunk_cap,
                        chunk_count,
                    );
                }
            });
        } else if slot_count > 0 {
            add_slot_range(
                &mut self.scratch.draws[..chunk_count as usize],
                slot_base,
                slot_base + slot_count,
                chunk_cap,
                chunk_count,
            );
        }
    }

    pub(super) fn finish(self) -> PhaseDraws {
        // Stage L (L2): flatten chunk-major into the Glyphs phase list — the
        // per-chunk vectors are already segment/arena-ascending, so the flat
        // list's record order matches the pre-L2 loops exactly. Draining keeps
        // every per-chunk Vec capacity warm for the next frame.
        let count = self.chunk_count as usize;
        let total_ranges: usize = self.scratch.draws[..count].iter().map(Vec::len).sum();
        let mut glyph_ranges = Vec::with_capacity(total_ranges);
        for (c, rs) in self.scratch.draws[..count].iter_mut().enumerate() {
            for r in rs.drain(..) {
                glyph_ranges.push((c as u32, r));
            }
        }
        self.scratch.last_backdrops_len = self.backdrops.len();
        PhaseDraws {
            backdrops: self.backdrops,
            glyph_ranges,
        }
    }
}

#[inline]
fn add_slot_range(
    draws: &mut [Vec<std::ops::Range<u32>>],
    slot_base: u32,
    slot_end: u32,
    chunk_cap: u32,
    chunk_count: u32,
) {
    if slot_end <= slot_base || chunk_cap == 0 || chunk_count == 0 {
        return;
    }
    let first_chunk = slot_base / chunk_cap;
    if first_chunk >= chunk_count {
        return;
    }
    let last_chunk = ((slot_end - 1) / chunk_cap).min(chunk_count - 1);
    let cap_u64 = u64::from(chunk_cap);
    let base_u64 = u64::from(slot_base);
    let end_u64 = u64::from(slot_end);
    for c in first_chunk..=last_chunk {
        let c_lo = u64::from(c) * cap_u64;
        let lo = (base_u64.max(c_lo) - c_lo) as u32;
        let hi = (end_u64.min(c_lo + cap_u64) - c_lo) as u32;
        debug_assert!(hi > lo);
        let range = lo..hi;
        let chunk_draws = &mut draws[c as usize];
        if let Some(last) = chunk_draws.last_mut() {
            if last.end == range.start {
                last.end = range.end;
            } else {
                chunk_draws.push(range);
            }
        } else {
            chunk_draws.push(range);
        }
    }
}

/// Extract the 6 frustum planes from a view-proj matrix (Gribb-Hartmann;
/// wgpu clip space has z ∈ `[0,w]`, so the near plane is row2, not row3+row2).
/// glam's to_cols_array is column-major: row r = `(m[r], m[4+r], m[8+r], m[12+r])`.
pub(super) fn frustum_planes(vp: &Mat4) -> [[f32; 4]; 6] {
    let m = vp.to_cols_array();
    let row = |r: usize| [m[r], m[4 + r], m[8 + r], m[12 + r]];
    let (r0, r1, r2, r3) = (row(0), row(1), row(2), row(3));
    let add = |a: [f32; 4], b: [f32; 4]| [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]];
    let sub = |a: [f32; 4], b: [f32; 4]| [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]];
    let mut planes = [
        add(r3, r0), // left
        sub(r3, r0), // right
        add(r3, r1), // bottom
        sub(r3, r1), // top
        r2,          // near (z ≥ 0)
        sub(r3, r2), // far
    ];
    for p in &mut planes {
        let len = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt().max(1e-12);
        for c in p.iter_mut() {
            *c /= len;
        }
    }
    planes
}

/// Stage F — the cull/LOD subsystem. The per-frame segment cull itself runs
/// on the CPU (`cull_segments`, ~1.3k AABB tests ≈ microseconds — see the
/// module header for why the GPU-indirect design was abandoned); what remains
/// here is the far-LOD BACKDROP stream: a CPU-compacted quad list uploaded
/// per frame plus the flat-tint pipeline drawing it.
pub(super) struct CullState {
    /// CPU copy of the segment table (the per-frame cull input).
    pub(super) segments: Vec<SegCull>,
    /// Stage G: per-segment LOCAL (pre-TRS) AABBs + the as-staged backdrop
    /// tints + hidden flags — group edits re-sync `segments` from these
    /// (`GlyphScene::sync_segment`).
    pub(super) local_min: Vec<[f32; 3]>,
    pub(super) local_max: Vec<[f32; 3]>,
    pub(super) local_blocks: Vec<Vec<BlockCull>>,
    /// Each segment's group y scale: an em on screen is `px_scale × scale /
    /// distance`. 1 for every group no verb has scaled; the library's fit
    /// scale lives here (2026-10-10 — before it, the LOD assumed an em of
    /// one world unit whatever the group's scale, so an upscaled file
    /// collapsed to its backdrop early and a shrunk one drew subpixel glyphs).
    pub(super) em_scale: Vec<f32>,
    pub(super) base_tint: Vec<[f32; 4]>,
    /// Group color rgb at staging time — tint edits scale the backdrop by
    /// pow(new)/pow(orig) so an untouched segment keeps its Stage F tint.
    pub(super) orig_group_rgb: Vec<[f32; 3]>,
    pub(super) hidden: Vec<bool>,
    /// Stage K (K4): the live "Show glyphs" threshold (px per text row), seeded
    /// from the `[lod] show_glyphs_px` setting (the panel's name for it since
    /// C26). Cell because render(&self) is immutable (the `viewport: Cell`
    /// precedent). The ONLY write site is the UI-controls application in
    /// render(), which runs solely when a windowed probe is installed —
    /// offscreen never writes it, so offscreen culls with the const.
    pub(super) lod_min_px: Cell<f32>,
    pub(super) file_backgrounds: Cell<bool>,
    pub(super) file_bg_color: Cell<[f32; 4]>,
    /// Far-LOD backdrops at each segment's front, not its far z: true for a
    /// library load, whose page faces sit between the two (see
    /// `cull_segments`). False everywhere else, so every other layout's
    /// backdrops are where they were.
    pub(super) backdrop_at_front: bool,
    /// A library load's top-down cull over the transform tree (2026-10-10,
    /// `tree_cull.rs`): moves cost no per-file box writes. None for every
    /// other scene, which culls flat.
    pub(super) tree: Option<std::cell::RefCell<super::tree_cull::TreeCull>>,
    /// Reusable per-chunk cull scratch buffers (zero per-chunk heap allocs across frames).
    pub(super) scratch: std::cell::RefCell<CullScratch>,
}

#[cfg(feature = "wgpu")]
/// The far-LOD backdrop pass on a wgpu device (2026-10-31: split from
/// [`CullState`], whose CPU cull fills `FrameData::backdrops`): the
/// instance buffer the frame's survivors are written into, and its draw.
pub(super) struct BackdropGpu {
    /// seg_count × 2 (at least 64) × 48 B: the per-frame backdrop list.
    pub(super) insts_buf: wgpu::Buffer,
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(super) bind_group: wgpu::BindGroup,
    /// Exact bytes currently resident in `insts_buf` so stationary frames upload 0 B.
    uploaded_bytes: std::cell::RefCell<Vec<u8>>,
    /// Bytes written to `insts_buf` during the most recent frame (`0` on stationary frames).
    last_upload_bytes: Cell<u64>,
}

impl CullState {
    pub(super) fn new(
        segments: &[SegCull],
        groups: &[GroupRow],
        segment_group_rows: &[Option<u32>],
    ) -> Self {
        // Stage G: derive the local (pre-TRS) segment AABBs: local = (world −
        // group offset) / group scale. Every group but a library file's is
        // at scale 1 at staging, where this is the old `world − offset` bit
        // for bit; the library stages its fit scale in the group (2026-10-10).
        // A segment's group is the row its views draw with (the view
        // registry's answer, `segment_group_rows`; until 2026-10-11 it was
        // read as row i for segment i); a segment with none — a cover
        // segment over several groups, one no view uses — is world space.
        let mut local_min = Vec::with_capacity(segments.len());
        let mut local_max = Vec::with_capacity(segments.len());
        let mut local_blocks = Vec::with_capacity(segments.len());
        let mut base_tint = Vec::with_capacity(segments.len());
        let mut orig_group_rgb = Vec::with_capacity(segments.len());
        let mut em_scale = Vec::with_capacity(segments.len());
        for (i, seg) in segments.iter().enumerate() {
            let group = segment_group_rows
                .get(i)
                .copied()
                .flatten()
                .and_then(|g| groups.get(g as usize));
            let off = group
                .map(|g| [g.cols[0][0], g.cols[0][1], g.cols[0][2]])
                .unwrap_or([0.0, 0.0, 0.0]);
            let sc = group
                .map(|g| [g.cols[3][0], g.cols[3][1], g.cols[3][2]])
                .filter(|s| s.iter().all(|&c| c > 0.0))
                .unwrap_or([1.0, 1.0, 1.0]);
            em_scale.push(sc[1]);
            local_min.push([
                (seg.min[0] - off[0]) / sc[0],
                (seg.min[1] - off[1]) / sc[1],
                (seg.min[2] - off[2]) / sc[2],
            ]);
            local_max.push([
                (seg.max[0] - off[0]) / sc[0],
                (seg.max[1] - off[1]) / sc[1],
                (seg.max[2] - off[2]) / sc[2],
            ]);
            let mut lblks = Vec::with_capacity(seg.blocks.len());
            for b in &seg.blocks {
                lblks.push(BlockCull {
                    min: [
                        (b.min[0] - off[0]) / sc[0],
                        (b.min[1] - off[1]) / sc[1],
                        (b.min[2] - off[2]) / sc[2],
                    ],
                    max: [
                        (b.max[0] - off[0]) / sc[0],
                        (b.max[1] - off[1]) / sc[1],
                        (b.max[2] - off[2]) / sc[2],
                    ],
                    slot_base: b.slot_base,
                    slot_count: b.slot_count,
                });
            }
            local_blocks.push(lblks);
            base_tint.push(seg.tint);
            orig_group_rgb.push(
                group
                    .map(|g| [g.cols[2][0], g.cols[2][1], g.cols[2][2]])
                    .unwrap_or([1.0, 1.0, 1.0]),
            );
        }

        Self {
            segments: segments.to_vec(),
            local_min,
            local_max,
            local_blocks,
            em_scale,
            base_tint,
            orig_group_rgb,
            hidden: vec![false; segments.len()],
            lod_min_px: Cell::new(glyph_config::settings().lod.show_glyphs_px),
            file_backgrounds: Cell::new(false),
            file_bg_color: Cell::new(glyph_config::settings().glyph_scene.file_bg_color),
            backdrop_at_front: false,
            tree: None,
            scratch: std::cell::RefCell::new(CullScratch::default()),
        }
    }
}

#[cfg(feature = "wgpu")]
impl BackdropGpu {
    pub(super) fn new(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: wgpu::TextureFormat,
        camera_buf: &wgpu::Buffer,
        seg_count: u32,
        cache: &super::pipelines::ScenePipelineCache,
    ) -> Self {
        let backdrop_stride = std::mem::size_of::<BackdropInst>() as u64;
        let max_backdrops = (seg_count * 2).max(64) as u64;
        let backdrop_insts_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("backdrop instances"),
            size: max_backdrops * backdrop_stride,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        log::info!(
            "cull: {} segments (CPU frustum+LOD) | backdrop buffer {} B (KB-scale, no instance-sized buffers added)",
            seg_count,
            seg_count as u64 * backdrop_stride,
        );

        let (backdrop_bgl, backdrop_pipeline) =
            cache.backdrop_pipeline(device, color_format, depth_format);
        let backdrop_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("backdrop bg"),
            layout: &backdrop_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: camera_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: backdrop_insts_buf.as_entire_binding(),
                },
            ],
        });

        Self {
            insts_buf: backdrop_insts_buf,
            pipeline: backdrop_pipeline,
            bind_group: backdrop_bind_group,
            uploaded_bytes: std::cell::RefCell::new(Vec::new()),
            last_upload_bytes: Cell::new(0),
        }
    }

    /// Upload `backdrops` into `insts_buf` only when the payload differs from what is
    /// already resident on the GPU, avoiding redundant per-frame PCIe writes on stationary views.
    pub(super) fn upload(&self, queue: &wgpu::Queue, backdrops: &[BackdropInst]) {
        if backdrops.is_empty() {
            self.last_upload_bytes.set(0);
            return;
        }
        let max_cap = (self.insts_buf.size() / std::mem::size_of::<BackdropInst>() as u64) as usize;
        let n = backdrops.len().min(max_cap);
        let bytes: &[u8] = bytemuck::cast_slice(&backdrops[..n]);
        let mut uploaded = self.uploaded_bytes.borrow_mut();
        if uploaded.as_slice() == bytes {
            self.last_upload_bytes.set(0);
            return;
        }
        queue.write_buffer(&self.insts_buf, 0, bytes);
        uploaded.clear();
        uploaded.extend_from_slice(bytes);
        self.last_upload_bytes.set(bytes.len() as u64);
    }

    /// Bytes uploaded to `insts_buf` on the most recent frame (`0` when clean/stationary).
    #[inline]
    pub(super) fn last_upload_bytes(&self) -> u64 {
        self.last_upload_bytes.get()
    }
}

#[cfg(test)]
mod cull_depth_tests {
    use super::*;

    #[test]
    fn reversed_z_math() {
        let fov = 60f32.to_radians();
        let aspect = 1.6f32;
        let near = 0.05f32;
        let far = 1000.0f32;

        let p_rev = glam::camera::rh::proj::directx::perspective(fov, aspect, far, near);
        let v_near = p_rev.project_point3(Vec3::new(0.0, 0.0, -near));
        let v_far = p_rev.project_point3(Vec3::new(0.0, 0.0, -far));
        assert!(
            (v_near.z - 1.0).abs() < 1e-4,
            "near z must be 1.0, got {}",
            v_near.z
        );
        assert!(
            (v_far.z - 0.0).abs() < 1e-4,
            "far z must be 0.0, got {}",
            v_far.z
        );

        // Frustum planes check: a point at z = -500 (inside frustum)
        let planes = frustum_planes(&p_rev);
        let pt_inside = Vec3::new(0.0, 0.0, -500.0);
        for (i, pl) in planes.iter().enumerate() {
            let dist = pl[0] * pt_inside.x + pl[1] * pt_inside.y + pl[2] * pt_inside.z + pl[3];
            assert!(
                dist >= 0.0,
                "plane {} should contain pt_inside, dist = {}",
                i,
                dist
            );
        }

        // A point behind the camera (z = +10) must be culled
        let pt_behind = Vec3::new(0.0, 0.0, 10.0);
        let culled_behind = planes.iter().any(|pl| {
            pl[0] * pt_behind.x + pl[1] * pt_behind.y + pl[2] * pt_behind.z + pl[3] < 0.0
        });
        assert!(culled_behind, "point behind camera must be culled");

        // A point beyond far plane (z = -2000) must be culled
        let pt_beyond_far = Vec3::new(0.0, 0.0, -2000.0);
        let culled_far = planes.iter().any(|pl| {
            pl[0] * pt_beyond_far.x + pl[1] * pt_beyond_far.y + pl[2] * pt_beyond_far.z + pl[3]
                < 0.0
        });
        assert!(culled_far, "point beyond far plane must be culled");
    }

    /// A segment somewhere in space, with the tint the cull path never reads.
    fn seg(min: [f32; 3], max: [f32; 3]) -> SegCull {
        SegCull {
            min,
            max,
            slot_base: 0,
            slot_count: 16,
            tint: [0.0; 4],
            blocks: Vec::new(),
        }
    }

    /// A frustum that keeps everything except what is behind the near plane,
    /// which here is a plane at z = -10 facing +z. Every other plane is placed
    /// far enough away to be irrelevant, so a cull decision is attributable to
    /// depth alone.
    fn view_clipping_behind_z(near_z: f32, eye: Vec3, lod_min_px: f32) -> CullView {
        let far = |a: f32, b: f32, c: f32, d: f32| [a, b, c, d];
        CullView {
            planes: [
                far(1.0, 0.0, 0.0, 1.0e6),
                far(-1.0, 0.0, 0.0, 1.0e6),
                far(0.0, 1.0, 0.0, 1.0e6),
                far(0.0, -1.0, 0.0, 1.0e6),
                // keep z >= near_z
                [0.0, 0.0, 1.0, -near_z],
                far(0.0, 0.0, -1.0, 1.0e6),
            ],
            eye,
            px_scale: 1000.0,
            lod_min_px,
            file_backgrounds: false,
            file_bg_color: [0.10, 0.10, 0.13, 0.85],
            backdrop_at_front: false,
        }
    }

    fn drew_glyphs(d: &PhaseDraws) -> bool {
        d.glyph_ranges.iter().any(|(_, r)| !r.is_empty())
    }

    /// A segment BEHIND the near plane must be culled.
    ///
    /// The old arithmetic tested every segment as though it spanned z ∈ [-1, 1]
    /// regardless of where it was, so a segment at z = -50 was judged at z ≈ 0 —
    /// comfortably inside — and drawn. True while everything lived in the z=0
    /// plane; false since WrapBack started spending wraps in depth.
    #[test]
    fn a_segment_behind_the_near_plane_is_culled() {
        let s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -49.0]);
        let v = view_clipping_behind_z(-10.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert!(
            !drew_glyphs(&d),
            "a segment at z=-50, behind a near plane at z=-10, was drawn: the \
             frustum test is ignoring the segment's depth"
        );
    }

    /// ...and one in front of it must survive, so the test above cannot pass by
    /// culling everything.
    #[test]
    fn a_segment_in_front_of_the_near_plane_survives() {
        let s = seg([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]);
        let v = view_clipping_behind_z(-10.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert!(drew_glyphs(&d), "a segment inside the frustum was culled");
    }

    /// LOD distance must include depth.
    ///
    /// `nz` was `eye.z.clamp(-1.0, 1.0)`, so the nearest point of a segment 50
    /// units away in z was computed as if it were adjacent: the distance came
    /// out ~0 instead of ~50, the glyphs measured far larger than a pixel, and
    /// a segment that should have collapsed to a backdrop quad was drawn in
    /// full. The error is in the expensive direction — it draws what it should
    /// have skipped.
    #[test]
    fn lod_distance_accounts_for_depth() {
        let s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -49.0]);
        // px_scale/dist at dist≈50 is 20 px/em; ask for 100 so it must drop.
        let v = view_clipping_behind_z(-1.0e6, Vec3::new(0.0, 0.0, 0.0), 100.0);
        let d = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert!(
            !drew_glyphs(&d) && !d.backdrops.is_empty(),
            "a segment 50 units away in z was drawn at full detail: the LOD \
             distance is ignoring depth"
        );
    }

    /// The LOD reads the group's scale (2026-10-10, the library's fit scale):
    /// an em is `scale` world units, so the same segment at the same distance
    /// is glyphs when its group is scaled up and a backdrop when it is not.
    /// Before, the cull assumed an em of one world unit for every group, so a
    /// contain-fit page enlarged 4x collapsed to its backdrop while its text
    /// was still readable (and a shrunk one drew subpixel glyphs).
    #[test]
    fn lod_reads_the_group_scale() {
        let s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -49.0]);
        // ~20 px/em at dist ≈ 50; threshold 40: a 1x em drops, a 4x em draws.
        let v = view_clipping_behind_z(-1.0e6, Vec3::new(0.0, 0.0, 0.0), 40.0);
        let unscaled = cull_segments(std::slice::from_ref(&s), &[false], &[1.0], &v, 1024, 1);
        assert!(!drew_glyphs(&unscaled) && !unscaled.backdrops.is_empty());
        let scaled = cull_segments(std::slice::from_ref(&s), &[false], &[4.0], &v, 1024, 1);
        assert!(
            drew_glyphs(&scaled),
            "an em 4x larger on screen was judged at 1x: the LOD ignores the group scale"
        );
        // Absent (an empty slice, every caller before the library) is 1.
        let absent = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert_eq!(drew_glyphs(&absent), drew_glyphs(&unscaled));
    }

    #[test]
    fn backdrop_quad_anchors_to_far_z() {
        assert_eq!(std::mem::size_of::<BackdropInst>(), 48);
        let s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -40.0]);
        let v = view_clipping_behind_z(-1.0e6, Vec3::new(0.0, 0.0, 0.0), 100.0);
        let d = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert_eq!(d.backdrops.len(), 1);
        assert_eq!(
            d.backdrops[0].depth[0], -50.0,
            "backdrop must anchor to seg.min[2] far-z reading surface"
        );
    }

    /// In the library the backdrop sits on the content's FRONT: the page
    /// face lies just behind it and writes depth, so a backdrop at the far
    /// z of a deep file (a wrap staircase) was hidden behind its own face —
    /// the page read blank at LOD distance until a pick highlighted it
    /// (2026-10-10, measured on g-pick-repo's wide.txt: 424 units deep).
    #[test]
    fn library_backdrop_anchors_to_the_front() {
        let s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -40.0]);
        let mut v = view_clipping_behind_z(-1.0e6, Vec3::new(0.0, 0.0, 0.0), 100.0);
        v.backdrop_at_front = true;
        let d = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert_eq!(d.backdrops.len(), 1);
        assert_eq!(
            d.backdrops[0].depth[0], -40.0,
            "a library backdrop must sit on the segment's front (seg.max[2])"
        );
    }

    #[test]
    fn file_background_emits_in_near_reading_mode() {
        let s = seg([-1.0, -1.0, -5.0], [1.0, 1.0, -4.0]);
        let mut v = view_clipping_behind_z(-10.0, Vec3::new(0.0, 0.0, 0.0), 0.0);
        v.file_backgrounds = true;
        v.file_bg_color = [0.2, 0.3, 0.4, 0.5];

        let d = cull_segments(std::slice::from_ref(&s), &[false], &[], &v, 1024, 1);
        assert!(drew_glyphs(&d), "glyphs must be drawn in near mode");
        assert_eq!(
            d.backdrops.len(),
            1,
            "background quad must be emitted behind glyphs"
        );
        assert_eq!(d.backdrops[0].rgba, [0.2, 0.3, 0.4, 0.5]);
        assert_eq!(d.backdrops[0].depth[0], -5.0 - 0.02);

        // When disabled, no backdrop is emitted in near mode
        v.file_backgrounds = false;
        let d2 = cull_segments(&[s], &[false], &[], &v, 1024, 1);
        assert!(drew_glyphs(&d2));
        assert!(d2.backdrops.is_empty());
    }

    #[test]
    fn contiguous_segments_coalesce_into_single_draw_range() {
        let mut s1 = seg([-1.0, -1.0, -5.0], [1.0, 1.0, -4.0]);
        s1.slot_base = 0;
        s1.slot_count = 100;

        let mut s2 = seg([2.0, -1.0, -5.0], [4.0, 1.0, -4.0]);
        s2.slot_base = 100;
        s2.slot_count = 150;

        let v = view_clipping_behind_z(-10.0, Vec3::new(0.0, 0.0, 0.0), 0.0);
        let d = cull_segments(&[s1.clone(), s2], &[false, false], &[], &v, 1024, 1);
        assert_eq!(d.glyph_ranges.len(), 1, "contiguous segments must coalesce");
        assert_eq!(d.glyph_ranges[0], (0, 0..250));

        // Non-contiguous segments with a gap must NOT coalesce
        let mut s3 = seg([5.0, -1.0, -5.0], [7.0, 1.0, -4.0]);
        s3.slot_base = 300;
        s3.slot_count = 50;
        let d2 = cull_segments(&[s1, s3], &[false, false], &[], &v, 1024, 1);
        assert_eq!(
            d2.glyph_ranges.len(),
            2,
            "gapped segments must remain separate"
        );
        assert_eq!(d2.glyph_ranges[0], (0, 0..100));
        assert_eq!(d2.glyph_ranges[1], (0, 300..350));
    }

    #[test]
    fn hierarchical_sub_blocks_culled_when_offscreen() {
        // File spans z ∈ [-20, 0]. Near plane is at z = -5.
        // Block 0: z ∈ [-20, -10] (behind near plane, must be culled)
        // Block 1: z ∈ [-4, 0] (in front of near plane, must survive)
        let mut s = seg([-1.0, -1.0, -20.0], [1.0, 1.0, 0.0]);
        s.slot_base = 0;
        s.slot_count = 1000;
        s.blocks = vec![
            BlockCull {
                min: [-1.0, -1.0, -20.0],
                max: [1.0, 1.0, -10.0],
                slot_base: 0,
                slot_count: 500,
            },
            BlockCull {
                min: [-1.0, -1.0, -4.0],
                max: [1.0, 1.0, 0.0],
                slot_base: 500,
                slot_count: 500,
            },
        ];

        let v = view_clipping_behind_z(-5.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 2048, 1);
        // Only block 1 (slots 500..1000) must be drawn
        assert_eq!(d.glyph_ranges.len(), 1);
        assert_eq!(d.glyph_ranges[0], (0, 500..1000));
    }

    #[test]
    fn hierarchical_sub_blocks_coalesce_when_contiguous() {
        // File crosses frustum boundary: Block 0 is culled, Blocks 1 and 2 survive.
        // Blocks 1 and 2 are contiguous (500..1000 and 1000..1500), so they coalesce into 500..1500.
        let mut s = seg([-1.0, -1.0, -30.0], [1.0, 1.0, 0.0]);
        s.slot_base = 0;
        s.slot_count = 1500;
        s.blocks = vec![
            BlockCull {
                min: [-1.0, -1.0, -30.0],
                max: [1.0, 1.0, -15.0],
                slot_base: 0,
                slot_count: 500,
            },
            BlockCull {
                min: [-1.0, -1.0, -4.0],
                max: [1.0, 1.0, -2.0],
                slot_base: 500,
                slot_count: 500,
            },
            BlockCull {
                min: [-1.0, -1.0, -2.0],
                max: [1.0, 1.0, 0.0],
                slot_base: 1000,
                slot_count: 500,
            },
        ];

        let v = view_clipping_behind_z(-5.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 2048, 1);
        assert_eq!(d.glyph_ranges.len(), 1);
        assert_eq!(d.glyph_ranges[0], (0, 500..1500));
    }

    #[test]
    fn hierarchical_file_fully_inside_accepts_all_slots() {
        // File is completely inside frustum, so even with sub-blocks, all slots are accepted in one range.
        let mut s = seg([-1.0, -1.0, -2.0], [1.0, 1.0, 0.0]);
        s.slot_base = 0;
        s.slot_count = 1000;
        s.blocks = vec![
            BlockCull {
                min: [-1.0, -1.0, -2.0],
                max: [1.0, 1.0, -1.0],
                slot_base: 0,
                slot_count: 500,
            },
            BlockCull {
                min: [-1.0, -1.0, -1.0],
                max: [1.0, 1.0, 0.0],
                slot_base: 500,
                slot_count: 500,
            },
        ];

        let v = view_clipping_behind_z(-5.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 2048, 1);
        assert_eq!(d.glyph_ranges.len(), 1);
        assert_eq!(d.glyph_ranges[0], (0, 0..1000));
    }

    #[test]
    fn hierarchical_file_outside_discards_all_blocks() {
        // Entire file is behind near plane: all blocks are discarded without checking them individually.
        let mut s = seg([-1.0, -1.0, -50.0], [1.0, 1.0, -20.0]);
        s.slot_base = 0;
        s.slot_count = 1000;
        s.blocks = vec![
            BlockCull {
                min: [-1.0, -1.0, -50.0],
                max: [1.0, 1.0, -35.0],
                slot_base: 0,
                slot_count: 500,
            },
            BlockCull {
                min: [-1.0, -1.0, -35.0],
                max: [1.0, 1.0, -20.0],
                slot_base: 500,
                slot_count: 500,
            },
        ];

        let v = view_clipping_behind_z(-5.0, Vec3::new(0.0, 0.0, 5.0), 0.0);
        let d = cull_segments(&[s], &[false], &[], &v, 2048, 1);
        assert!(!drew_glyphs(&d));
    }

    #[test]
    fn add_slot_range_matches_naive_chunk_scan_across_edge_cases() {
        fn naive_add_slot_range(
            draws: &mut [Vec<std::ops::Range<u32>>],
            slot_base: u32,
            slot_end: u32,
            chunk_cap: u32,
            chunk_count: u32,
        ) {
            for c in 0..chunk_count {
                let c_lo = c * chunk_cap;
                let lo = slot_base.max(c_lo);
                let hi = slot_end.min(c_lo + chunk_cap);
                if hi > lo {
                    let range = (lo - c_lo)..(hi - c_lo);
                    let chunk_draws = &mut draws[c as usize];
                    if let Some(last) = chunk_draws.last_mut() {
                        if last.end == range.start {
                            last.end = range.end;
                        } else {
                            chunk_draws.push(range);
                        }
                    } else {
                        chunk_draws.push(range);
                    }
                }
            }
        }

        type ChunkCase<'a> = (u32, u32, &'a [(u32, u32)]);
        let cases: &[ChunkCase<'_>] = &[
            (100, 1, &[(0, 0), (0, 50), (50, 100), (100, 150)]),
            (
                100,
                5,
                &[
                    (0, 10),
                    (10, 100),
                    (100, 100),
                    (100, 250),
                    (250, 260),
                    (270, 499),
                    (499, 600),
                    (700, 800),
                ],
            ),
            (
                262_144,
                274,
                &[
                    (0, 100),
                    (100, 262_144),
                    (262_144, 524_288),
                    (70_000_000, 71_703_765),
                    (71_703_765, 72_000_000),
                ],
            ),
        ];

        for &(chunk_cap, chunk_count, ranges) in cases {
            let mut fast: Vec<Vec<std::ops::Range<u32>>> =
                (0..chunk_count).map(|_| Vec::new()).collect();
            let mut naive: Vec<Vec<std::ops::Range<u32>>> =
                (0..chunk_count).map(|_| Vec::new()).collect();
            for &(base, end) in ranges {
                add_slot_range(&mut fast, base, end, chunk_cap, chunk_count);
                naive_add_slot_range(&mut naive, base, end, chunk_cap, chunk_count);
                assert_eq!(
                    fast, naive,
                    "mismatch for range {base}..{end} (cap={chunk_cap}, chunks={chunk_count})"
                );
            }
        }
    }

    #[test]
    fn cull_scratch_reuses_chunk_allocations_across_frames() {
        let segs: Vec<SegCull> = (0..16u32)
            .map(|i| {
                let mut s = seg(
                    [i as f32 * 4.0, -1.0, -5.0],
                    [i as f32 * 4.0 + 2.0, 1.0, -4.0],
                );
                s.slot_base = i * 500;
                s.slot_count = 400;
                s
            })
            .collect();
        let hidden = vec![false; segs.len()];
        let v = view_clipping_behind_z(-10.0, Vec3::new(0.0, 0.0, 5.0), 0.0);

        let expected = cull_segments(&segs, &hidden, &[], &v, 1024, 10);
        let mut scratch = CullScratch::default();
        let first = cull_segments_with_scratch(&segs, &hidden, &[], &v, 1024, 10, &mut scratch);
        assert_eq!(first.glyph_ranges, expected.glyph_ranges);
        assert_eq!(first.backdrops.len(), expected.backdrops.len());

        let ptrs_after_first: Vec<(*const std::ops::Range<u32>, usize)> = scratch
            .draws
            .iter()
            .map(|d| (d.as_ptr(), d.capacity()))
            .collect();
        assert!(ptrs_after_first.iter().any(|&(_, cap)| cap > 0));

        let second = cull_segments_with_scratch(&segs, &hidden, &[], &v, 1024, 10, &mut scratch);
        assert_eq!(second.glyph_ranges, expected.glyph_ranges);
        let ptrs_after_second: Vec<(*const std::ops::Range<u32>, usize)> = scratch
            .draws
            .iter()
            .map(|d| (d.as_ptr(), d.capacity()))
            .collect();
        assert_eq!(
            ptrs_after_first, ptrs_after_second,
            "per-chunk scratch Vec buffers must be reused without reallocation"
        );
    }
}
