//! The glyph scene's wgpu renderer over the unified 3-bind-group `GlyphField` +
//! `SharedGlyphAtlas` + `DerivedPipelines` contract:
//!
//! - `@group(0)`: per-renderer frame/scene bind group (`camera` 112 B `FrameUniform`,
//!   `params` 48 B `FieldParams`, `groups` `GroupRow[]`, `clip_boxes` min 1 identity `mat4`).
//! - `@group(1)`: shared rebindable `SharedGlyphAtlas::bind_group()` (0 SSBOs; synced once
//!   before draws).
//! - `@group(2)`: per-field/per-chunk `DerivedFieldGpu` buffers (`instances`, `item_table`,
//!   `group_overrides`).
//!
//! Two constructors:
//! - [`GlyphRenderer::new_shared`]: shares an existing `Arc<Mutex<DerivedPipelines>>` and
//!   `Arc<Mutex<SharedGlyphAtlas>>` (for `StageApp`, `WorldFieldHost`, `Scene3DProvider`,
//!   and windowed `relayout`/`poll_live` — zero per-renderer atlas upload, zero shader
//!   recompilation).
//! - [`GlyphRenderer::new`]: standalone convenience constructor (for `glyph3d-native`
//!   offscreen / tests) that promotes `scene`'s host `EngineAtlas` lazily once into shared
//!   `Arc<Mutex<DerivedPipelines>>` + `Arc<Mutex<SharedGlyphAtlas>>` and delegates to
//!   [`GlyphRenderer::new_shared`].
//!
//! Composite render pipelines are cached per target `wgpu::TextureFormat` so one
//! `GlyphRenderer` serves both onscreen swapchains and offscreen captures.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use glyph_field::{FieldFrameResources, FieldTargets, GlyphFieldGpu, GlyphFieldMode};
use glyph_field_derived::{DerivedFieldGpu, DerivedPipelines};
use glyph_gpu::gpu::GpuContext;
use glyph_scene_data::{FrameUniform, GroupRow};
use glyph_text::SharedGlyphAtlas;
use wgpu::util::DeviceExt;

use super::cull::BackdropGpu;
use super::environment::EnvironmentGpu;
use super::mesh::MeshPipeline;
use super::regions::RegionsGpu;
use super::target::{CompositeState, POOL_FORMAT, SCENE_SAMPLE_COUNT};
use super::{pipelines, GlyphScene, SceneAtlasOwner};

/// The depth format every glyph pass tests against.
pub(crate) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Identity 4×4 matrix (`64 B`) seeding `@group(0) @binding(3)` `clip_boxes`.
const IDENTITY_CLIP_BOX: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0,
];

/// Lazily initialized scene-mesh / page-face draw state sharing compiled `mesh.wgsl`
/// pipeline and unit-mesh VBO/IBO via [`pipelines::ScenePipelineCache`].
pub(super) struct MeshGpu {
    pub(super) pipeline: MeshPipeline,
    pub(super) frame_bg: wgpu::BindGroup,
}

pub struct GlyphRenderer {
    /// For the pooled targets and per-format composite pipelines created on demand.
    pub(super) device: wgpu::Device,
    /// Shared Derived pipeline cache & 3-bind-group `FieldLayouts`.
    pub(super) pipelines: Arc<Mutex<DerivedPipelines>>,
    /// Shared per-`DerivedPipelines` helper shader/pipeline cache.
    pub(super) scene_cache: Arc<pipelines::ScenePipelineCache>,
    /// Shared `@group(1)` glyph + sparse colour-emoji GPU atlas.
    pub(super) shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    /// Cloned handle to the cached normal glyph pipeline (`POOL_FORMAT` + `DEPTH_FORMAT`).
    pub(super) normal_pipeline: wgpu::RenderPipeline,
    /// Ground/sky environment pass, lazily initialized only when `frame.env.is_some()`.
    pub(super) environment: Option<EnvironmentGpu>,
    /// The far-LOD backdrop pass (`None` without the cull, `--no-cull`).
    pub(super) backdrops: Option<BackdropGpu>,
    /// The library's page-face instances (`None` without page faces).
    pub(super) face_instances: Option<wgpu::Buffer>,
    /// The library's bounding regions (`None` without them).
    pub(super) regions: Option<RegionsGpu>,
    /// The glyph field's draw: device copy of its host blocks and tables,
    /// synced via dirty sub-ranges before every frame's passes.
    pub(super) field: Box<dyn GlyphFieldGpu>,
    /// `@group(0)` frame/scene bind group (`camera`, `params`, `groups`, `clip_boxes`).
    pub(super) frame_bg: wgpu::BindGroup,
    /// The 112 B frame uniform (`FrameData::uniform`), written every frame.
    pub(super) camera_buf: wgpu::Buffer,
    /// The 48 B glyph `FieldParams` (`FrameData::params`) and the generation it holds.
    pub(super) params_buf: wgpu::Buffer,
    pub(super) params_uploaded: Cell<u64>,
    /// The group table (96 B rows), sized dynamically (`min 256` rows, grows on demand).
    pub(super) group_buf: wgpu::Buffer,
    /// Allocated capacity of `group_buf` in `GroupRow` elements (always synced to `params_buf.max_groups`).
    pub(super) group_buf_cap: usize,
    /// Oriented 3D clip boxes storage buffer (minimum 1×64 B identity matrix).
    pub(super) clip_boxes_buf: wgpu::Buffer,
    /// Scene-mesh / page-face draw state, lazily initialized on first mesh or page face.
    pub(super) mesh_gpu: Option<MeshGpu>,
    /// Stage L (L3/L4): pooled target, lazy selection mask/tint, and per-format composite cache.
    pub(super) composite: CompositeState,
}

impl GlyphRenderer {
    /// Standalone constructor: promotes `scene`'s host `EngineAtlas` lazily once into
    /// shared `Arc<Mutex<DerivedPipelines>>` + `Arc<Mutex<SharedGlyphAtlas>>` (or reuses
    /// them if already shared/promoted), then delegates to [`Self::new_shared`].
    pub fn new(ctx: &GpuContext, color_format: wgpu::TextureFormat, scene: &GlyphScene) -> Self {
        let (pipelines, shared_atlas) = {
            let mut guard = scene.atlas_owner.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *guard {
                SceneAtlasOwner::Shared { pipelines, atlas } => {
                    (Arc::clone(pipelines), Arc::clone(atlas))
                }
                SceneAtlasOwner::Host(slot) => {
                    let engine_atlas = slot
                        .take()
                        .expect("GlyphScene host atlas already consumed without promotion");
                    let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&ctx.device)));
                    let shared_atlas = {
                        let pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
                        Arc::new(Mutex::new(engine_atlas.into_shared(
                            &ctx.device,
                            &ctx.queue,
                            pl.layouts(),
                        )))
                    };
                    *guard = SceneAtlasOwner::Shared {
                        pipelines: Arc::clone(&pipelines),
                        atlas: Arc::clone(&shared_atlas),
                    };
                    (pipelines, shared_atlas)
                }
            }
        };
        Self::new_shared(ctx, color_format, scene, pipelines, shared_atlas)
    }

    /// Shared-host constructor: builds a lightweight renderer over `scene` sharing an
    /// existing `Arc<Mutex<DerivedPipelines>>` and `Arc<Mutex<SharedGlyphAtlas>>`.
    ///
    /// Performs zero per-renderer atlas creation/upload and shares compiled helper
    /// shaders/pipelines (`cull.wgsl`, `composite.wgsl`, `mesh.wgsl`, `environment.wgsl`,
    /// `library_regions.wgsl`) through the per-`DerivedPipelines` `ScenePipelineCache`.
    /// Helper pipelines (`EnvironmentGpu`, `MeshPipeline`, `PipeMode::Mask` + `SelectionFx`,
    /// non-`POOL_FORMAT` composite pipelines) are built lazily on first use.
    ///
    /// After uploading the scene's `DerivedField` blocks to GPU storage and marking them
    /// clean, this constructor releases the clean host CPU slot blocks unless
    /// [`GlyphScene::set_retain_host_blocks`] was enabled (e.g. when multiple renderers
    /// attach to the same [`GlyphScene`] or host blocks are read on the CPU post-upload).
    pub fn new_shared(
        ctx: &GpuContext,
        color_format: wgpu::TextureFormat,
        scene: &GlyphScene,
        pipelines: Arc<Mutex<DerivedPipelines>>,
        shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    ) -> Self {
        let t0 = std::time::Instant::now();
        let device = &ctx.device;
        let scene_cache = pipelines::scene_pipeline_cache_for(device, &pipelines);

        // Size the group table dynamically from the live row count (`min 256` = 24 KiB)
        // and grow on demand in `encode_frame` if verbs allocate beyond `group_buf_cap`.
        let mut params = scene.params.get();
        let group_buf_cap = (params.max_groups as usize)
            .max(scene.nodes.len())
            .next_power_of_two()
            .max(super::setup::MIN_GROUP_BUF_CAPACITY);
        params.max_groups = group_buf_cap as u32;
        let group_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("group table"),
            size: (group_buf_cap * std::mem::size_of::<GroupRow>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        ctx.queue
            .write_buffer(&group_buf, 0, bytemuck::cast_slice(&scene.nodes.rows()));

        let camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame uniform"),
            size: std::mem::size_of::<FrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let params_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("glyph field params"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let clip_boxes_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("glyph clip boxes (identity)"),
            contents: bytemuck::cast_slice(&IDENTITY_CLIP_BOX),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });

        // Lock ordering invariant: ALWAYS lock `pipelines` before `shared_atlas`.
        let footprint = ctx.profile.glyph_footprint();
        let (normal_pipeline, frame_bg, field, freed_host_bytes, atlas_slots, atlas_bytes) = {
            let mut pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            let normal_targets =
                FieldTargets::scene(POOL_FORMAT, DEPTH_FORMAT, SCENE_SAMPLE_COUNT, footprint);
            let normal_pipeline = pl.pipeline(device, normal_targets, None).clone();

            let frame_bg = pl.layouts().create_frame_bind_group(
                device,
                "glyph scene frame bg (g0)",
                &FieldFrameResources {
                    camera: &camera_buf,
                    params: &params_buf,
                    groups: &group_buf,
                    clip_boxes: &clip_boxes_buf,
                },
            );

            let wait_limit = glyph_config::settings().gpu.wait_limit();
            let field: Box<dyn GlyphFieldGpu> = match scene.field.mode() {
                GlyphFieldMode::Derived => Box::new(DerivedFieldGpu::new_with_layouts(
                    device,
                    &ctx.queue,
                    &*scene.field,
                    pl.layouts(),
                    wait_limit,
                )),
            };
            // Release clean host slot blocks immediately after GPU upload (before
            // atlas sync / target allocations) so steady-state and peak CPU RSS do
            // not double-buffer the field in RAM; sparse post-upload edits still
            // flow directly to GPU buffers via `ReleasedPatch`.
            let freed_host_bytes = if scene.retain_host_blocks {
                0
            } else {
                scene.release_clean_host_blocks()
            };

            let (atlas_slots, atlas_bytes) = {
                let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                let _ = atlas.sync(device, &ctx.queue, pl.layouts());
                (atlas.font_atlas().slot_count(), atlas.gpu_bytes())
            };

            (
                normal_pipeline,
                frame_bg,
                field,
                freed_host_bytes,
                atlas_slots,
                atlas_bytes,
            )
        };

        log::info!(
            "shared glyph atlas bound: {} slots, {:.2} MiB VRAM",
            atlas_slots,
            atlas_bytes as f64 / (1 << 20) as f64,
        );

        let face_instances = scene.library_faces.as_ref().map(|f| f.buffer(device));
        let regions = scene
            .library_regions
            .as_ref()
            .map(|r| RegionsGpu::new(device, &camera_buf, POOL_FORMAT, r, &scene_cache));
        let backdrops = scene.cull.as_ref().map(|c| {
            BackdropGpu::new(
                device,
                POOL_FORMAT,
                DEPTH_FORMAT,
                &camera_buf,
                c.segments.len() as u32,
                &scene_cache,
            )
        });
        let composite =
            pipelines::build_composite_state(device, color_format, Arc::clone(&scene_cache));
        log::info!(
            "renderer: field upload, pipelines and tables {:.3}s ({} chunk(s), {} MiB binding limit, {} group cap, {:.2} MiB host slots released)",
            t0.elapsed().as_secs_f64(),
            scene.field.chunk_count(),
            device.limits().max_storage_buffer_binding_size >> 20,
            group_buf_cap,
            freed_host_bytes as f64 / (1 << 20) as f64,
        );

        Self {
            device: device.clone(),
            pipelines,
            scene_cache,
            shared_atlas,
            normal_pipeline,
            environment: None,
            backdrops,
            face_instances,
            regions,
            field,
            frame_bg,
            camera_buf,
            params_buf,
            params_uploaded: Cell::new(scene.params_generation.get()),
            group_buf,
            group_buf_cap,
            clip_boxes_buf,
            mesh_gpu: None,
            composite,
        }
    }

    /// Borrow the shared `@group(1)` GPU glyph + sparse emoji atlas.
    #[inline]
    pub fn shared_atlas(&self) -> &Arc<Mutex<SharedGlyphAtlas>> {
        &self.shared_atlas
    }

    /// Borrow the shared Derived pipeline cache and 3-bind-group layouts.
    #[inline]
    pub fn shared_pipelines(&self) -> &Arc<Mutex<DerivedPipelines>> {
        &self.pipelines
    }

    /// Number of composite target-format pipelines currently cached.
    #[inline]
    pub fn composite_pipeline_count(&self) -> usize {
        self.composite.pipelines.len()
    }

    /// Current allocated capacity of the GPU `group_buf` in `GroupRow` elements.
    #[inline]
    pub fn group_buf_capacity(&self) -> usize {
        self.group_buf_cap
    }

    /// Whether the lazy ground/sky `EnvironmentGpu` has been initialized on this renderer.
    #[inline]
    pub fn has_environment_gpu(&self) -> bool {
        self.environment.is_some()
    }

    /// Whether the lazy scene-mesh / page-face pipeline has been initialized on this renderer.
    #[inline]
    pub fn has_mesh_gpu(&self) -> bool {
        self.mesh_gpu.is_some()
    }

    /// Whether the lazy selection mask/tint pipelines (`PipeMode::Mask` + `fs_tint`)
    /// have been initialized on this renderer.
    #[inline]
    pub fn has_selection_fx(&self) -> bool {
        self.composite.selection_fx.is_some()
    }

    /// Whether the current `ViewTarget` has allocated its lazy ping-pong tint color
    /// target (`color_b`) and `Rgba8Unorm` selection mask texture.
    #[inline]
    pub fn has_selection_targets(&self) -> bool {
        self.composite
            .target
            .as_ref()
            .is_some_and(|vt| vt.selection.is_some())
    }

    /// Total helper WGSL shader modules compiled in this renderer's shared pipeline cache.
    #[inline]
    pub fn helper_shader_compile_count(&self) -> usize {
        self.scene_cache.shader_compile_count()
    }

    /// Total helper render pipelines built in this renderer's shared pipeline cache.
    #[inline]
    pub fn helper_pipeline_build_count(&self) -> usize {
        self.scene_cache.pipeline_build_count()
    }

    /// Bytes uploaded to the far-LOD backdrop instance buffer during the most recent frame
    /// (`0` on stationary views where the backdrop payload did not change).
    #[inline]
    pub fn last_backdrop_upload_bytes(&self) -> u64 {
        self.backdrops
            .as_ref()
            .map_or(0, super::cull::BackdropGpu::last_upload_bytes)
    }
}
