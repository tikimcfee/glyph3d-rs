//! Shared GPU pipeline cache ([`FieldPipelines`]) and per-field chunk
//! management ([`FieldCore`]) over the 3-bind-group contract (`@group(0)`
//! frame/scene, `@group(1)` shared rebindable atlas, `@group(2)` per-chunk)
//! plus the GLES 3.1 zero-storage-buffer downlevel path.

use std::collections::HashMap;
use std::ops::Range;

use glyph_field::{analytic_source, Footprint, GlyphField, SlotRecord};

use crate::{FieldLayouts, FieldTargets, PipeMode, SlotStorage, SyncStats, GROUP_CHUNK};

/// A field's draw on a wgpu device: the device copy of its slots and tables,
/// its `@group(2)` chunk bind groups, and draw recording.
///
/// The caller binds `@group(0)` (frame/scene) and `@group(1)` (shared atlas)
/// once per pass, then invokes [`Self::record_draws`] (desktop) or
/// [`Self::record_draws_gles`] (GLES 3.1 downlevel).
pub trait GlyphFieldGpu {
    /// Bring the device copy up to `field`'s host state: upload only dirty
    /// slot sub-ranges, grow/reallocate chunk or item buffers as needed, and
    /// upload dirty group overrides.
    fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
    ) -> SyncStats;

    /// The standalone normal glyph pipeline, if this GPU object owns pipelines
    /// (returns `None` for lightweight Stage fields sharing a central pipeline cache).
    fn glyph_pipeline(&self) -> Option<&wgpu::RenderPipeline>;

    /// Build a pipeline over this field's shader and layout for `pipe_mode` and
    /// target formats (`PipeMode::Mask` for selection masks / `R8Unorm` bake).
    fn create_pipeline(
        &mut self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: Option<wgpu::TextureFormat>,
        sample_count: u32,
        pipe_mode: PipeMode,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Option<wgpu::RenderPipeline>;

    /// Record desktop draws for `(chunk, chunk-local slot range)` pairs.
    /// Caller has already set pipeline, `@group(0)`, and `@group(1)`.
    /// Sets index buffer and binds `@group(2)` only when `chunk` changes.
    fn record_draws(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]);

    /// Record GLES 3.1 downlevel draws (`VertexStepMode::Instance`, slot 0).
    /// Caller has already set the GLES pipeline, `@group(0)` (with dynamic offset),
    /// and `@group(1)`.
    fn record_draws_gles(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]);

    /// Read back `out.len()` raw 32-bit words of the device copy starting at
    /// `slot`'s first byte, waiting at most `wait_limit`.
    fn read_slot_words(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: u32,
        out: &mut [u32],
        wait_limit: std::time::Duration,
    );
}

/// A mode's shader and layout contribution to [`FieldPipelines`].
pub struct FieldShape<'a> {
    /// Prefixed to every label (`"derived "` for Derived), so captures and
    /// validation errors name the mode.
    pub label_prefix: &'static str,
    /// Canonical desktop WGSL module (`vs_main` + `fs_main`, 3 bind groups).
    pub shader_label: &'static str,
    pub shader_source: &'static str,
    /// Optional GLES 3.1 zero-storage-buffer WGSL module (`vs_main` + `fs_main`,
    /// 2 bind groups + instance vertex buffer at slot 0).
    pub gles_shader_source: Option<String>,
    /// Instance vertex buffer layout for the GLES 3.1 downlevel path.
    pub gles_vertex_layout: Option<wgpu::VertexBufferLayout<'static>>,
    /// Extra `@group(2)` layout entries appended after `@binding(0)` (`instances`).
    pub chunk_extra_layout: &'a [wgpu::BindGroupLayoutEntry],
}

/// Shared shader modules, layouts, quad index buffer, and cached render pipelines
/// keyed by [`FieldTargets`] (`(color_format, depth_format, sample_count, footprint,
/// pipe_mode, gles_downlevel)`).
///
/// One `FieldPipelines` serves an entire compositor or renderer (dozens of
/// terminals, UI layers, world fields, mask passes, and bake passes) without
/// compiling duplicate shaders or pipelines.
pub struct FieldPipelines {
    layouts: FieldLayouts,
    shader_label: &'static str,
    shader_source: &'static str,
    gles_shader_source: Option<String>,
    gles_shader_fn: Option<fn(&'static str) -> String>,
    gles_vertex_layout: Option<wgpu::VertexBufferLayout<'static>>,
    hw_shader: Option<wgpu::ShaderModule>,
    analytic_shader: Option<wgpu::ShaderModule>,
    gles_shader: Option<wgpu::ShaderModule>,
    pipelines: HashMap<FieldTargets, wgpu::RenderPipeline>,
}

impl FieldPipelines {
    /// Create a pipeline cache and bind-group layouts for a field mode.
    /// Shader modules are compiled lazily on first requested variant so desktop
    /// hosts never pay to compile GLES or Apple-analytic variants they do not use.
    pub fn new(device: &wgpu::Device, shape: &FieldShape<'_>) -> Self {
        let p = shape.label_prefix;
        let layouts = FieldLayouts::new(device, p, shape.chunk_extra_layout);
        Self {
            layouts,
            shader_label: shape.shader_label,
            shader_source: shape.shader_source,
            gles_shader_source: shape.gles_shader_source.clone(),
            gles_shader_fn: None,
            gles_vertex_layout: shape.gles_vertex_layout.clone(),
            hw_shader: None,
            analytic_shader: None,
            gles_shader: None,
            pipelines: HashMap::new(),
        }
    }

    /// Supply a lazy WGSL transformer for the GLES 3.1 downlevel variant so
    /// desktop hosts avoid eager WGSL string rewriting when GLES pipelines are
    /// never requested.
    pub fn with_gles_shader_fn(mut self, f: fn(&'static str) -> String) -> Self {
        self.gles_shader_fn = Some(f);
        self
    }

    /// True if the GLES 3.1 WGSL source string has been materialized (either
    /// eagerly via `FieldShape::gles_shader_source` or lazily on first GLES build).
    pub fn has_materialized_gles_source(&self) -> bool {
        self.gles_shader_source.is_some()
    }

    pub fn layouts(&self) -> &FieldLayouts {
        &self.layouts
    }

    pub fn quad_index_buffer(&self) -> &wgpu::Buffer {
        self.layouts.quad_index_buffer()
    }

    /// Look up an already-cached pipeline for `targets` without mutating.
    pub fn get_cached(&self, targets: FieldTargets) -> Option<&wgpu::RenderPipeline> {
        self.pipelines.get(&targets)
    }

    /// Fetch or lazily build the cached pipeline for `targets`.
    pub fn pipeline(
        &mut self,
        device: &wgpu::Device,
        targets: FieldTargets,
        cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::RenderPipeline {
        if !self.pipelines.contains_key(&targets) {
            let pipe = self.build_pipeline_uncached(device, targets, cache);
            self.pipelines.insert(targets, pipe);
        }
        &self.pipelines[&targets]
    }

    /// Build a standalone pipeline without caching (e.g. ad-hoc mask pass).
    pub fn build_pipeline_uncached(
        &mut self,
        device: &wgpu::Device,
        targets: FieldTargets,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        let p = self.layouts.label_prefix();
        if targets.gles_downlevel {
            if self.gles_shader.is_none() {
                if self.gles_shader_source.is_none() {
                    if let Some(build) = self.gles_shader_fn {
                        self.gles_shader_source = Some(build(self.shader_source));
                    }
                }
                let src = self
                    .gles_shader_source
                    .as_deref()
                    .expect("GLES downlevel pipeline requested without gles_shader_source");
                self.gles_shader =
                    Some(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some(&format!("{p}gles {}", self.shader_label)),
                        source: wgpu::ShaderSource::Wgsl(src.into()),
                    }));
            }
            let shader = self.gles_shader.as_ref().expect("gles shader initialized");
            return self.build_pipeline_with_module(
                device,
                shader,
                targets,
                &format!("{p}gles {:?} pipeline", targets.pipe_mode),
                cache,
            );
        }

        let shader = match targets.footprint {
            Footprint::Hardware => {
                if self.hw_shader.is_none() {
                    self.hw_shader =
                        Some(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some(self.shader_label),
                            source: wgpu::ShaderSource::Wgsl(self.shader_source.into()),
                        }));
                }
                self.hw_shader.as_ref().expect("hw shader initialized")
            }
            Footprint::Analytic => {
                if self.analytic_shader.is_none() {
                    let src = analytic_source(self.shader_source);
                    self.analytic_shader =
                        Some(device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some(&format!("{p}analytic {}", self.shader_label)),
                            source: wgpu::ShaderSource::Wgsl(src.into()),
                        }));
                }
                self.analytic_shader
                    .as_ref()
                    .expect("analytic shader initialized")
            }
        };

        self.build_pipeline_with_module(
            device,
            shader,
            targets,
            &format!("{p}{:?} pipeline", targets.pipe_mode),
            cache,
        )
    }

    /// Build a render pipeline for `targets` from a caller-supplied shader
    /// `module` (e.g. hot-reloaded WGSL) against this cache's bind-group
    /// layouts and GLES vertex-buffer layout, without caching.
    pub fn build_pipeline_with_module(
        &self,
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        targets: FieldTargets,
        label: &str,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        if targets.gles_downlevel {
            let vlayout = self
                .gles_vertex_layout
                .as_ref()
                .expect("GLES downlevel pipeline requested without gles_vertex_layout");
            let vbufs = [Some(vlayout.clone())];
            create_render_pipeline(
                device,
                label,
                &self.layouts.gles_pipeline_layout,
                module,
                &vbufs,
                targets,
                cache,
            )
        } else {
            let desktop = self.layouts.desktop.as_ref().expect(
                "desktop glyph pipeline requested on a GLES 3.1 device without storage buffers",
            );
            create_render_pipeline(
                device,
                label,
                &desktop.pipeline_layout,
                module,
                &[],
                targets,
                cache,
            )
        }
    }
}

fn create_render_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    vertex_buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
    targets: FieldTargets,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let blend = match targets.pipe_mode {
        PipeMode::Normal => Some(wgpu::BlendState {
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
        PipeMode::Overdraw => Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        }),
        PipeMode::Mask => None,
    };

    let depth_stencil = match (targets.pipe_mode, targets.depth_format) {
        (PipeMode::Normal, Some(format)) => Some(wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        (PipeMode::Overdraw, Some(format)) => Some(wgpu::DepthStencilState {
            format,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        _ => None,
    };

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: vertex_buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: targets.color_format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil,
        multisample: wgpu::MultisampleState {
            count: targets.sample_count,
            ..Default::default()
        },
        multiview_mask: None,
        cache,
    })
}

/// Per-field device slot storage and `@group(2)` per-chunk bind groups.
///
/// Decoupled from `@group(0)` (frame/scene) and `@group(1)` (shared atlas) so
/// atlas growth never invalidates a field's bind groups, and decoupled from
/// [`FieldPipelines`] so many terminals/UI layers share one pipeline cache.
pub struct FieldCore<S: SlotRecord> {
    storage: SlotStorage<S>,
    chunk_bgl: Option<wgpu::BindGroupLayout>,
    /// One `@group(2)` bind group per chunk (empty on GLES 3.1 when storage
    /// buffers are unsupported, since GLES binds `storage.chunks()[k].buffer`
    /// directly as vertex buffer slot 0).
    chunk_bind_groups: Vec<wgpu::BindGroup>,
    quad_index_buffer: wgpu::Buffer,
    label_prefix: &'static str,
}

impl<S: SlotRecord> FieldCore<S> {
    /// Build per-chunk `@group(2)` bind groups over `storage` using `layouts`.
    /// When `layouts` runs on a GLES 3.1 device without vertex storage buffers,
    /// skips creating `@group(2)` bind groups (GLES binds chunk buffers directly
    /// as vertex buffers).
    pub fn new(
        device: &wgpu::Device,
        storage: SlotStorage<S>,
        layouts: &FieldLayouts,
        extra_entries: &[wgpu::BindGroupEntry<'_>],
        label_prefix: &'static str,
    ) -> Self {
        let chunk_bgl = layouts.desktop.as_ref().map(|d| d.chunk_bgl.clone());
        let chunk_bind_groups = match &chunk_bgl {
            Some(bgl) => {
                build_all_chunk_bind_groups(device, bgl, &storage, extra_entries, label_prefix)
            }
            None => Vec::new(),
        };
        let quad_index_buffer = layouts.quad_index_buffer().clone();
        Self {
            storage,
            chunk_bgl,
            chunk_bind_groups,
            quad_index_buffer,
            label_prefix,
        }
    }

    /// The shared quad index buffer bound during draw recording.
    pub fn quad_index_buffer(&self) -> &wgpu::Buffer {
        &self.quad_index_buffer
    }

    pub fn storage(&self) -> &SlotStorage<S> {
        &self.storage
    }

    pub fn storage_mut(&mut self) -> &mut SlotStorage<S> {
        &mut self.storage
    }

    /// Rebuild `@group(2)` bind groups for `reallocated_chunks` (or all chunks if
    /// `rebuild_all` is true, e.g. when `item_table` or `group_overrides` buffer
    /// was reallocated).
    pub fn update_chunk_bind_groups(
        &mut self,
        device: &wgpu::Device,
        extra_entries: &[wgpu::BindGroupEntry<'_>],
        reallocated_chunks: &[usize],
        rebuild_all: bool,
    ) {
        let Some(chunk_bgl) = &self.chunk_bgl else {
            return;
        };
        let n = self.storage.chunks().len();
        if rebuild_all {
            self.chunk_bind_groups = build_all_chunk_bind_groups(
                device,
                chunk_bgl,
                &self.storage,
                extra_entries,
                self.label_prefix,
            );
            return;
        }
        if n < self.chunk_bind_groups.len() {
            self.chunk_bind_groups.truncate(n);
        }
        for &k in reallocated_chunks {
            if k >= n {
                continue;
            }
            let label = chunk_bg_label(self.label_prefix, k, n);
            let bg = build_one_chunk_bind_group(
                device,
                chunk_bgl,
                &label,
                &self.storage.chunks()[k].buffer,
                extra_entries,
            );
            if k < self.chunk_bind_groups.len() {
                self.chunk_bind_groups[k] = bg;
            } else {
                while self.chunk_bind_groups.len() < k {
                    let j = self.chunk_bind_groups.len();
                    let jlabel = chunk_bg_label(self.label_prefix, j, n);
                    let jbg = build_one_chunk_bind_group(
                        device,
                        chunk_bgl,
                        &jlabel,
                        &self.storage.chunks()[j].buffer,
                        extra_entries,
                    );
                    self.chunk_bind_groups.push(jbg);
                }
                self.chunk_bind_groups.push(bg);
            }
        }
    }

    /// Record desktop draws: caller has already bound pipeline, `@group(0)`, and `@group(1)`.
    pub fn record_draws(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]) {
        pass.set_index_buffer(self.quad_index_buffer.slice(..), wgpu::IndexFormat::Uint16);
        let mut bound_chunk = u32::MAX;
        for (chunk, slots) in draws {
            if slots.is_empty() {
                continue;
            }
            if *chunk != bound_chunk {
                bound_chunk = *chunk;
                pass.set_bind_group(GROUP_CHUNK, &self.chunk_bind_groups[*chunk as usize], &[]);
            }
            pass.draw_indexed(0..6, 0, slots.clone());
        }
    }

    /// Record GLES 3.1 downlevel draws: caller has already bound the GLES pipeline,
    /// `@group(0)` (with dynamic offset), and `@group(1)`.
    pub fn record_draws_gles(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]) {
        pass.set_index_buffer(self.quad_index_buffer.slice(..), wgpu::IndexFormat::Uint16);
        let mut bound_chunk = u32::MAX;
        for (chunk, slots) in draws {
            if slots.is_empty() {
                continue;
            }
            if *chunk != bound_chunk {
                bound_chunk = *chunk;
                let buf = &self.storage.chunks()[*chunk as usize].buffer;
                pass.set_vertex_buffer(0, buf.slice(..));
            }
            pass.draw_indexed(0..6, 0, slots.clone());
        }
    }

    /// Copy `out.len()` words starting at `slot` back from the device
    /// (verification readback, bounded by `wait_limit`).
    pub fn read_slot_words(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: u32,
        out: &mut [u32],
        wait_limit: std::time::Duration,
    ) {
        let p = self.label_prefix;
        let size = (out.len() * 4) as u64;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(&format!("{p}debug dump")),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some(&format!("{p}debug dump copy")),
        });
        let (buffer, offset) = self.storage.address(slot, 0);
        encoder.copy_buffer_to_buffer(buffer, offset, &readback, 0, size);
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        crate::map_read(device, &slice, wait_limit, "the slot dump's readback");
        let data = slice.get_mapped_range().expect("dump range");
        out.copy_from_slice(bytemuck::cast_slice(&data[..size as usize]));
        drop(data);
        readback.unmap();
    }
}

fn build_one_chunk_bind_group(
    device: &wgpu::Device,
    chunk_bgl: &wgpu::BindGroupLayout,
    label: &str,
    buffer: &wgpu::Buffer,
    extra_entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    let mut entries = Vec::with_capacity(1 + extra_entries.len());
    entries.push(wgpu::BindGroupEntry {
        binding: crate::BINDING_SLOTS,
        resource: buffer.as_entire_binding(),
    });
    entries.extend_from_slice(extra_entries);
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout: chunk_bgl,
        entries: &entries,
    })
}

fn build_all_chunk_bind_groups<S: SlotRecord>(
    device: &wgpu::Device,
    chunk_bgl: &wgpu::BindGroupLayout,
    storage: &SlotStorage<S>,
    extra_entries: &[wgpu::BindGroupEntry<'_>],
    label_prefix: &str,
) -> Vec<wgpu::BindGroup> {
    let n = storage.chunks().len();
    storage
        .chunks()
        .iter()
        .enumerate()
        .map(|(k, chunk)| {
            let label = chunk_bg_label(label_prefix, k, n);
            build_one_chunk_bind_group(device, chunk_bgl, &label, &chunk.buffer, extra_entries)
        })
        .collect()
}

fn chunk_bg_label(prefix: &str, k: usize, n: usize) -> String {
    if n <= 1 {
        format!("{prefix}glyph chunk bg (g2)")
    } else {
        format!("{prefix}glyph chunk bg (g2) {k}/{n}")
    }
}
