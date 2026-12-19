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

        let max_groups = groups.len().max(65536);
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
        }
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
    use std::sync::Arc;

    use crate::atlas::EngineAtlas;
    use crate::glyph_scene::{CameraMode, GlyphRenderer, GlyphScene};
    use crate::repo;
    use crate::scene::SceneLike;
    use glyph_field::GlyphFieldMode;
    use glyph_layout::repo::{RepoParams, Strategy};
    use glyph_scene_data::PickCommand;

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
        use std::sync::Mutex;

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

        // 5. Second renderer sharing the same atlas over g-pick-repo: check VRAM &
        //    0 B atlas re-upload when rebuilding the renderer (relayout/poll_live).
        let mut repo_renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &repo_scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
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

        let mut rebuilt_renderer = GlyphRenderer::new_shared(
            &ctx,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            &repo_scene,
            Arc::clone(&pipelines),
            Arc::clone(&shared_atlas),
        );
        let _ = render_to_format(
            &mut rebuilt_renderer,
            &repo_scene,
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
}
