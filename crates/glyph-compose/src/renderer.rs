//! `wgpu` multi-output 3D compositor backend (behind the `wgpu` feature).
//!
//! Stage 0 skeleton: Lane C implements the full WGSL shaders (`clip_box: Mat4`, Slug cells,
//! SDF `glyph-ui`, `expect_px` textured quads, depth-isolated HUD pass) and offscreen GPU tests.

use std::collections::HashMap;

use glyph_gpu::gpu::GpuContext;

use crate::frame::ComposeFrame;

/// Reverse-Z depth format shared by all `glyph-compose` output targets.
pub const STAGE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Output render target views supplied by `glyph-host` (one per OS window/monitor).
pub struct StageTarget<'a> {
    pub color_view: &'a wgpu::TextureView,
    pub depth_view: &'a wgpu::TextureView,
    pub color_format: wgpu::TextureFormat,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

/// Multi-output 3D `wgpu` compositor sharing one [`GpuContext`] across 1..N outputs.
pub struct StageCompositor {
    target_format: wgpu::TextureFormat,
    textures: HashMap<u64, wgpu::TextureView>,
}

impl StageCompositor {
    #[must_use]
    pub fn new(_gpu: &GpuContext, target_format: wgpu::TextureFormat) -> Self {
        Self {
            target_format,
            textures: HashMap::new(),
        }
    }

    #[must_use]
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    /// Register or replace an external/offscreen texture view by opaque surface texture id.
    pub fn register_texture(&mut self, id: u64, view: wgpu::TextureView) {
        self.textures.insert(id, view);
    }

    /// Remove a previously registered texture view.
    pub fn unregister_texture(&mut self, id: u64) {
        self.textures.remove(&id);
    }

    /// Render one [`ComposeFrame`] into `target`.
    pub fn render(&mut self, gpu: &GpuContext, target: StageTarget<'_>, frame: &ComposeFrame<'_>) {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-compose-frame"),
            });
        let [r, g, b, a] = frame.clear_color;
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("glyph-compose-clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(r),
                            g: f64::from(g),
                            b: f64::from(b),
                            a: f64::from(a),
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: target.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        gpu.queue.submit(std::iter::once(encoder.finish()));
    }
}
