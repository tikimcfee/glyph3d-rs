//! Stage L — shared per-device helper shader & pipeline cache (`ScenePipelineCache`)
//! and composite state setup (pool → driver view, selection tint).
//!
//! Keyed weakly on each host's `Arc<Mutex<DerivedPipelines>>` so every `GlyphRenderer::new_shared`
//! sharing a `DerivedPipelines` reuses compiled helper shaders (`mesh.wgsl`, `cull.wgsl`,
//! `composite.wgsl`, `environment.wgsl`, `library_regions.wgsl`), static unit-mesh VBO/IBO,
//! and render pipelines with zero redundant WGSL compilation or device-lifetime leaks.
//!
//! Helper pipelines (`EnvironmentGpu`, `MeshPipeline`, `PipeMode::Mask` + `SelectionFx`,
//! non-`POOL_FORMAT` composite pipelines) are built lazily on first use. Pipelines pass
//! `cache: None` so Vulkan drivers use their persistent on-disk shader cache across
//! processes (passing an empty unpersisted `VkPipelineCache` regresses first-scene init
//! by ~1 ms on NVIDIA Vulkan), while in-process reuse is served directly by the cached
//! `wgpu::RenderPipeline` handles here and in `DerivedPipelines`.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use glyph_field_derived::DerivedPipelines;
use glyph_scene_data::{MeshInstance, MeshVertex, RegionInstance};
use wgpu::util::DeviceExt;

use super::target::{CompositeState, SelectionFx, POOL_FORMAT, SCENE_SAMPLE_COUNT};

/// Static quad + cube unit-mesh geometry & cached pipeline shared across all renderers
/// attached to one [`ScenePipelineCache`].
#[derive(Clone)]
pub(super) struct MeshSharedHandle {
    pub(super) frame_bgl: wgpu::BindGroupLayout,
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(super) vertex_buffer: wgpu::Buffer,
    pub(super) index_buffer: wgpu::Buffer,
    pub(super) quad_indices: Range<u32>,
    pub(super) cube_indices: Range<u32>,
}

struct SharedSelectionTint {
    tint_bgl: wgpu::BindGroupLayout,
    tint_pipeline: wgpu::RenderPipeline,
    tint_buf: wgpu::Buffer,
}

struct SharedBackdrop {
    shader: wgpu::ShaderModule,
    bgl: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    pipelines: HashMap<(wgpu::TextureFormat, wgpu::TextureFormat), wgpu::RenderPipeline>,
}

struct SharedMesh {
    frame_bgl: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    quad_indices: Range<u32>,
    cube_indices: Range<u32>,
}

struct SharedEnvironment {
    shader: wgpu::ShaderModule,
    bgl: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

struct SharedRegions {
    shader: wgpu::ShaderModule,
    bgl: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

#[derive(Default)]
struct ScenePipelineCacheInner {
    shader_compiles: usize,
    pipeline_builds: usize,
    composite_shader: Option<wgpu::ShaderModule>,
    composite_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    selection_tint: Option<SharedSelectionTint>,
    backdrop: Option<SharedBackdrop>,
    mesh: Option<SharedMesh>,
    environment: Option<SharedEnvironment>,
    regions: Option<SharedRegions>,
}

/// Shared per-`DerivedPipelines` helper shader/pipeline cache.
///
/// Immutable composite layouts and sampler live outside the inner `Mutex` so hot
/// paths (`ViewTarget::new`, `encode_frame`) never lock the cache.
pub(super) struct ScenePipelineCache {
    pub(super) composite_bgl: wgpu::BindGroupLayout,
    pub(super) composite_pl: wgpu::PipelineLayout,
    pub(super) composite_sampler: wgpu::Sampler,
    inner: Mutex<ScenePipelineCacheInner>,
}

type RegistryEntry = (Weak<Mutex<DerivedPipelines>>, Arc<ScenePipelineCache>);

static SCENE_PIPELINE_REGISTRY: OnceLock<Mutex<Vec<RegistryEntry>>> = OnceLock::new();

/// Fetch or create the [`ScenePipelineCache`] associated with `pipelines`.
///
/// Entries are keyed by `Weak<Mutex<DerivedPipelines>>` and dead entries are pruned on
/// lookup, so tearing down a `DerivedPipelines` releases all cached GPU resources cleanly.
pub(super) fn scene_pipeline_cache_for(
    device: &wgpu::Device,
    pipelines: &Arc<Mutex<DerivedPipelines>>,
) -> Arc<ScenePipelineCache> {
    let needle = Arc::downgrade(pipelines);
    let registry = SCENE_PIPELINE_REGISTRY.get_or_init(|| Mutex::new(Vec::new()));
    let mut entries = registry.lock().unwrap_or_else(|e| e.into_inner());
    entries.retain(|(weak, _)| weak.strong_count() > 0);
    if let Some((_, existing)) = entries.iter().find(|(weak, _)| Weak::ptr_eq(weak, &needle)) {
        return Arc::clone(existing);
    }
    let created = Arc::new(ScenePipelineCache::new(device));
    entries.push((needle, Arc::clone(&created)));
    created
}

impl ScenePipelineCache {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let composite_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("composite bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let composite_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("composite pl"),
            bind_group_layouts: &[Some(&composite_bgl)],
            immediate_size: 0,
        });
        let composite_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("composite sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            composite_bgl,
            composite_pl,
            composite_sampler,
            inner: Mutex::new(ScenePipelineCacheInner::default()),
        }
    }

    /// Total helper WGSL shader modules compiled in this cache (`mesh`, `cull`,
    /// `composite`, `environment`, `library_regions`).
    #[inline]
    pub(super) fn shader_compile_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shader_compiles
    }

    /// Total helper render pipelines built in this cache.
    #[inline]
    pub(super) fn pipeline_build_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pipeline_builds
    }

    fn ensure_composite_shader<'a>(
        inner: &'a mut ScenePipelineCacheInner,
        device: &wgpu::Device,
    ) -> &'a wgpu::ShaderModule {
        if inner.composite_shader.is_none() {
            inner.shader_compiles += 1;
            inner.composite_shader =
                Some(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("composite.wgsl"),
                    source: wgpu::ShaderSource::Wgsl(
                        include_str!("../../shaders/composite.wgsl").into(),
                    ),
                }));
        }
        inner
            .composite_shader
            .as_ref()
            .expect("composite shader initialized")
    }

    /// Fetch or lazily build the cached fullscreen composite pipeline for `color_format`.
    pub(super) fn composite_pipeline(
        &self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pipe) = inner.composite_pipelines.get(&color_format) {
            return pipe.clone();
        }
        let shader = Self::ensure_composite_shader(&mut inner, device).clone();
        let pipe = build_composite_pipeline(device, &shader, &self.composite_pl, color_format);
        inner.pipeline_builds += 1;
        inner.composite_pipelines.insert(color_format, pipe.clone());
        pipe
    }

    /// Fetch or lazily build the cached selection tint pipeline, bind-group layout,
    /// and static tint uniform buffer (`composite.wgsl::fs_tint`).
    pub(super) fn selection_tint(
        &self,
        device: &wgpu::Device,
    ) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout, wgpu::Buffer) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = &inner.selection_tint {
            return (
                st.tint_pipeline.clone(),
                st.tint_bgl.clone(),
                st.tint_buf.clone(),
            );
        }
        let shader = Self::ensure_composite_shader(&mut inner, device).clone();
        let tint_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tint bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let tint_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tint pl"),
            bind_group_layouts: &[Some(&tint_bgl)],
            immediate_size: 0,
        });
        let tint_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("selection tint pipeline"),
            layout: Some(&tint_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_tint"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: POOL_FORMAT,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let tint_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("selection tint"),
            contents: bytemuck::cast_slice(&[glyph_config::settings().glyph_scene.selection_tint]),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        inner.pipeline_builds += 1;
        let result = (tint_pipeline.clone(), tint_bgl.clone(), tint_buf.clone());
        inner.selection_tint = Some(SharedSelectionTint {
            tint_bgl,
            tint_pipeline,
            tint_buf,
        });
        result
    }

    /// Fetch or lazily build the cached far-LOD backdrop layout and pipeline (`cull.wgsl`).
    pub(super) fn backdrop_pipeline(
        &self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: wgpu::TextureFormat,
    ) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (color_format, depth_format);
        if inner.backdrop.is_none() {
            inner.shader_compiles += 1;
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("cull.wgsl"),
                source: wgpu::ShaderSource::Wgsl(include_str!("../../shaders/cull.wgsl").into()),
            });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("backdrop bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("backdrop pl"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            inner.backdrop = Some(SharedBackdrop {
                shader,
                bgl,
                layout,
                pipelines: HashMap::new(),
            });
        }

        let needs_build = !inner
            .backdrop
            .as_ref()
            .expect("backdrop initialized")
            .pipelines
            .contains_key(&key);
        if needs_build {
            let bd = inner.backdrop.as_mut().expect("backdrop initialized");
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("backdrop pipeline"),
                layout: Some(&bd.layout),
                vertex: wgpu::VertexState {
                    module: &bd.shader,
                    entry_point: Some("vs_backdrop"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &bd.shader,
                    entry_point: Some("fs_backdrop"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: color_format,
                        blend: Some(wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: depth_format,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: Default::default(),
                    bias: wgpu::DepthBiasState {
                        constant: -100,
                        slope_scale: -1.5,
                        clamp: 0.0,
                    },
                }),
                multisample: wgpu::MultisampleState {
                    count: SCENE_SAMPLE_COUNT,
                    ..Default::default()
                },
                multiview_mask: None,
                cache: None,
            });
            bd.pipelines.insert(key, pipeline);
            inner.pipeline_builds += 1;
        }
        let bd = inner.backdrop.as_ref().expect("backdrop initialized");
        (bd.bgl.clone(), bd.pipelines[&key].clone())
    }

    /// Fetch or lazily build the cached unit-mesh shader, static VBO/IBO, and pipeline (`mesh.wgsl`).
    pub(super) fn mesh_shared(
        &self,
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
    ) -> MeshSharedHandle {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.mesh.is_none() {
            inner.shader_compiles += 1;
            let frame_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("mesh.wgsl"),
                source: wgpu::ShaderSource::Wgsl(include_str!("../../shaders/mesh.wgsl").into()),
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("mesh pipeline layout"),
                bind_group_layouts: &[Some(&frame_bgl)],
                immediate_size: 0,
            });
            let (vertex_buffer, index_buffer, quad_indices, cube_indices) =
                super::mesh::create_unit_mesh_buffers(device);
            inner.mesh = Some(SharedMesh {
                frame_bgl,
                shader,
                layout,
                pipelines: HashMap::new(),
                vertex_buffer,
                index_buffer,
                quad_indices,
                cube_indices,
            });
        }

        let needs_build = !inner
            .mesh
            .as_ref()
            .expect("mesh initialized")
            .pipelines
            .contains_key(&target_format);
        if needs_build {
            let m = inner.mesh.as_mut().expect("mesh initialized");
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("mesh pipeline"),
                layout: Some(&m.layout),
                vertex: wgpu::VertexState {
                    module: &m.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[
                        Some(wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<MeshVertex>() as wgpu::BufferAddress,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &wgpu::vertex_attr_array![
                                0 => Float32x3,
                                1 => Float32x3,
                                2 => Float32x2,
                            ],
                        }),
                        Some(wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<MeshInstance>()
                                as wgpu::BufferAddress,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &wgpu::vertex_attr_array![
                                3 => Float32x4,
                                4 => Float32x4,
                                5 => Float32x4,
                                6 => Float32x4,
                                7 => Float32x4,
                            ],
                        }),
                    ],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &m.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: target_format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: Some(wgpu::Face::Back),
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState {
                        constant: -50,
                        slope_scale: -1.0,
                        clamp: 0.0,
                    },
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            m.pipelines.insert(target_format, pipeline);
            inner.pipeline_builds += 1;
        }
        let m = inner.mesh.as_ref().expect("mesh initialized");
        MeshSharedHandle {
            frame_bgl: m.frame_bgl.clone(),
            pipeline: m.pipelines[&target_format].clone(),
            vertex_buffer: m.vertex_buffer.clone(),
            index_buffer: m.index_buffer.clone(),
            quad_indices: m.quad_indices.clone(),
            cube_indices: m.cube_indices.clone(),
        }
    }

    /// Fetch or lazily build the cached ground/sky environment layout and pipeline (`environment.wgsl`).
    pub(super) fn environment_pipeline(
        &self,
        device: &wgpu::Device,
        depth_format: wgpu::TextureFormat,
    ) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.environment.is_none() {
            inner.shader_compiles += 1;
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("environment.wgsl"),
                source: wgpu::ShaderSource::Wgsl(
                    include_str!("../../shaders/environment.wgsl").into(),
                ),
            });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("environment bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("environment pl"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            inner.environment = Some(SharedEnvironment {
                shader,
                bgl,
                layout,
                pipelines: HashMap::new(),
            });
        }

        let needs_build = !inner
            .environment
            .as_ref()
            .expect("environment initialized")
            .pipelines
            .contains_key(&depth_format);
        if needs_build {
            let env = inner.environment.as_mut().expect("environment initialized");
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("environment pipeline"),
                layout: Some(&env.layout),
                vertex: wgpu::VertexState {
                    module: &env.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &env.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: POOL_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: depth_format,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState {
                    count: SCENE_SAMPLE_COUNT,
                    ..Default::default()
                },
                multiview_mask: None,
                cache: None,
            });
            env.pipelines.insert(depth_format, pipeline);
            inner.pipeline_builds += 1;
        }
        let env = inner.environment.as_ref().expect("environment initialized");
        (env.bgl.clone(), env.pipelines[&depth_format].clone())
    }

    /// Fetch or lazily build the cached library-regions layout and pipeline (`library_regions.wgsl`).
    pub(super) fn regions_pipeline(
        &self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
    ) -> (wgpu::BindGroupLayout, wgpu::RenderPipeline) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.regions.is_none() {
            inner.shader_compiles += 1;
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("library_regions.wgsl"),
                source: wgpu::ShaderSource::Wgsl(
                    include_str!("../../shaders/library_regions.wgsl").into(),
                ),
            });
            let uniform =
                |binding: u32, visibility: wgpu::ShaderStages| wgpu::BindGroupLayoutEntry {
                    binding,
                    visibility,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                };
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("library regions render bgl"),
                entries: &[
                    uniform(0, wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
                    uniform(4, wgpu::ShaderStages::VERTEX),
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("library regions render pl"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            inner.regions = Some(SharedRegions {
                shader,
                bgl,
                layout,
                pipelines: HashMap::new(),
            });
        }

        let needs_build = !inner
            .regions
            .as_ref()
            .expect("regions initialized")
            .pipelines
            .contains_key(&color_format);
        if needs_build {
            let reg = inner.regions.as_mut().expect("regions initialized");
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("library regions"),
                layout: Some(&reg.layout),
                vertex: wgpu::VertexState {
                    module: &reg.shader,
                    entry_point: Some("vs_region"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<RegionInstance>() as wgpu::BufferAddress,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &wgpu::vertex_attr_array![
                            0 => Float32x4,
                            1 => Float32x4,
                            2 => Float32x4,
                            3 => Float32x4
                        ],
                    })],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &reg.shader,
                    entry_point: Some("fs_region"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: color_format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            reg.pipelines.insert(color_format, pipeline);
            inner.pipeline_builds += 1;
        }
        let reg = inner.regions.as_ref().expect("regions initialized");
        (reg.bgl.clone(), reg.pipelines[&color_format].clone())
    }
}

/// Build one fullscreen composite pipeline targeting `color_format`.
fn build_composite_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    color_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("composite pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[], // fullscreen triangle from vertex_index
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_format,
                // Exact-overwrite passthrough — NOT a blend.
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

/// Stage L (L3): the composite machinery (persistent half), sharing compiled helper
/// pipelines through `scene_cache` and lazily building `SelectionFx` on first selection.
pub(super) fn build_composite_state(
    device: &wgpu::Device,
    color_format: wgpu::TextureFormat,
    scene_cache: Arc<ScenePipelineCache>,
) -> CompositeState {
    let mut pipelines = HashMap::new();
    if color_format != POOL_FORMAT {
        pipelines.insert(
            color_format,
            scene_cache.composite_pipeline(device, color_format),
        );
    }
    CompositeState {
        scene_cache,
        pipelines,
        target: None,
        selection_fx: None,
    }
}

/// Build [`SelectionFx`] lazily on first non-empty selection, using `mask_pipeline` from
/// `DerivedPipelines` and the shared cached tint pipeline from `scene_cache`.
pub(super) fn build_selection_fx(
    device: &wgpu::Device,
    scene_cache: &ScenePipelineCache,
    mask_pipeline: wgpu::RenderPipeline,
) -> SelectionFx {
    let (tint_pipeline, tint_bgl, tint_buf) = scene_cache.selection_tint(device);
    SelectionFx {
        mask_pipeline,
        tint_pipeline,
        tint_bgl,
        tint_buf,
    }
}
