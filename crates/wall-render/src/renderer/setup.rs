//! Building a [`WallRenderer`]: buffers, bind group layouts and the first pipelines.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{mpsc, Arc};

use wgpu::util::DeviceExt;

use crate::glyphs::GlyphSource;
use crate::labels::LabelGlyphGpu;
use crate::paper::WallPaperUniform;
use crate::shapes::{ShapeFrameUniform, ShapeGpu};

use super::cursor::CursorBlinkState;
use super::frame::WallFrameUniform;
use super::pipelines::{
    build_cell_pipelines, build_paper_pipeline, build_shape_pipelines, load_wall_wgsl,
};
use super::shader_watch::ShaderWatcher;
use super::{WallRenderer, WallStyle};

pub(super) fn make_shared_bg(
    device: &wgpu::Device,
    shared_bgl: &wgpu::BindGroupLayout,
    frame_buf: &wgpu::Buffer,
    glyphs: &GlyphSource,
    emoji_sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wall shared bg"),
        layout: shared_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: frame_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(glyphs.banded_glyphmap_view()),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(glyphs.banded_curves_view()),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(glyphs.emoji_view()),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(emoji_sampler),
            },
        ],
    })
}

impl WallRenderer {
    pub(super) fn new_internal(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        adapter: Option<&wgpu::Adapter>,
        emoji_sheet: &Path,
        color_format: wgpu::TextureFormat,
        mut style: WallStyle,
        deferred_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let glyphs = GlyphSource::new(device, queue, emoji_sheet);
        let metrics = glyphs.cell_metrics();
        glyphs.apply_line_metrics(&mut style);

        let pipeline_cache = adapter.and_then(|a| crate::startup::open_pipeline_cache(device, a));
        let cache_ref = pipeline_cache.as_ref().map(|(c, _)| c.as_ref());
        // Arm the event-driven shader watcher before loading initial WGSL so any edit saved
        // during startup is never missed.
        let shader_watcher = ShaderWatcher::from_env(deferred_wake.clone());

        let paper_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall paper uniform"),
            size: std::mem::size_of::<WallPaperUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let paper_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall paper bgl"),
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
        let paper_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wall paper bg"),
            layout: &paper_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: paper_buf.as_entire_binding(),
            }],
        });
        let (paper_pl, paper_pipeline) = {
            let _s = crate::startup::span("pipeline_paper");
            let paper_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("wall_paper.wgsl"),
                source: wgpu::ShaderSource::Wgsl(load_wall_wgsl(
                    "wall_paper.wgsl",
                    include_str!("../../shaders/wall_paper.wgsl"),
                )),
            });
            let paper_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("wall paper pl"),
                bind_group_layouts: &[Some(&paper_bgl)],
                immediate_size: 0,
            });
            let paper_pipeline =
                build_paper_pipeline(device, &paper_pl, &paper_shader, color_format, cache_ref);
            (paper_pl, paper_pipeline)
        };

        let shape_frame_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall shape frame uniform"),
            size: std::mem::size_of::<ShapeFrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shapes_cap = 64usize;
        let shapes_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall shapes instances"),
            size: (shapes_cap * std::mem::size_of::<ShapeGpu>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shapes_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall shapes bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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
        let shapes_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wall shapes bg"),
            layout: &shapes_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: shape_frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: shapes_buf.as_entire_binding(),
                },
            ],
        });
        let shape_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wall shapes pl"),
            bind_group_layouts: &[Some(&shapes_bgl)],
            immediate_size: 0,
        });

        let frame_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall frame uniform"),
            size: std::mem::size_of::<WallFrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let quad_index_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wall quad index buffer"),
            contents: bytemuck::cast_slice(&[0u16, 1, 2, 0, 2, 3]),
            usage: wgpu::BufferUsages::INDEX,
        });

        let emoji_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wall emoji sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        let shared_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall shared bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let shared_bg = make_shared_bg(device, &shared_bgl, &frame_buf, &glyphs, &emoji_sampler);

        let term_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall terminal bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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

        let cell_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wall cells pl"),
            bind_group_layouts: &[Some(&shared_bgl), Some(&term_bgl)],
            immediate_size: 0,
        });

        let labels_cap = 256usize;
        let labels_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall label glyphs"),
            size: (labels_cap * std::mem::size_of::<LabelGlyphGpu>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let labels_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall labels bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let labels_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wall labels bg"),
            layout: &labels_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 2,
                resource: labels_buf.as_entire_binding(),
            }],
        });
        let label_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wall labels pl"),
            bind_group_layouts: &[Some(&shared_bgl), Some(&labels_bgl)],
            immediate_size: 0,
        });

        let (shape_pipelines, pending_shapes, cell_pipelines, pending_cells) =
            if let Some(wake) = deferred_wake {
                let (stx, srx) = mpsc::channel();
                {
                    let dev = device.clone();
                    let pl = shape_pl.clone();
                    let cache = pipeline_cache.as_ref().map(|(c, _)| Arc::clone(c));
                    let wake_s = Arc::clone(&wake);
                    let _ = std::thread::Builder::new()
                        .name("wall-pipe-shapes".to_string())
                        .spawn(move || {
                            let _s = crate::startup::span("pipeline_shapes");
                            let shader = dev.create_shader_module(wgpu::ShaderModuleDescriptor {
                                label: Some("wall_shapes.wgsl"),
                                source: wgpu::ShaderSource::Wgsl(load_wall_wgsl(
                                    "wall_shapes.wgsl",
                                    include_str!("../../shaders/wall_shapes.wgsl"),
                                )),
                            });
                            let pipes = build_shape_pipelines(
                                &dev,
                                &pl,
                                &shader,
                                color_format,
                                cache.as_deref(),
                            );
                            let _ = stx.send(pipes);
                            wake_s();
                        });
                }
                let (ctx, crx) = mpsc::channel();
                {
                    let dev = device.clone();
                    let cpl = cell_pl.clone();
                    let lpl = label_pl.clone();
                    let cache = pipeline_cache.clone();
                    let wake_c = wake;
                    let _ = std::thread::Builder::new()
                        .name("wall-pipe-cells".to_string())
                        .spawn(move || {
                            let _s = crate::startup::span("pipeline_cells");
                            let shader = dev.create_shader_module(wgpu::ShaderModuleDescriptor {
                                label: Some("wall_cells.wgsl"),
                                source: wgpu::ShaderSource::Wgsl(load_wall_wgsl(
                                    "wall_cells.wgsl",
                                    include_str!("../../shaders/wall_cells.wgsl"),
                                )),
                            });
                            let pipes = build_cell_pipelines(
                                &dev,
                                &cpl,
                                &lpl,
                                &shader,
                                color_format,
                                cache.as_ref().map(|(c, _)| c.as_ref()),
                            );
                            if let Some((c, path)) = &cache {
                                crate::startup::save_pipeline_cache(c, path);
                            }
                            let _ = ctx.send(pipes);
                            wake_c();
                        });
                }
                (None, Some(srx), None, Some(crx))
            } else {
                let shape_pipes = {
                    let _s = crate::startup::span("pipeline_shapes");
                    let shape_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("wall_shapes.wgsl"),
                        source: wgpu::ShaderSource::Wgsl(load_wall_wgsl(
                            "wall_shapes.wgsl",
                            include_str!("../../shaders/wall_shapes.wgsl"),
                        )),
                    });
                    build_shape_pipelines(device, &shape_pl, &shape_shader, color_format, cache_ref)
                };
                let cell_pipes = {
                    let _s = crate::startup::span("pipeline_cells");
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("wall_cells.wgsl"),
                        source: wgpu::ShaderSource::Wgsl(load_wall_wgsl(
                            "wall_cells.wgsl",
                            include_str!("../../shaders/wall_cells.wgsl"),
                        )),
                    });
                    build_cell_pipelines(
                        device,
                        &cell_pl,
                        &label_pl,
                        &shader,
                        color_format,
                        cache_ref,
                    )
                };
                if let Some((c, path)) = &pipeline_cache {
                    crate::startup::save_pipeline_cache(c, path);
                }
                (Some(shape_pipes), None, Some(cell_pipes), None)
            };

        Self {
            glyphs,
            metrics,
            style,
            color_format,
            pipeline_cache,
            paper_buf,
            paper_bg,
            paper_pl,
            paper_pipeline,
            draw_paper: false,
            shape_frame_buf,
            shapes_bgl,
            shapes_buf,
            shapes_cap,
            shapes_bg,
            shape_pl,
            shape_pipelines,
            pending_shapes,
            frame_buf,
            quad_index_buf,
            shared_bgl,
            emoji_sampler,
            shared_bg,
            term_bgl,
            labels_bgl,
            labels_buf,
            labels_cap,
            labels_bg,
            cell_pl,
            label_pl,
            cell_pipelines,
            pending_cells,
            shader_watcher,
            terminals: HashMap::new(),
            pack_scratch: Vec::new(),
            shape_scratch: Vec::new(),
            label_scratch: Vec::new(),
            label_cache: super::LabelShapeCache::default(),
            draw_runs: Vec::new(),
            last_culled_terminals: 0,
            last_far_lod_terminals: 0,
            cursor_blink: CursorBlinkState::default(),
        }
    }
}
