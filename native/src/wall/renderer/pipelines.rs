//! The wall's render pipelines (paper, shapes, cells and labels) and how they land
//! when compiled in the background.

use std::borrow::Cow;
use std::path::Path;

use super::{WallRenderer, WALL_DEPTH_FORMAT};

pub(super) struct ShapePipelines {
    pub(super) opaque: wgpu::RenderPipeline,
    pub(super) blend: wgpu::RenderPipeline,
}

pub(super) struct CellPipelines {
    pub(super) panel: wgpu::RenderPipeline,
    pub(super) fill: wgpu::RenderPipeline,
    pub(super) ink: wgpu::RenderPipeline,
    pub(super) cursor: wgpu::RenderPipeline,
    pub(super) label: wgpu::RenderPipeline,
}

pub(super) fn build_paper_pipeline(
    device: &wgpu::Device,
    paper_pl: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    color_format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("wall paper pipeline"),
        layout: Some(paper_pl),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_paper"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_paper"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_format,
                blend: Some(PREMUL_BLEND),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: WALL_DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    })
}

pub(super) fn build_shape_pipelines(
    device: &wgpu::Device,
    shape_pl: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    color_format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> ShapePipelines {
    let make = |label: &str, depth_write: bool| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(shape_pl),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_shape"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_shape"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: Some(PREMUL_BLEND),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: WALL_DEPTH_FORMAT,
                depth_write_enabled: Some(depth_write),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache,
        })
    };
    ShapePipelines {
        opaque: make("wall shape opaque pipeline", true),
        blend: make("wall shape blend pipeline", false),
    }
}

pub(super) fn build_cell_pipelines(
    device: &wgpu::Device,
    cell_pl: &wgpu::PipelineLayout,
    label_pl: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    color_format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> CellPipelines {
    let make = |label: &str, vs: &str, fs: &str, depth_write: bool| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(cell_pl),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some(vs),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(fs),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: Some(PREMUL_BLEND),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: WALL_DEPTH_FORMAT,
                depth_write_enabled: Some(depth_write),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache,
        })
    };
    let panel = make("wall panel pipeline", "vs_panel", "fs_panel", true);
    let fill = make("wall fill pipeline", "vs_fill", "fs_fill", true);
    let ink = make("wall ink pipeline", "vs_ink", "fs_ink", false);
    let cursor = make("wall cursor pipeline", "vs_cursor", "fs_cursor", false);
    let label = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("wall label pipeline"),
        layout: Some(label_pl),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_label"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_ink"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: color_format,
                blend: Some(PREMUL_BLEND),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: WALL_DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache,
    });
    CellPipelines {
        panel,
        fill,
        ink,
        cursor,
        label,
    }
}

const PREMUL_BLEND: wgpu::BlendState = wgpu::BlendState {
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
};

/// Load a wall WGSL shader from `GLYPH_WALL_SHADER_DIR/<file>` when set (dev loop),
/// falling back to the compile-time `include_str!` source.
pub(super) fn load_wall_wgsl(file: &str, embedded: &'static str) -> Cow<'static, str> {
    if let Ok(dir) = std::env::var("GLYPH_WALL_SHADER_DIR") {
        if !dir.is_empty() {
            let path = Path::new(&dir).join(file);
            match std::fs::read_to_string(&path) {
                Ok(src) => {
                    log::info!("wall shader: loaded {} from disk", path.display());
                    return Cow::Owned(src);
                }
                Err(e) => {
                    log::warn!(
                        "GLYPH_WALL_SHADER_DIR: could not read {}: {e}; using embedded shader",
                        path.display()
                    );
                }
            }
        }
    }
    Cow::Borrowed(embedded)
}

impl WallRenderer {
    /// Install any background-compiled shape/cell pipelines that have finished (non-blocking).
    /// Returns `true` if at least one pipeline group became ready this call.
    pub fn poll_ready_pipelines(&mut self) -> bool {
        let mut arrived = false;
        if let Some(rx) = &self.pending_shapes {
            if let Ok(pipes) = rx.try_recv() {
                self.shape_pipelines = Some(pipes);
                self.pending_shapes = None;
                arrived = true;
            }
        }
        if let Some(rx) = &self.pending_cells {
            if let Ok(pipes) = rx.try_recv() {
                self.cell_pipelines = Some(pipes);
                self.pending_cells = None;
                arrived = true;
            }
        }
        arrived
    }

    /// Block until any background-compiled shape/cell pipelines are installed (used before
    /// offscreen screenshots so captures never omit terminals or chrome).
    pub fn wait_for_pipelines(&mut self) {
        if let Some(rx) = self.pending_shapes.take() {
            if let Ok(pipes) = rx.recv() {
                self.shape_pipelines = Some(pipes);
            }
        }
        if let Some(rx) = self.pending_cells.take() {
            if let Ok(pipes) = rx.recv() {
                self.cell_pipelines = Some(pipes);
            }
        }
    }

    /// True once both shape and cell pipelines are compiled and ready to draw.
    pub fn pipelines_ready(&self) -> bool {
        self.shape_pipelines.is_some() && self.cell_pipelines.is_some()
    }
}
