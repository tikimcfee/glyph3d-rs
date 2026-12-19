use std::cell::Cell;
use std::sync::Arc;
#[cfg(feature = "wgpu")]
use std::sync::Mutex;

use glam::Vec3;

#[cfg(feature = "wgpu")]
use super::SceneAtlasOwner;
use super::{camera::fit_distance, CameraMode, CullState, FlyCamera, GlyphScene};
use crate::atlas::EngineAtlas;
use crate::text_scene::StagedText;
use glyph_field::{FieldParams, GlyphField, GlyphFieldMode, SlotSource, FIELD_FLAG_TARGET_SRGB};
use glyph_field_derived::DerivedField;
use glyph_layout::layout::EmittedSlots;
use glyph_scene_data::{seg_tint, GlyphInstance, GroupRow, SegCull};
use glyph_text::TrieSnapshot;

/// Minimum GPU `group_buf` capacity (`256 × 96 B = 24 KiB` vs the old fixed `6.00 MiB`).
pub(super) const MIN_GROUP_BUF_CAPACITY: usize = 256;
/// Hard upper bound for dynamically allocated group rows (verb allocations).
pub(super) const MAX_DYNAMIC_GROUPS: u32 = 65_536;

impl GlyphScene {
    /// Standalone host constructor (wgpu-free): takes ownership of `atlas`
    /// (`EngineAtlas`), which [`crate::glyph_scene::GlyphRenderer::new`] lazily
    /// promotes into a shared `Arc<Mutex<SharedGlyphAtlas>>` on first render.
    pub fn new(
        mut atlas: EngineAtlas,
        staged: StagedText,
        camera_mode: CameraMode,
        cull_enabled: bool,
        field_mode: GlyphFieldMode,
    ) -> Self {
        let trie = staged
            .trie
            .clone()
            .unwrap_or_else(|| Arc::new(atlas.new_trie_snapshot()));
        let cover_slot_ink = staged.segments.is_empty().then(|| atlas.slot_ink_table());
        #[cfg(feature = "wgpu")]
        let atlas_owner = Mutex::new(SceneAtlasOwner::Host(Some(Box::new(atlas))));
        #[cfg(not(feature = "wgpu"))]
        let _host_atlas = Some(atlas);
        Self::build_inner(
            trie,
            #[cfg(feature = "wgpu")]
            atlas_owner,
            #[cfg(not(feature = "wgpu"))]
            _host_atlas,
            cover_slot_ink.as_deref(),
            staged,
            camera_mode,
            cull_enabled,
            field_mode,
        )
    }

    /// Shared-host constructor (`StageApp`, `WorldFieldHost`, `Scene3DProvider`,
    /// windowed `relayout`/`poll_live`): attaches directly to an existing
    /// `Arc<Mutex<DerivedPipelines>>` and `Arc<Mutex<SharedGlyphAtlas>>` with zero
    /// duplicate `FontAtlas` or GPU atlas upload.
    #[cfg(feature = "wgpu")]
    pub fn new_shared(
        pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
        shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
        trie: Arc<TrieSnapshot>,
        staged: StagedText,
        camera_mode: CameraMode,
        cull_enabled: bool,
        field_mode: GlyphFieldMode,
    ) -> Self {
        let cover_slot_ink = staged.segments.is_empty().then(|| {
            shared_atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .slot_ink_table()
        });
        let atlas_owner = Mutex::new(SceneAtlasOwner::Shared {
            pipelines,
            atlas: shared_atlas,
        });
        Self::build_inner(
            trie,
            atlas_owner,
            cover_slot_ink.as_deref(),
            staged,
            camera_mode,
            cull_enabled,
            field_mode,
        )
    }

    fn build_inner(
        trie: Arc<TrieSnapshot>,
        #[cfg(feature = "wgpu")] atlas_owner: Mutex<SceneAtlasOwner>,
        #[cfg(not(feature = "wgpu"))] _host_atlas: Option<EngineAtlas>,
        cover_slot_ink: Option<&[Option<[f32; 4]>]>,
        mut staged: StagedText,
        camera_mode: CameraMode,
        cull_enabled: bool,
        field_mode: GlyphFieldMode,
    ) -> Self {
        // --- instance + group buffers --------------------------------------
        let mut arena = staged.instances;
        if arena.is_empty() && !arena.is_emitted() {
            arena.push(GlyphInstance {
                pos: [0.0; 3],
                glyph_id: 0,
                row: 0,
                col: 0,
                color: 0,
                group_id: 0,
                advance: 0.0,
                height: 0.0,
                flags: 0,
                _pad: 0,
            });
        }
        let mut groups = staged.groups;
        if groups.is_empty() {
            groups.push(GroupRow::identity([0.0; 3]));
        }

        let t_scene_start = std::time::Instant::now();
        let instances_len = arena.len();

        let max_groups = groups.len().next_power_of_two().max(MIN_GROUP_BUF_CAPACITY);
        // The rows as nodes under an identity root: the first frame's resolve
        // rebuilds columns 0-3 of every row with the bits a renderer uploads
        // when it is built, so only a row a library load moved goes up again.
        let mut nodes = super::nodes::GroupNodes::new(&groups);
        // Each view's node is its group row's (`glyph_scene_data::views`).
        let mut views = staged.views;
        views.attach_nodes(|group_row| nodes.node(group_row));
        // A library load moves its hierarchy onto those nodes (2026-10-10):
        // file i's node — view i's — goes under its page's mount, and the
        // library eases its directories and sheets by writing their local
        // rows. Its page faces are drawn from the sheets' resolved worlds.
        let library_faces = staged
            .controller
            .as_mut()
            .and_then(|c| c.library.as_mut())
            .and_then(|lib| {
                assert_eq!(
                    lib.file_count(),
                    views.len(),
                    "a library load registers one view per file"
                );
                let files = views.nodes().to_vec();
                let root = nodes.root();
                lib.attach(nodes.tables_mut(), Some(root), &files);
                let spec = lib.face?;
                let slots: Vec<u32> = lib
                    .nodes
                    .as_ref()
                    .expect("just attached")
                    .sheet
                    .iter()
                    .map(|h| h.index())
                    .collect();
                Some(super::faces::LibraryFaces::new(&spec, &slots))
            });

        let params = FieldParams {
            max_groups: max_groups as u32,
            greek_mode: 2,
            flags: FIELD_FLAG_TARGET_SRGB,
            _pad0: 0,
            // GLYPH_LOD_DEFAULTS (GlyphField.js)
            dilate_px: 0.75,
            soften: 0.45,
            min_lo: 0.06,
            min_hi: 0.20,
            greek_onset_px: glyph_config::settings().lod.text_detail_px,
            text_gamma: 1.0,
            text_softness: 1.0,
            _pad1: 0,
        };
        // The item table is the registry's (one row per view, its group lane
        // the view's group row), and so is the map a host record's group
        // row is read through to find its item.
        let item_table = views.item_table();
        let item_of_group = views.item_of_group_rows(groups.len());
        // The arena's forms map onto the field's sources. An EMITTED arena is
        // already the field's own slots: 20 B DerivedSlots in host blocks the
        // Derived field keeps. A HOST arena is the engine's neutral records,
        // which the field transcodes into its blocks. Either way the field
        // keeps its slots on the host and its draw uploads them
        // (`DerivedFieldGpu`). (Until 2026-10-31 a load past the Derived
        // lanes fell back to the Instanced field, and the field built here
        // followed the arena; a file past a lane is now laid out empty.)
        let source = match arena.take_emitted() {
            Some(EmittedSlots { slots, .. }) => SlotSource::Blocks(slots),
            None => SlotSource::Host {
                slices: arena.instance_chunks(),
                glyph_count: instances_len,
            },
        };
        let block_slots = glyph_config::settings().glyph_scene.derived_block_slots as usize;
        let field: Box<dyn GlyphField> = match field_mode {
            GlyphFieldMode::Derived => Box::new(DerivedField::new(
                source,
                &item_table,
                &item_of_group,
                block_slots,
            )),
        };
        let field_dur = t_scene_start.elapsed();
        let t_pipe_start = std::time::Instant::now();
        log::info!(
            "glyph field ({}): {} instances ({} MiB) in {} chunk(s) of ≤{}, {} groups",
            field.mode(),
            instances_len,
            (instances_len * field.slot_bytes() as usize) >> 20,
            field.chunk_count(),
            field.chunk_capacity(),
            groups.len(),
        );

        // Camera fit from staged bounds (or the Stage E2 focus-file override).
        let (center, half_w, half_h) = match staged.focus_bounds {
            Some((c, half)) => (
                Vec3::new(c[0], c[1], 0.0),
                half[0].max(1.0),
                half[1].max(1.0),
            ),
            None => {
                let min = staged.bounds_min;
                let max = staged.bounds_max;
                (
                    Vec3::new((min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5, 0.0),
                    ((max[0] - min[0]) * 0.5).max(1.0),
                    ((max[1] - min[1]) * 0.5).max(1.0),
                )
            }
        };
        let fit = {
            // aspect is unknown at build time; the Front/Fly fit distance is
            // dominated by the vertical half-extent, and render() recomputes
            // the exact value per frame — this is for Fly's near/far/speed.
            let half_h_needed = half_h.max(half_w / 1.6);
            fit_distance(half_h_needed)
        };
        let fly = FlyCamera::new(center + Vec3::new(0.0, 0.0, fit), fit);

        // --- Stage F: cull/LOD subsystem --------------------------------------
        let mut segments = staged.segments;
        if segments.is_empty() {
            // Safety net: one cover segment over the whole arena (the text
            // staging paths always provide one; never ship an empty table to
            // the cull pass).
            segments.push(SegCull {
                min: staged.bounds_min,
                max: staged.bounds_max,
                slot_base: 0,
                slot_count: instances_len as u32,
                tint: seg_tint(
                    arena.instances(),
                    staged.bounds_max[0] - staged.bounds_min[0],
                    staged.bounds_max[1] - staged.bounds_min[1],
                    cover_slot_ink.unwrap_or(&[]),
                    trie.metrics,
                ),
                blocks: Vec::new(),
            });
        }
        // multi_draw_indirect is core in wgpu 30 — but its Metal backend
        // silently drops any indirect draw with first_instance != 0 (see the
        // module header), so Stage F culls on the CPU instead; --no-cull
        // keeps the legacy per-chunk full draws for A/B.
        let mut library_regions = None;
        // Each segment's group row, as the registry answers it: the one its
        // views share, or none (a cover segment over several groups, a
        // segment no view uses).
        let segment_group_rows: Vec<Option<u32>> = (0..segments.len() as u32)
            .map(|s| views.group_row_of_segment(s))
            .collect();
        let cull = if cull_enabled {
            let mut cull = CullState::new(&segments, &groups, &segment_group_rows);
            let library_root = staged
                .controller
                .as_ref()
                .and_then(|c| c.library.as_ref())
                .and_then(|l| l.nodes.as_ref())
                .map(|n| n.root);
            cull.backdrop_at_front = library_root.is_some();
            if let Some(root) = library_root {
                // Segment i's node and staged colour, through its group row
                // (a library load: file i's view).
                let seg_nodes: Vec<_> = segment_group_rows
                    .iter()
                    .map_while(|g| g.and_then(|g| nodes.node(g)))
                    .collect();
                let rgb: Vec<[f32; 4]> = segment_group_rows
                    .iter()
                    .map(|g| {
                        g.and_then(|g| groups.get(g as usize))
                            .map_or([1.0; 4], |row| row.cols[2])
                    })
                    .collect();
                let mut tree = super::tree_cull::TreeCull::new(
                    nodes.tables_mut(),
                    root,
                    &seg_nodes,
                    &cull,
                    &rgb,
                );
                // Bounding regions (2026-10-10, regions.rs): each directory's
                // box is its tree-cull box padded, so the cull logs its
                // refits for them, and — so a box encloses its pages — each
                // sheet's box takes its page face.
                let lib = staged
                    .controller
                    .as_ref()
                    .and_then(|c| c.library.as_ref())
                    .expect("a library root has a library");
                if let Some(spec) =
                    super::regions::RegionSpec::from_settings(&glyph_config::settings().library)
                {
                    let lnodes = lib.nodes.as_ref().expect("attached above");
                    if let Some(f) = lib.face {
                        let face = [
                            [-f.size[0] / 2.0, -f.size[1] / 2.0, -f.gap],
                            [f.size[0] / 2.0, f.size[1] / 2.0, -f.gap],
                        ];
                        tree = tree.with_own_box(&nodes.tables(), &lnodes.sheet, face, &cull);
                    }
                    tree.log_refits();
                    let table = super::regions::RegionTable::new(&lib.plan, lnodes, &tree, spec);
                    library_regions = Some(super::regions::LibraryRegions::new(table));
                }
                cull.tree = Some(std::cell::RefCell::new(tree));
            }
            Some(cull)
        } else {
            log::info!("culling disabled (--no-cull) — legacy per-chunk draws");
            None
        };

        let pick = staged.pick;
        if let Some(pctx) = &pick {
            assert_eq!(
                pctx.files.len(),
                views.len(),
                "a pick record per view: PickContext::files is indexed by view"
            );
        }
        let controller = staged.controller;
        let tint_step = vec![0u32; groups.len()];
        let pipe_dur = t_pipe_start.elapsed();
        log::info!(
            "scene timings: field build {:.3}s | cull init {:.3}s | total scene {:.3}s",
            field_dur.as_secs_f64(),
            pipe_dur.as_secs_f64(),
            (field_dur + pipe_dur).as_secs_f64(),
        );

        Self {
            trie,
            #[cfg(feature = "wgpu")]
            atlas_owner,
            #[cfg(not(feature = "wgpu"))]
            _host_atlas,
            field,
            center,
            half_w,
            half_h,
            fit,
            camera_mode,
            fly,
            cull,
            nodes,
            views,
            pick,
            probe_cluster_mode: None,
            probe_layout_mode: None,
            probe_strategy: None,
            picked: None,
            selection: None,
            geom_overrides: std::collections::HashMap::new(),
            cache: None,
            grabbed_group: None,
            controller,
            grabbed_zone: None,
            cursor: (0.0, 0.0),
            drag_pending: None,
            viewport: Cell::new((1600, 1000)), // refreshed every render()
            tint_step,
            ui_probe: None,
            params: Cell::new(params),
            params_generation: Cell::new(0),
            group_row_dedup: None,
            library_faces,
            library_regions,
            picked_region: None,
            scene_min_y: staged.bounds_min[1],
            environment: super::environment::Environment::new(),
            library_tick_ms: Cell::new((0.0, 0.0)),
            custom_quads: Vec::new(),
            custom_cubes: Vec::new(),
            custom_meshes_gen: 0,
            custom_clear_color: None,
            retain_host_blocks: false,
        }
    }

    /// Opt into retaining CPU [`HostSlots`](glyph_field::HostSlots) blocks after
    /// initial GPU upload. Defaults to `false` (clean host blocks are freed once
    /// uploaded to GPU storage in `GlyphRenderer::new_shared`); enable only when
    /// attaching multiple renderers to the same [`GlyphScene`] or reading CPU host
    /// blocks post-upload.
    pub fn set_retain_host_blocks(&mut self, retain: bool) {
        self.retain_host_blocks = retain;
    }

    /// Release CPU host memory for every clean glyph-field block already synced
    /// to the GPU, returning the number of host bytes freed.
    pub fn release_clean_host_blocks(&self) -> usize {
        self.field.release_clean_host_blocks()
    }

    /// Total CPU host memory currently resident in this scene's glyph-field
    /// blocks (in bytes). Drops to `0` once uploaded and released.
    #[must_use]
    pub fn host_slot_resident_bytes(&self) -> usize {
        self.field.host_slots().resident_bytes()
    }

    /// Configure Greeking mode: 0 = disabled, 1 = smooth fade, 2 = pure hard
    /// bypass. Like every FieldParams setter it changes the host's copy only;
    /// the next frame carries it (`FrameData::params`).
    pub fn set_greek_mode(&self, mode: u32) {
        let mut p = self.params.get();
        if p.greek_mode != mode {
            p.greek_mode = mode;
            self.set_params(p);
        }
    }

    /// The FieldParams uniform's host copy, and a new generation for the frame.
    fn set_params(&self, p: FieldParams) {
        self.params.set(p);
        self.params_generation.set(self.params_generation.get() + 1);
    }

    /// Configure the on-screen glyph height in px/em where Greeking begins (default: 10.0).
    pub fn set_greek_onset_px(&self, onset: f32) {
        let mut p = self.params.get();
        if (p.greek_onset_px - onset).abs() > 1e-3 {
            p.greek_onset_px = onset;
            self.set_params(p);
        }
    }

    /// Configure whether file background bounding quads are emitted behind glyphs when near.
    pub fn set_file_backgrounds(&mut self, on: bool) {
        if let Some(cull) = &self.cull {
            cull.file_backgrounds.set(on);
        }
    }

    /// Set the RGBA color for near file background bounding quads.
    pub fn set_file_bg_color(&mut self, rgba: [f32; 4]) {
        if let Some(cull) = &self.cull {
            cull.file_bg_color.set(rgba);
        }
    }

    /// Set the environment mode and an explicit ground height (None = the
    /// scene's lowest point minus `[environment] ground_gap`).
    pub fn set_environment(&mut self, mode: glyph_config::EnvironmentMode, ground_y: Option<f32>) {
        self.environment.mode.set(mode);
        self.environment.ground_y_override.set(ground_y);
    }

    /// Set the LOD minimum pixel threshold.
    pub fn set_lod_min_px(&mut self, lod: f32) {
        if let Some(cull) = &self.cull {
            cull.lod_min_px.set(lod);
        }
    }
}

#[cfg(all(test, feature = "wgpu"))]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::MIN_GROUP_BUF_CAPACITY;
    use crate::atlas::EngineAtlas;
    use crate::glyph_scene::{CameraMode, GlyphRenderer, GlyphScene};
    use crate::repo;
    use crate::scene::SceneLike;
    use glyph_field::GlyphFieldMode;
    use glyph_layout::repo::{RepoParams, Strategy};
    use glyph_scene_data::{GroupRow, PickCommand};

    /// g-pick-repo loaded as a Derived scene with its wgpu renderer on
    /// `ctx` (built before the edits, so the device holds the load), then
    /// edited by the verbs that write slots (a glyph's colour, x and group,
    /// a line, a whole file through the highlight sidecar), with the host
    /// blocks as they were before the edits.
    fn edited_derived_scene(
        ctx: &glyph_gpu::gpu::GpuContext,
    ) -> (GlyphScene, GlyphRenderer, Vec<Arc<[u32]>>) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let params = RepoParams {
            field_mode: GlyphFieldMode::Derived,
            ..Default::default()
        };
        let prefetched = repo::walk_only_prefetched(&dir, params);
        let home = glyph_gpu::budget::SlotHome::of(ctx);
        let mut atlas = EngineAtlas::open_default();
        let emoji = atlas.emoji_source.clone();
        let load = repo::load_repo_from_prefetched_with_atlas(
            &dir,
            prefetched,
            &params,
            Strategy::Hyper,
            Some(&home),
            glyph_layout::layout::GlyphArena::new(),
            None,
            &mut atlas.font_atlas,
            atlas.family,
            emoji.as_deref().map(|s| s.index()),
        );
        let slot_ink = atlas.slot_ink_table();
        let staged = load.into_staged(None, &slot_ink);
        let mut scene = GlyphScene::new(
            atlas,
            staged,
            CameraMode::Front { zoom: 1.0 },
            true,
            GlyphFieldMode::Derived,
        );
        scene.set_viewport(glyph_gpu::OFFSCREEN_WIDTH, glyph_gpu::OFFSCREEN_HEIGHT);
        // These tests inspect CoW `Arc<[u32]>` host-block identity and compare
        // full host blocks against GPU readbacks post-upload.
        scene.set_retain_host_blocks(true);
        let renderer = GlyphRenderer::new(ctx, wgpu::TextureFormat::Rgba8UnormSrgb, &scene);

        let held: Vec<Arc<[u32]>> = scene.field.host_slots().blocks().to_vec();
        assert!(held.len() >= 2, "g-pick-repo spans more than one block");

        let pick = SceneLike::apply_pick(
            &mut scene,
            &PickCommand::RowCol {
                file: "alpha.rs".into(),
                row: 1,
                col: 4,
            },
        );
        assert!(
            pick.is_some_and(|l| l.contains("alpha.rs")),
            "the pick resolves in alpha.rs"
        );
        for verb in [
            "recolor-glyph ff0000",
            "nudge-glyph 0.5 0",
            "set-glyph-transform 1 2 0",
            "recolor-line 00ff00",
            "reset-glyph-group",
        ] {
            let verb = glyph_scene_data::parse_verb(verb).expect("a verb literal parses");
            SceneLike::apply_verb(&mut scene, &verb).expect("the scene applies the verb");
        }
        let sidecar = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/highlight-alpha.tsv");
        SceneLike::apply_highlight_sidecar(&scene, &sidecar).expect("the sidecar applies");
        (scene, renderer, held)
    }

    /// The Derived field keeps its slots in host blocks (2026-10-26), and
    /// since 2026-10-31 its edits land there alone: the wgpu draw's device
    /// copy follows at the frame's sync, block by block. A load of
    /// g-pick-repo (two blocks at the default 262144 slots) is edited
    /// ([`edited_derived_scene`]); before the sync the edited block's buffer
    /// still holds the load and the other's equals its block, and after it
    /// every buffer equals its block.
    #[test]
    fn derived_host_blocks_follow_every_slot_write() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let (scene, mut renderer, _held) = edited_derived_scene(&ctx);
        let device_copy = |renderer: &GlyphRenderer, k: usize| {
            let host = scene.field.host_slots();
            let mut gpu = vec![0u32; host.blocks()[k].len()];
            renderer.field.read_slot_words(
                &ctx.device,
                &ctx.queue,
                (k * host.block_slots()) as u32,
                &mut gpu,
                glyph_config::settings().gpu.wait_limit(),
            );
            gpu
        };
        let blocks = scene.field.host_slots().blocks().len();
        let stale: Vec<usize> = (0..blocks)
            .filter(|&k| device_copy(&renderer, k)[..] != scene.field.host_slots().blocks()[k][..])
            .collect();
        assert_eq!(
            stale,
            [0],
            "before the sync only the edited block (alpha.rs's, block 0) differs on the device"
        );
        let stats = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
        let full_block_bytes =
            (scene.field.host_slots().block_slots() * scene.field.slot_bytes() as usize) as u64;
        assert!(
            stats.slot_bytes_uploaded > 0 && stats.slot_bytes_uploaded < full_block_bytes / 100,
            "sub-range sync must upload only alpha.rs's dirty slice, got {} B vs {} B full block",
            stats.slot_bytes_uploaded,
            full_block_bytes
        );
        for k in 0..blocks {
            assert!(
                device_copy(&renderer, k)[..] == scene.field.host_slots().blocks()[k][..],
                "block {k}: the host block and its buffer differ after the sync"
            );
        }
    }

    /// The edits touch one block (all are in alpha.rs), and only it moves:
    /// its version, and, held as a makepad host holds the blocks, its
    /// identity (a fresh allocation, copy-on-write). An untouched block
    /// republished or re-uploaded would go up for nothing.
    #[test]
    fn edits_move_only_the_block_they_touch() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let (scene, _renderer, held) = edited_derived_scene(&ctx);
        let host = scene.field.host_slots();
        let moved: Vec<usize> = (0..host.blocks().len())
            .filter(|&k| host.version(k) != 0)
            .collect();
        assert_eq!(moved, [0], "only alpha.rs's block has a new version");
        for (k, block) in host.blocks().iter().enumerate() {
            let fresh = !Arc::ptr_eq(block, &held[k]);
            assert_eq!(fresh, k == 0, "block {k}: identity moved {fresh}");
            if fresh {
                assert!(
                    block[..] != held[k][..],
                    "block {k} changed identity with no change of content"
                );
            }
        }
    }

    /// Wave 2 shared-host contract: ONE `Arc<Mutex<DerivedPipelines>>` + ONE
    /// `Arc<Mutex<SharedGlyphAtlas>>` serves multiple scenes (world blocks with
    /// ASCII + emoji + ZWJ + CJK + sprites, plus a full repo) and multiple target
    /// formats (`Rgba8UnormSrgb`, `Bgra8UnormSrgb`, `Rgba8Unorm`) through ONE
    /// `GlyphRenderer` with per-format composite pipeline caching, < 4 MiB total
    /// atlas VRAM, real rendered ink pixels, and 0 B atlas re-upload on rebuild.
    #[test]
    fn shared_renderer_reuses_atlas_caches_formats_and_stays_under_vram_budget() {
        use crate::glyph_scene::world::{
            build_repo_world_scene_shared, build_world_blocks_scene_shared, WorldBlockSpec,
        };
        use crate::scene::{FrameTarget, SceneRenderer};
        use glyph_field_derived::DerivedPipelines;
        use glyph_layout::repo::RepoLayoutMode;

        let ctx = glyph_gpu::gpu::test_device::context();
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let engine_atlas = EngineAtlas::open_default();
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(engine_atlas.into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };

        let boot_bytes = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu_bytes();
        assert!(
            boot_bytes < 256 * 1024,
            "boot SharedGlyphAtlas must stay under 256 KiB (got {boot_bytes} B)"
        );

        let world_scene = build_world_blocks_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &[WorldBlockSpec {
                name: "mixed.txt".into(),
                text: "Hello World!\nEmoji: 🔥 👨‍👩‍👧 ❤️ 👍🏽\nCJK: 漢字テスト\nBox: ┌──┐\n│ok│\n└──┘\n"
                    .into(),
                pos: [-4.0, 2.0, -12.0],
                scale: [1.2, 1.2, 1.2],
                color: [1.0, 1.0, 1.0, 1.0],
                blend: 1.0,
                ..Default::default()
            }],
            GlyphFieldMode::Derived,
        );
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let home = glyph_gpu::budget::SlotHome::of(&ctx);
        let repo_scene = build_repo_world_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &dir,
            RepoLayoutMode::Shelf,
            GlyphFieldMode::Derived,
            Some(&home),
        )
        .expect("build_repo_world_scene_shared");

        let mut world_renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &world_scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert_eq!(
            world_scene.host_slot_resident_bytes(),
            0,
            "world scene clean host slot blocks must be released after GPU upload"
        );
        assert!(Arc::ptr_eq(world_renderer.shared_atlas(), &shared_atlas));
        assert!(Arc::ptr_eq(world_renderer.shared_pipelines(), &pipelines));
        assert_eq!(
            world_renderer.composite_pipeline_count(),
            0,
            "POOL_FORMAT uses copy composite without building a shader pipeline"
        );

        let w = 256u32;
        let h = 256u32;
        let depth_view =
            glyph_gpu::create_depth(&ctx.device, wgpu::TextureFormat::Depth32Float, w, h);

        let render_to_format =
            |renderer: &mut GlyphRenderer, scene: &GlyphScene, fmt: wgpu::TextureFormat| {
                let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("shared test target"),
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: fmt,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let view = tex.create_view(&Default::default());
                let mut enc = ctx.device.create_command_encoder(&Default::default());
                let target = FrameTarget {
                    color_view: &view,
                    color_texture: &tex,
                    color_format: fmt,
                    depth_view: &depth_view,
                    width: w,
                    height: h,
                };
                renderer.render(&ctx, &mut enc, &target, scene, 0.0);
                ctx.queue.submit(Some(enc.finish()));
                tex
            };

        // 1. Pool format (copy path): composite cache stays 0.
        let _ = render_to_format(
            &mut world_renderer,
            &world_scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        assert_eq!(world_renderer.composite_pipeline_count(), 0);

        // 2. Onscreen swapchain format (Bgra8UnormSrgb): caches 1 composite pipeline.
        let bgra_tex = render_to_format(
            &mut world_renderer,
            &world_scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );
        assert_eq!(world_renderer.composite_pipeline_count(), 1);

        // 3. Re-render Bgra8UnormSrgb: cache hit, count stays 1.
        let _ = render_to_format(
            &mut world_renderer,
            &world_scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );
        assert_eq!(world_renderer.composite_pipeline_count(), 1);

        // 4. Third format (Rgba8Unorm): caches 2nd composite pipeline.
        let _ = render_to_format(
            &mut world_renderer,
            &world_scene,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        assert_eq!(world_renderer.composite_pipeline_count(), 2);

        // Verify the Bgra8UnormSrgb composite target drew real non-background ink.
        let bytes_per_row = w * 4;
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shared test readback"),
            size: u64::from(bytes_per_row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            bgra_tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        ctx.queue.submit(Some(enc.finish()));
        let slice = readback.slice(..);
        glyph_field::map_read(
            &ctx.device,
            &slice,
            glyph_config::settings().gpu.wait_limit(),
            "shared test readback",
        );
        let px = slice.get_mapped_range().expect("readback range mapped");
        let bg = [px[0], px[1], px[2], px[3]];
        let ink_px = px.as_chunks::<4>().0.iter().filter(|&&p| p != bg).count();
        drop(px);
        readback.unmap();
        assert!(
            ink_px > 50,
            "shared Bgra8UnormSrgb render must draw visible ink (got {ink_px} non-bg px)"
        );

        // 5. Second renderer sharing the same atlas over g-pick-repo: check VRAM,
        //    clean host-slot release, & 0 B atlas re-upload on relayout rebuild.
        let mut repo_renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &repo_scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert_eq!(
            repo_scene.host_slot_resident_bytes(),
            0,
            "repo scene clean host slot blocks must be released after GPU upload"
        );
        let _ = render_to_format(
            &mut repo_renderer,
            &repo_scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );

        let (gen_after_both, total_vram) = {
            let a = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (a.generation(), a.gpu_bytes())
        };
        assert!(
            total_vram < 4 * 1024 * 1024,
            "shared atlas VRAM across world+emoji+CJK+repo must stay < 4 MiB (got {total_vram} B)"
        );

        let rebuilt_scene = build_repo_world_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &dir,
            RepoLayoutMode::Shelf,
            GlyphFieldMode::Derived,
            Some(&home),
        )
        .expect("rebuild repo world scene");
        let mut rebuilt_renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &rebuilt_scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert_eq!(rebuilt_scene.host_slot_resident_bytes(), 0);
        let _ = render_to_format(
            &mut rebuilt_renderer,
            &rebuilt_scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        let gen_after_rebuild = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        assert_eq!(
            gen_after_rebuild, gen_after_both,
            "rebuilding a GlyphRenderer over shared atlas must perform 0 atlas re-uploads"
        );
    }

    fn render_and_readback_rgba(
        ctx: &glyph_gpu::gpu::GpuContext,
        renderer: &mut GlyphRenderer,
        scene: &GlyphScene,
        fmt: wgpu::TextureFormat,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        use crate::scene::{FrameTarget, SceneRenderer};

        let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("perf test target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: fmt,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        let dummy_depth =
            glyph_gpu::create_depth(&ctx.device, wgpu::TextureFormat::Depth32Float, 1, 1);
        let mut enc = ctx.device.create_command_encoder(&Default::default());
        let target = FrameTarget {
            color_view: &view,
            color_texture: &tex,
            color_format: fmt,
            depth_view: &dummy_depth,
            width: w,
            height: h,
        };
        renderer.render(ctx, &mut enc, &target, scene, 0.0);
        let bytes_per_row = w * 4;
        assert_eq!(
            bytes_per_row % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT,
            0,
            "test width must be 256-byte row aligned"
        );
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("perf test readback"),
            size: u64::from(bytes_per_row * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        enc.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        ctx.queue.submit(Some(enc.finish()));
        let slice = readback.slice(..);
        glyph_field::map_read(
            &ctx.device,
            &slice,
            glyph_config::settings().gpu.wait_limit(),
            "perf test readback",
        );
        let out = slice
            .get_mapped_range()
            .expect("readback range mapped")
            .to_vec();
        readback.unmap();
        out
    }

    /// Stationary views must upload `0 B` to `BackdropGpu::insts_buf` after the initial
    /// upload, and re-upload immediately when any backdrop's transform or tint changes.
    #[test]
    fn stationary_backdrop_uploads_zero_bytes_and_reuploads_on_change() {
        use crate::glyph_scene::world::build_repo_world_scene_shared;
        use glyph_field_derived::DerivedPipelines;
        use glyph_layout::repo::RepoLayoutMode;

        let ctx = glyph_gpu::gpu::test_device::context();
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(EngineAtlas::open_default().into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let home = glyph_gpu::budget::SlotHome::of(&ctx);
        let mut scene = build_repo_world_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &dir,
            RepoLayoutMode::Shelf,
            GlyphFieldMode::Derived,
            Some(&home),
        )
        .expect("build_repo_world_scene_shared");
        // Force far-LOD backdrops on every segment deterministically.
        scene.set_show_glyphs_px(10_000.0);

        let mut renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );

        let _ = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        let first_upload = renderer.last_backdrop_upload_bytes();
        assert!(
            first_upload > 0,
            "first overview frame must upload backdrop instances (got {first_upload} B)"
        );

        // Stationary second frame: exact byte match -> 0 B uploaded.
        let _ = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert_eq!(
            renderer.last_backdrop_upload_bytes(),
            0,
            "stationary frame must upload 0 B to backdrop buffer"
        );

        // Mutate group 0 tint -> backdrop tint changes -> re-upload fires.
        assert!(scene.nodes.set_tint(0, [0.95, 0.15, 0.10]));
        scene.group_node_edited(0);
        let _ = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert_eq!(
            renderer.last_backdrop_upload_bytes(),
            first_upload,
            "changed backdrop tint must trigger a fresh upload"
        );

        // Stationary again -> 0 B.
        let _ = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert_eq!(renderer.last_backdrop_upload_bytes(), 0);
    }

    /// Dynamic `group_buf` starts at `MIN_GROUP_BUF_CAPACITY` (`256` rows = 24 KiB, not
    /// 6.00 MiB) and grows seamlessly on demand when verbs allocate past 256 group rows,
    /// updating `@group(0)` + `params.max_groups` so rows >= 256 render visibly.
    #[test]
    fn dynamic_group_buf_starts_compact_and_grows_past_256() {
        use crate::glyph_scene::world::{build_world_blocks_scene_shared, WorldBlockSpec};
        use glyph_field_derived::DerivedPipelines;

        let ctx = glyph_gpu::gpu::test_device::context();
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(EngineAtlas::open_default().into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };
        let mut scene = build_world_blocks_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &[WorldBlockSpec {
                name: "grow.txt".into(),
                text: "MMMMMMMMMM\nMMMMMMMMMM\n".into(),
                pos: [-4.0, 2.0, -12.0],
                scale: [2.0, 2.0, 2.0],
                color: [1.0, 1.0, 1.0, 1.0],
                blend: 1.0,
                ..Default::default()
            }],
            GlyphFieldMode::Derived,
        );
        let mut renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert_eq!(
            renderer.group_buf_capacity(),
            MIN_GROUP_BUF_CAPACITY,
            "small scene must start at 256 group capacity (24 KiB)"
        );
        let before_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );

        // Allocate 300 distinct group rows to cross the 256 -> 512 growth boundary.
        let mut last_row = 0u32;
        for i in 1..=300u32 {
            let mut r = scene
                .nodes
                .row(0)
                .unwrap_or_else(|| GroupRow::identity([0.0; 3]));
            // Distinct bright red tint + tiny per-row offset so every row is unique.
            r.cols[2] = [1.0, 0.05, 0.05, 1.0];
            r.cols[5] = [i as f32 * 0.001, 0.0, 0.0, 0.0];
            last_row = scene
                .allocate_group_row(r)
                .expect("allocate_group_row past 256");
        }
        assert!(
            last_row >= 256,
            "allocated row index must exceed initial 256 capacity (got {last_row})"
        );
        // Point every glyph in view 0 to `last_row` (>= 256); if `group_buf` did not
        // reallocate or `params.max_groups` stayed 256, WGSL clamps/ignores this row.
        let slots = scene.views.slots(0);
        for slot in slots {
            scene.field.write_group_id(slot, 0, last_row);
        }

        let after_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert_eq!(
            renderer.group_buf_capacity(),
            512,
            "group_buf must grow to next power of two (512)"
        );
        let diff_px = before_px
            .as_chunks::<4>()
            .0
            .iter()
            .zip(after_px.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            diff_px > 50,
            "glyphs assigned to dynamically grown group row {last_row} must change rendered pixels (diff={diff_px})"
        );
    }

    /// `ViewTarget`'s ping-pong color target (`color_b`) and `Rgba8Unorm` selection mask
    /// plus `SelectionFx` (`PipeMode::Mask` + `fs_tint`) stay unallocated when no selection
    /// is active, allocate lazily on first selection, and visually tint selected glyphs.
    #[test]
    fn lazy_view_target_selection_allocates_on_first_pick_and_tints_pixels() {
        use crate::glyph_scene::world::build_repo_world_scene_shared;
        use glyph_field_derived::DerivedPipelines;
        use glyph_layout::repo::RepoLayoutMode;

        let ctx = glyph_gpu::gpu::test_device::context();
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(EngineAtlas::open_default().into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let home = glyph_gpu::budget::SlotHome::of(&ctx);
        let mut scene = build_repo_world_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &dir,
            RepoLayoutMode::Shelf,
            GlyphFieldMode::Derived,
            Some(&home),
        )
        .expect("build_repo_world_scene_shared");
        scene.set_show_glyphs_px(0.01);

        let mut renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert!(!renderer.has_selection_fx());
        assert!(!renderer.has_selection_targets());

        let unselected_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert!(
            !renderer.has_selection_fx(),
            "idle frame must not compile PipeMode::Mask or fs_tint"
        );
        assert!(
            !renderer.has_selection_targets(),
            "idle frame must not allocate color_b or selection mask textures"
        );

        let pick_log = scene.apply_pick(&PickCommand::Group(0));
        assert!(pick_log.is_some(), "group 0 pick must succeed");

        let selected_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert!(
            renderer.has_selection_fx(),
            "active selection must lazily build SelectionFx"
        );
        assert!(
            renderer.has_selection_targets(),
            "active selection must lazily allocate color_b + mask"
        );
        let tinted_px = unselected_px
            .as_chunks::<4>()
            .0
            .iter()
            .zip(selected_px.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            tinted_px > 20,
            "lazy selection mask/tint pass must visibly tint selected glyphs (diff={tinted_px})"
        );
    }

    /// Helper shaders/pipelines are shared across `GlyphRenderer::new_shared` instances
    /// sharing one `DerivedPipelines`, and `EnvironmentGpu` + `MeshGpu` compile lazily.
    #[test]
    fn shared_helper_pipeline_cache_hits_on_second_renderer_and_lazy_environment() {
        use crate::glyph_scene::world::build_repo_world_scene_shared;
        use crate::scene::{DemoRenderer, SceneRenderer};
        use glyph_config::EnvironmentMode;
        use glyph_field_derived::DerivedPipelines;
        use glyph_layout::repo::RepoLayoutMode;

        let ctx = glyph_gpu::gpu::test_device::context();
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(EngineAtlas::open_default().into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let home = glyph_gpu::budget::SlotHome::of(&ctx);
        let mut scene = build_repo_world_scene_shared(
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
            &dir,
            RepoLayoutMode::Shelf,
            GlyphFieldMode::Derived,
            Some(&home),
        )
        .expect("build_repo_world_scene_shared");
        // Start with EnvironmentMode::Off so we verify zero environment.wgsl compile
        // while off, then turn Ground on and verify lazy compile + 2nd-renderer cache hit.
        // Retain host blocks because this test intentionally attaches two renderers
        // (`r1` and `r2`) to the same `GlyphScene` instance.
        scene.set_retain_host_blocks(true);
        scene.set_environment(EnvironmentMode::Off, None);

        let mut r1 = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert!(!r1.uses_target_depth());
        assert!(!r1.has_environment_gpu());
        assert!(!r1.has_mesh_gpu());
        assert!(!r1.has_selection_fx());
        let demo = DemoRenderer::new(&ctx, wgpu::TextureFormat::Rgba8UnormSrgb);
        assert!(demo.uses_target_depth());

        let shaders_after_r1 = r1.helper_shader_compile_count();
        let pipes_after_r1 = r1.helper_pipeline_build_count();
        assert_eq!(
            shaders_after_r1, 1,
            "only cull.wgsl should compile up front for POOL_FORMAT repo scene"
        );
        assert_eq!(pipes_after_r1, 1);

        // Second renderer sharing `DerivedPipelines`: 0 new shader compiles, 0 new pipelines!
        let mut r2 = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        assert_eq!(
            r2.helper_shader_compile_count(),
            shaders_after_r1,
            "2nd GlyphRenderer::new_shared must incur 0 helper shader compiles"
        );
        assert_eq!(
            r2.helper_pipeline_build_count(),
            pipes_after_r1,
            "2nd GlyphRenderer::new_shared must incur 0 helper pipeline builds"
        );

        // Render both to Bgra8UnormSrgb: r1 compiles composite.wgsl once, r2 gets cache hit.
        let env_off_px = render_and_readback_rgba(
            &ctx,
            &mut r1,
            &scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            256,
        );
        let shaders_after_comp = r1.helper_shader_compile_count();
        let pipes_after_comp = r1.helper_pipeline_build_count();
        let _ = render_and_readback_rgba(
            &ctx,
            &mut r2,
            &scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            256,
        );
        assert_eq!(r2.composite_pipeline_count(), 1);
        assert_eq!(r2.helper_shader_compile_count(), shaders_after_comp);
        assert_eq!(r2.helper_pipeline_build_count(), pipes_after_comp);
        assert!(!r1.has_environment_gpu());
        assert!(!r2.has_environment_gpu());

        // Enable ground environment: r1 lazily builds environment.wgsl once; r2 reuses it.
        scene.environment.mode.set(EnvironmentMode::Ground);
        let env_on_px = render_and_readback_rgba(
            &ctx,
            &mut r1,
            &scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            256,
        );
        assert!(r1.has_environment_gpu());
        let shaders_after_env = r1.helper_shader_compile_count();
        let pipes_after_env = r1.helper_pipeline_build_count();
        assert_eq!(shaders_after_env, shaders_after_comp + 1);
        assert_eq!(pipes_after_env, pipes_after_comp + 1);

        let r2_env_px = render_and_readback_rgba(
            &ctx,
            &mut r2,
            &scene,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            256,
        );
        assert!(r2.has_environment_gpu());
        assert_eq!(r2.helper_shader_compile_count(), shaders_after_env);
        assert_eq!(r2.helper_pipeline_build_count(), pipes_after_env);
        assert_eq!(
            env_on_px, r2_env_px,
            "shared environment pipeline must produce identical output on 2nd renderer"
        );
        assert_ne!(
            env_off_px, env_on_px,
            "enabling EnvironmentMode::Ground must visibly render ground/sky"
        );
    }

    /// Default post-upload clean host-block release frees 100% of CPU `HostSlots`
    /// RAM (`resident_bytes() == 0`) while keeping every interactive operation
    /// sound via `ReleasedPatch` GPU sync: picking, selection mask tint,
    /// `recolor-glyph`, `nudge-glyph`, `set-glyph-background`, `set-glyph-transform`,
    /// `reset-glyph-group`, `recolor-line`, `apply_highlight_sidecar`, untouched
    /// block preservation, and `rebuild_for_relayout`.
    #[test]
    fn released_host_blocks_free_ram_and_preserve_picks_verbs_style_selection_and_relayout() {
        use crate::relayout::{rebuild_for_relayout, RelayoutRequest};
        use crate::{SceneChoice, SceneCullOptions, SceneLoad};
        use glyph_field_derived::DerivedPipelines;
        use glyph_layout::repo::{RepoLayoutMode, RepoParams, Strategy};

        let ctx = glyph_gpu::gpu::test_device::context();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let params = RepoParams {
            field_mode: GlyphFieldMode::Derived,
            ..Default::default()
        };
        let prefetched = repo::walk_only_prefetched(&dir, params);
        let home = glyph_gpu::budget::SlotHome::of(&ctx);
        let mut atlas = EngineAtlas::open_default();
        let emoji = atlas.emoji_source.clone();
        let load = repo::load_repo_from_prefetched_with_atlas(
            &dir,
            prefetched,
            &params,
            Strategy::Hyper,
            Some(&home),
            glyph_layout::layout::GlyphArena::new(),
            None,
            &mut atlas.font_atlas,
            atlas.family,
            emoji.as_deref().map(|s| s.index()),
        );
        let staged = load.into_staged(Some("alpha.rs"), &[]);
        let mut scene = GlyphScene::new(
            atlas,
            staged,
            CameraMode::Front { zoom: 1.5 },
            true,
            GlyphFieldMode::Derived,
        );
        scene.set_viewport(256, 256);

        let before_bytes = scene.host_slot_resident_bytes();
        let chunk_count = scene.field.chunk_count() as usize;
        assert!(
            before_bytes > 0 && chunk_count >= 2,
            "g-pick-repo must have resident multi-chunk HostSlots before upload (bytes={before_bytes}, chunks={chunk_count})"
        );

        let mut renderer = GlyphRenderer::new(&ctx, wgpu::TextureFormat::Rgba8UnormSrgb, &scene);
        assert_eq!(
            scene.host_slot_resident_bytes(),
            0,
            "clean HostSlots must drop to 0 resident bytes right after GPU upload"
        );
        assert_eq!(
            scene.field.host_slots().released_block_count(),
            chunk_count,
            "every uploaded block must be marked released"
        );
        assert_eq!(
            scene.release_clean_host_blocks(),
            0,
            "repeated release_clean_host_blocks is an idempotent no-op"
        );

        // Baseline render with 0 resident host bytes.
        let baseline_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        let bg = [
            baseline_px[0],
            baseline_px[1],
            baseline_px[2],
            baseline_px[3],
        ];
        let ink_px = baseline_px
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|&&p| p != bg)
            .count();
        assert!(
            ink_px > 50,
            "released field must render visible ink ({ink_px} px)"
        );

        // Read an untouched slot in block 1 so we verify GPU edits never clobber it.
        let block1_slot = scene.field.chunk_capacity();
        let mut block1_before = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            block1_slot,
            &mut block1_before,
            glyph_config::settings().gpu.wait_limit(),
        );

        // 1. Picking after release works without reading HostSlots and drives selection mask.
        let pick_line = SceneLike::apply_pick(
            &mut scene,
            &PickCommand::RowCol {
                file: "alpha.rs".into(),
                row: 3,
                col: 4,
            },
        )
        .expect("pick must resolve after host release");
        assert!(
            pick_line.contains("alpha.rs"),
            "unexpected pick: {pick_line}"
        );
        let picked_slot = scene
            .picked
            .as_ref()
            .and_then(|h| h.glyph.as_ref())
            .and_then(|g| g.slot)
            .expect("row 3 col 4 ('l' in `let alpha = 1;`) must resolve to a live slot");

        let mut picked_orig = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            picked_slot,
            &mut picked_orig,
            glyph_config::settings().gpu.wait_limit(),
        );
        assert_ne!(picked_orig[2], 0, "picked slot must carry a live glyph_id");

        let selected_px = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );
        assert_ne!(
            selected_px, baseline_px,
            "selection mask pass must work after clean host-block release"
        );

        // 2. Single-slot color write (`recolor-glyph`) patches only word 3 on GPU.
        let verb_recolor = glyph_scene_data::parse_verb("recolor-glyph ff0000").unwrap();
        let _ = SceneLike::apply_verb(&mut scene, &verb_recolor).unwrap();
        let stats = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
        assert_eq!(stats.slot_bytes_uploaded, 4, "recolor-glyph must patch 4 B");
        let mut after_recolor = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            picked_slot,
            &mut after_recolor,
            glyph_config::settings().gpu.wait_limit(),
        );
        assert_eq!(after_recolor[0], picked_orig[0], "w0 x preserved");
        assert_eq!(after_recolor[1], picked_orig[1], "w1 row/col preserved");
        assert_eq!(after_recolor[2], picked_orig[2], "w2 glyph_id preserved");
        assert_eq!(after_recolor[3], 0xFF00_00FF, "w3 RGBA8 updated to #ff0000");
        assert_eq!(after_recolor[4], picked_orig[4], "w4 item/group preserved");

        // 3. Position write (`nudge-glyph`) patches only word 0 (`x`) on GPU.
        let verb_nudge = glyph_scene_data::parse_verb("nudge-glyph 0.5 0").unwrap();
        let _ = SceneLike::apply_verb(&mut scene, &verb_nudge).unwrap();
        let stats = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
        assert_eq!(stats.slot_bytes_uploaded, 4, "nudge-glyph must patch 4 B");
        let mut after_nudge = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            picked_slot,
            &mut after_nudge,
            glyph_config::settings().gpu.wait_limit(),
        );
        let expected_x = f32::from_bits(picked_orig[0]) + 0.5;
        assert!(
            (f32::from_bits(after_nudge[0]) - expected_x).abs() < 1e-5,
            "w0 x must advance by +0.5"
        );
        assert_eq!(after_nudge[1..], after_recolor[1..], "w1..w5 preserved");

        // 4. Group override verbs (`set-glyph-background`, `set-glyph-transform`, `reset-glyph-group`).
        for verb_str in ["set-glyph-background 336699cc", "set-glyph-transform 1 2 0"] {
            let v = glyph_scene_data::parse_verb(verb_str).unwrap();
            let _ = SceneLike::apply_verb(&mut scene, &v).unwrap();
            let stats = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
            assert!(stats.slot_bytes_uploaded > 0);
            assert!(stats.override_bytes_uploaded > 0);
            let mut words = [0u32; 5];
            renderer.field.read_slot_words(
                &ctx.device,
                &ctx.queue,
                picked_slot,
                &mut words,
                glyph_config::settings().gpu.wait_limit(),
            );
            assert_ne!(
                words[4], picked_orig[4],
                "{verb_str} must set override lane"
            );
            assert_eq!(
                words[1], picked_orig[1],
                "w1 preserved across group override"
            );
            assert_eq!(
                words[2], picked_orig[2],
                "w2 preserved across group override"
            );
        }
        let verb_reset = glyph_scene_data::parse_verb("reset-glyph-group").unwrap();
        let _ = SceneLike::apply_verb(&mut scene, &verb_reset).unwrap();
        let _ = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
        let mut after_reset = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            picked_slot,
            &mut after_reset,
            glyph_config::settings().gpu.wait_limit(),
        );
        assert_eq!(
            after_reset[4], picked_orig[4],
            "reset-glyph-group must restore item lane"
        );

        // 5. Bulk `recolor-line` and `apply_highlight_sidecar` (`write_placements`)
        //    patch color/x/group via `ReleasedPatch` while preserving `w1`/`w2` & nudge override.
        let verb_line = glyph_scene_data::parse_verb("recolor-line 00ff00").unwrap();
        let _ = SceneLike::apply_verb(&mut scene, &verb_line).unwrap();
        let stats = renderer.field.sync(&ctx.device, &ctx.queue, &*scene.field);
        assert!(stats.slot_bytes_uploaded > 0);
        let mut after_line = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            picked_slot,
            &mut after_line,
            glyph_config::settings().gpu.wait_limit(),
        );
        assert_eq!(after_line[1], picked_orig[1], "recolor-line preserves w1");
        assert_eq!(after_line[2], picked_orig[2], "recolor-line preserves w2");
        assert_eq!(
            after_line[3], 0xFF00_FF00,
            "recolor-line updates w3 to #00ff00"
        );
        assert!(
            (f32::from_bits(after_line[0]) - expected_x).abs() < 1e-5,
            "recolor-line preserves earlier nudge-glyph x override"
        );

        let sidecar = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/highlight-alpha.tsv");
        let _ = SceneLike::apply_highlight_sidecar(&scene, &sidecar).unwrap();
        let _ = render_and_readback_rgba(
            &ctx,
            &mut renderer,
            &scene,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            256,
        );

        // Host residency stays 0 B throughout every post-release edit & render,
        // and untouched block 1 is bit-identical on the GPU.
        assert_eq!(
            scene.host_slot_resident_bytes(),
            0,
            "host_slot_resident_bytes must remain 0 after post-release verbs, highlight, and render"
        );
        let mut block1_after = [0u32; 5];
        renderer.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            block1_slot,
            &mut block1_after,
            glyph_config::settings().gpu.wait_limit(),
        );
        assert_eq!(
            block1_after, block1_before,
            "untouched block 1 GPU words must remain bit-identical"
        );

        // 6. Relayout rebuild creates a fresh scene + renderer and renders cleanly.
        let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
        let shared_atlas = {
            let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            Arc::new(Mutex::new(EngineAtlas::open_default().into_shared(
                &ctx.device,
                &ctx.queue,
                pl.layouts(),
            )))
        };
        let scene_load =
            SceneLoad::of(&ctx).with_shared(Arc::clone(&pipelines), Arc::clone(&shared_atlas));
        let mut choice = SceneChoice::Repo {
            dir: dir.clone(),
            strategy: Strategy::Hyper,
            focus: None,
            wrap_mode: glyph_text::fold::WrapMode::Back,
            z_wrap_spacing: 0.0,
            cluster_mode: glyph_text::fold::ClusterMode::Leader,
            tab_width: glyph_text::fold::TabWidth::new(4).unwrap(),
            layout_mode: RepoLayoutMode::Shelf,
            emoji_sheet: glyph_text::default_emoji_sheet(),
        };
        let mut cull_opts = SceneCullOptions::default();
        let (rebuilt_scene, _probe) = rebuild_for_relayout(
            &scene_load,
            (256, 256),
            &mut choice,
            &mut cull_opts,
            None,
            false,
            RelayoutRequest {
                z_wrap_spacing: Some(2.0),
                ..Default::default()
            },
        )
        .expect("relayout request must rebuild scene");
        let mut rebuilt_renderer = rebuilt_scene.make_renderer_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            pipelines,
            shared_atlas,
        );
        let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("relayout target"),
            size: wgpu::Extent3d {
                width: 256,
                height: 256,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let color_view = tex.create_view(&Default::default());
        let depth_view =
            glyph_gpu::create_depth(&ctx.device, wgpu::TextureFormat::Depth32Float, 1, 1);
        let mut enc = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("relayout frame"),
            });
        rebuilt_renderer.render(
            &ctx,
            &mut enc,
            &crate::scene::FrameTarget {
                color_view: &color_view,
                color_texture: &tex,
                color_format: wgpu::TextureFormat::Rgba8UnormSrgb,
                depth_view: &depth_view,
                width: 256,
                height: 256,
            },
            &*rebuilt_scene,
            0.0,
        );
        ctx.queue.submit(Some(enc.finish()));
    }
}
