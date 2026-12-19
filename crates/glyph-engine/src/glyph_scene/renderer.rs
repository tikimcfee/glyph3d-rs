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

use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};

use glyph_field::{FieldFrameResources, FieldTargets, GlyphFieldGpu, GlyphFieldMode, PipeMode};
use glyph_field_derived::{DerivedFieldGpu, DerivedPipelines};
use glyph_gpu::gpu::GpuContext;
use glyph_scene_data::{FrameUniform, GroupRow};
use glyph_text::SharedGlyphAtlas;
use wgpu::util::DeviceExt;

use super::cull::BackdropGpu;
use super::environment::EnvironmentGpu;
use super::mesh::MeshPipeline;
use super::regions::RegionsGpu;
use super::target::{CompositeState, MASK_FORMAT, POOL_FORMAT, SCENE_SAMPLE_COUNT};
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

pub struct GlyphRenderer {
    /// For the pooled targets and per-format composite pipelines created on demand.
    pub(super) device: wgpu::Device,
    /// Shared Derived pipeline cache & 3-bind-group `FieldLayouts`.
    pub(super) pipelines: Arc<Mutex<DerivedPipelines>>,
    /// Shared `@group(1)` glyph + sparse colour-emoji GPU atlas.
    pub(super) shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    /// Cloned handle to the cached normal glyph pipeline (`POOL_FORMAT` + `DEPTH_FORMAT`).
    pub(super) normal_pipeline: wgpu::RenderPipeline,
    pub(super) environment: EnvironmentGpu,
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
    /// The group table (96 B rows), written by the frame's runs.
    pub(super) group_buf: wgpu::Buffer,
    /// Oriented 3D clip boxes storage buffer (minimum 1×64 B identity matrix).
    pub(super) _clip_boxes_buf: wgpu::Buffer,
    pub(super) mesh_pipeline: RefCell<MeshPipeline>,
    pub(super) mesh_frame_bg: wgpu::BindGroup,
    /// Stage L (L3/L4): pooled target, selection mask/tint, and per-format composite cache.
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
    /// Performs zero per-renderer atlas creation/upload and zero shader recompilation.
    /// Composite pipelines are cached lazily per target `wgpu::TextureFormat` so one
    /// renderer can serve both onscreen swapchain targets and offscreen capture targets.
    pub fn new_shared(
        ctx: &GpuContext,
        color_format: wgpu::TextureFormat,
        scene: &GlyphScene,
        pipelines: Arc<Mutex<DerivedPipelines>>,
        shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    ) -> Self {
        let t0 = std::time::Instant::now();
        let device = &ctx.device;

        // The group table, sized for every row a verb may allocate, holding
        // the rows as they are now (`GroupNodes` starts them sent).
        let params = scene.params.get();
        let group_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("group table"),
            size: (params.max_groups as usize * std::mem::size_of::<GroupRow>()) as u64,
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

        let mesh_frame_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mesh frame bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let mesh_frame_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mesh frame bg"),
            layout: &mesh_frame_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buf.as_entire_binding(),
            }],
        });
        let mesh_pipeline = RefCell::new(MeshPipeline::new(device, POOL_FORMAT, &mesh_frame_bgl));

        // Lock ordering invariant: ALWAYS lock `pipelines` before `shared_atlas`.
        let footprint = ctx.profile.glyph_footprint();
        let (normal_pipeline, mask_pipeline, frame_bg, field, atlas_slots, atlas_bytes) = {
            let mut pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            let normal_targets =
                FieldTargets::scene(POOL_FORMAT, DEPTH_FORMAT, SCENE_SAMPLE_COUNT, footprint);
            let normal_pipeline = pl.pipeline(device, normal_targets, None).clone();
            let mask_targets =
                FieldTargets::flat(MASK_FORMAT, SCENE_SAMPLE_COUNT, footprint, PipeMode::Mask);
            let mask_pipeline = pl.pipeline(device, mask_targets, None).clone();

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

            let (atlas_slots, atlas_bytes) = {
                let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                let _ = atlas.sync(device, &ctx.queue, pl.layouts());
                (atlas.font_atlas().slot_count(), atlas.gpu_bytes())
            };

            (
                normal_pipeline,
                mask_pipeline,
                frame_bg,
                field,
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
            .map(|r| RegionsGpu::new(device, &camera_buf, POOL_FORMAT, r));
        let backdrops = scene.cull.as_ref().map(|c| {
            BackdropGpu::new(
                device,
                POOL_FORMAT,
                DEPTH_FORMAT,
                &camera_buf,
                c.segments.len() as u32,
            )
        });
        let composite = pipelines::build_composite_state(device, color_format, Some(mask_pipeline));
        log::info!(
            "renderer: field upload, pipelines and tables {:.3}s ({} chunk(s), {} MiB binding limit)",
            t0.elapsed().as_secs_f64(),
            scene.field.chunk_count(),
            device.limits().max_storage_buffer_binding_size >> 20,
        );

        Self {
            device: device.clone(),
            pipelines,
            shared_atlas,
            normal_pipeline,
            environment: EnvironmentGpu::new(device, DEPTH_FORMAT),
            backdrops,
            face_instances,
            regions,
            field,
            frame_bg,
            camera_buf,
            params_buf,
            params_uploaded: Cell::new(scene.params_generation.get()),
            group_buf,
            _clip_boxes_buf: clip_boxes_buf,
            mesh_pipeline,
            mesh_frame_bg,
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
}
