//! Lazy offscreen scene + Dual-Kawase blur + Rec.709 desaturate + dim post-pass for unfocused
//! tiled panes (`stage_unfocused_fx.wgsl`).
//!
//! Zero GPU resources are allocated until a frame actually renders with
//! `unfocused_blur > 0.001 || unfocused_desaturate > 0.001` and at least one unfocused,
//! non-floating, non-urgent window. Setting both back to `<= 0.001` drops [`UnfocusedFxState`]
//! completely (0 bytes VRAM).

use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use glyph_gpu::gpu::GpuContext;

use crate::shaders::STAGE_UNFOCUSED_FX_WGSL;

use super::{StageTarget, STAGE_DEPTH_FORMAT};

const FX_FLAG_TARGET_SRGB: u32 = 1;

/// Idle batch horizon before an unused `(width, height, format)` offscreen target is evicted.
/// Keeps multi-output setups with differing pixel sizes (rendered in separate single-output
/// batches) at 0 reallocations per frame while still reclaiming stale sizes after a resize.
pub(super) const FX_TARGET_IDLE_BATCHES: u64 = 16;

/// Upper bound on simultaneously cached `(width, height, format)` target sets so rapid window
/// resize drags never accumulate unbounded offscreen VRAM before [`FX_TARGET_IDLE_BATCHES`] elapses.
const MAX_CACHED_FX_TARGETS: usize = 4;

/// Uniform payload matching `struct FxParams` in `stage_unfocused_fx.wgsl` (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
struct FxParams {
    /// `xy`: Kawase UV texel delta, `z`: sharp-vs-blur mix `[0, 1]`, `w`: desaturate `[0, 1]`.
    blur_and_desat: [f32; 4],
    /// `x`: dim `[0, 1]`, `y`: `FX_FLAG_*` bitmask as `f32`, `zw`: reserved.
    dim_and_flags: [f32; 4],
}

const FX_PARAMS_SIZE: u64 = std::mem::size_of::<FxParams>() as u64;

/// Maximum uniform slots consumed by a single pass (`down1..3`, `up2..1`, `composite`).
const MAX_SLOTS_PER_PASS: usize = 6;

pub(super) type FxTargetKey = (u32, u32, wgpu::TextureFormat);

/// Deterministic pyramid depth, blend mix, and per-level offsets for a physical blur radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BlurSchedule {
    /// `0` = desat-only, `1` = half, `2` = half + quarter, `3` = half + quarter + eighth.
    pub levels: u8,
    /// Blend weight in `[0, 1]` between sharp `scene_tex` (`0`) and Kawase `blur_tex` (`1`).
    pub blur_mix: f32,
    /// Per-level Kawase tap offset multipliers `[level1, level2, level3]`.
    pub offsets: [f32; 3],
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Compute a smooth, artifact-free Dual-Kawase pyramid schedule for physical `blur_px` and target
/// dimensions `(width, height)`.
///
/// - `blur_px <= 0.001`: skips all Kawase passes (`levels = 0`, `blur_mix = 0.0`).
/// - `0.001 < blur_px <= 1.5`: 1-level Kawase blended smoothly with sharp `scene_tex` so small
///   slider changes from `0.0 -> 0.5 -> 1.5` have zero jump.
/// - `1.5 < blur_px <= 6.0`: 1-level half-res Kawase.
/// - `6.0 < blur_px <= 20.0`: 2-level half + quarter Kawase (when `width >= 4 && height >= 4`).
/// - `blur_px > 20.0`: 3-level half + quarter + eighth Kawase (when `width >= 8 && height >= 8`).
pub(super) fn compute_blur_schedule(blur_px: f32, width: u32, height: u32) -> BlurSchedule {
    let blur = if blur_px.is_finite() {
        blur_px.max(0.0)
    } else {
        0.0
    };
    if blur <= 0.001 {
        return BlurSchedule {
            levels: 0,
            blur_mix: 0.0,
            offsets: [0.0; 3],
        };
    }
    if blur <= 6.0 || width < 4 || height < 4 {
        let blur_mix = smoothstep(0.0, 1.5, blur);
        let o1 = if blur <= 1.5 {
            0.35 + 0.65 * (blur / 1.5)
        } else {
            1.0 + ((blur - 1.5) / 4.5) * 1.2
        };
        return BlurSchedule {
            levels: 1,
            blur_mix,
            offsets: [o1, 0.0, 0.0],
        };
    }
    if blur <= 20.0 || width < 8 || height < 8 {
        let t = ((blur - 6.0) / 14.0).clamp(0.0, 1.0);
        let o1 = 1.0 + 0.6 * t;
        let o2 = 0.8 + 1.6 * t;
        return BlurSchedule {
            levels: 2,
            blur_mix: 1.0,
            offsets: [o1, o2, 0.0],
        };
    }
    let t = ((blur - 20.0) / 44.0).clamp(0.0, 1.5);
    let o1 = 1.0 + 0.8 * t.min(1.0);
    let o2 = 1.0 + 1.0 * t.min(1.0);
    let o3 = 1.0 + 2.0 * t;
    BlurSchedule {
        levels: 3,
        blur_mix: 1.0,
        offsets: [o1, o2, o3],
    }
}

fn color_bytes_per_pixel(format: wgpu::TextureFormat) -> u64 {
    u64::from(
        format
            .block_copy_size(Some(wgpu::TextureAspect::All))
            .unwrap_or(4),
    )
}

struct FxLevelTex {
    _tex: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    bytes: u64,
}

impl FxLevelTex {
    fn new(
        device: &wgpu::Device,
        label: &str,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Self {
        let (width, height) = (width.max(1), height.max(1));
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        let bytes = u64::from(width) * u64::from(height) * color_bytes_per_pixel(format);
        Self {
            _tex: tex,
            view,
            width,
            height,
            bytes,
        }
    }
}

struct FxHalfLevel {
    tex: FxLevelTex,
    bg_only: wgpu::BindGroup,
    bg_composite_blur: wgpu::BindGroup,
}

struct FxSubLevel {
    tex: FxLevelTex,
    bg_only: wgpu::BindGroup,
}

struct FxTargets {
    format: wgpu::TextureFormat,
    scene: FxLevelTex,
    depth_view: wgpu::TextureView,
    depth_bytes: u64,
    bg_scene_only: wgpu::BindGroup,
    half: Option<FxHalfLevel>,
    quarter: Option<FxSubLevel>,
    eighth: Option<FxSubLevel>,
    last_used_batch: u64,
}

impl FxTargets {
    fn new(
        device: &wgpu::Device,
        tex_bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Self {
        let (width, height) = (width.max(1), height.max(1));
        let scene = FxLevelTex::new(device, "stage unfocused scene", width, height, format);
        let depth_view = glyph_gpu::create_depth(device, STAGE_DEPTH_FORMAT, width, height);
        let depth_bytes = u64::from(width) * u64::from(height) * 4;
        let bg_scene_only = make_tex_bg(
            device,
            tex_bgl,
            "stage unfocused scene bg",
            &scene.view,
            &scene.view,
            sampler,
        );
        Self {
            format,
            scene,
            depth_view,
            depth_bytes,
            bg_scene_only,
            half: None,
            quarter: None,
            eighth: None,
            last_used_batch: 0,
        }
    }

    fn ensure_levels(
        &mut self,
        device: &wgpu::Device,
        tex_bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        levels: u8,
    ) {
        if levels >= 1 && self.half.is_none() {
            let hw = (self.scene.width / 2).max(1);
            let hh = (self.scene.height / 2).max(1);
            let tex = FxLevelTex::new(device, "stage unfocused kawase half", hw, hh, self.format);
            let bg_only = make_tex_bg(
                device,
                tex_bgl,
                "stage unfocused half bg",
                &tex.view,
                &tex.view,
                sampler,
            );
            let bg_composite_blur = make_tex_bg(
                device,
                tex_bgl,
                "stage unfocused composite blur bg",
                &self.scene.view,
                &tex.view,
                sampler,
            );
            self.half = Some(FxHalfLevel {
                tex,
                bg_only,
                bg_composite_blur,
            });
        }
        if levels >= 2 && self.quarter.is_none() {
            let half = self.half.as_ref().expect("half level ensured above");
            let qw = (half.tex.width / 2).max(1);
            let qh = (half.tex.height / 2).max(1);
            let tex = FxLevelTex::new(
                device,
                "stage unfocused kawase quarter",
                qw,
                qh,
                self.format,
            );
            let bg_only = make_tex_bg(
                device,
                tex_bgl,
                "stage unfocused quarter bg",
                &tex.view,
                &tex.view,
                sampler,
            );
            self.quarter = Some(FxSubLevel { tex, bg_only });
        }
        if levels >= 3 && self.eighth.is_none() {
            let quarter = self.quarter.as_ref().expect("quarter level ensured above");
            let ew = (quarter.tex.width / 2).max(1);
            let eh = (quarter.tex.height / 2).max(1);
            let tex = FxLevelTex::new(device, "stage unfocused kawase eighth", ew, eh, self.format);
            let bg_only = make_tex_bg(
                device,
                tex_bgl,
                "stage unfocused eighth bg",
                &tex.view,
                &tex.view,
                sampler,
            );
            self.eighth = Some(FxSubLevel { tex, bg_only });
        }
    }

    fn trim_levels(&mut self, max_levels: u8) {
        if max_levels < 3 {
            self.eighth = None;
        }
        if max_levels < 2 {
            self.quarter = None;
        }
        if max_levels < 1 {
            self.half = None;
        }
    }

    fn gpu_bytes(&self) -> u64 {
        self.scene.bytes
            + self.depth_bytes
            + self.half.as_ref().map_or(0, |l| l.tex.bytes)
            + self.quarter.as_ref().map_or(0, |l| l.tex.bytes)
            + self.eighth.as_ref().map_or(0, |l| l.tex.bytes)
    }
}

struct FxFormatPipelines {
    kawase_down: wgpu::RenderPipeline,
    kawase_up: wgpu::RenderPipeline,
    composite_alpha: wgpu::RenderPipeline,
}

impl FxFormatPipelines {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        module: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let build = |label: &str, fs_entry: &str, blend: Option<wgpu::BlendState>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs_fullscreen"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs_entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache,
            })
        };
        Self {
            kawase_down: build("stage unfocused kawase_down", "fs_kawase_down", None),
            kawase_up: build("stage unfocused kawase_up", "fs_kawase_up", None),
            composite_alpha: build(
                "stage unfocused composite alpha",
                "fs_composite",
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            ),
        }
    }
}

/// Prepared per-pass encoding schedule for one output target inside a command encoder.
#[derive(Clone, Copy)]
pub(super) struct FxPassSchedule {
    pub key: FxTargetKey,
    pub levels: u8,
    slot_down1: Option<u32>,
    slot_down2: Option<u32>,
    slot_down3: Option<u32>,
    slot_up2: Option<u32>,
    slot_up1: Option<u32>,
    slot_composite: u32,
}

struct FullscreenPassDesc<'a> {
    label: &'a str,
    color_view: &'a wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
    pipeline: &'a wgpu::RenderPipeline,
    tex_bg: &'a wgpu::BindGroup,
    uniform_offset: u32,
}

fn make_tex_bg(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    label: &str,
    scene_view: &wgpu::TextureView,
    blur_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(scene_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(blur_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

fn make_uniform_bg(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buf: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("stage unfocused fx uniform bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: buf,
                offset: 0,
                size: wgpu::BufferSize::new(FX_PARAMS_SIZE),
            }),
        }],
    })
}

/// Lazily allocated GPU resources for unfocused tiled-pane blur, desaturation, and dimming.
pub(super) struct UnfocusedFxState {
    tex_bgl: wgpu::BindGroupLayout,
    uniform_bgl: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    sampler: wgpu::Sampler,
    uniform_stride: u64,
    uniform_buf: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
    uniform_cap: u64,
    uniform_staging: Vec<u8>,
    pipelines: HashMap<wgpu::TextureFormat, FxFormatPipelines>,
    targets: HashMap<FxTargetKey, FxTargets>,
    used_keys: Vec<(FxTargetKey, u8)>,
    batch_seq: u64,
    target_alloc_count: u64,
}

impl UnfocusedFxState {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stage unfocused fx tex bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stage unfocused fx uniform bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(FX_PARAMS_SIZE),
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stage unfocused fx pl"),
            bind_group_layouts: &[Some(&tex_bgl), Some(&uniform_bgl)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stage_unfocused_fx.wgsl"),
            source: wgpu::ShaderSource::Wgsl(STAGE_UNFOCUSED_FX_WGSL.into()),
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stage unfocused fx linear clamp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
        let uniform_stride = FX_PARAMS_SIZE.div_ceil(align) * align;
        let uniform_cap = uniform_stride * (MAX_SLOTS_PER_PASS as u64);
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stage unfocused fx uniforms"),
            size: uniform_cap,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bg = make_uniform_bg(device, &uniform_bgl, &uniform_buf);
        Self {
            tex_bgl,
            uniform_bgl,
            pipeline_layout,
            module,
            sampler,
            uniform_stride,
            uniform_buf,
            uniform_bg,
            uniform_cap,
            uniform_staging: Vec::new(),
            pipelines: HashMap::new(),
            targets: HashMap::new(),
            used_keys: Vec::new(),
            batch_seq: 0,
            target_alloc_count: 0,
        }
    }

    pub(super) fn begin_batch(&mut self) {
        self.batch_seq = self.batch_seq.saturating_add(1);
        self.uniform_staging.clear();
        self.used_keys.clear();
    }

    fn push_uniform(&mut self, params: FxParams) -> u32 {
        let stride = self.uniform_stride as usize;
        let offset = self.uniform_staging.len();
        self.uniform_staging.resize(offset + stride, 0);
        self.uniform_staging[offset..offset + FX_PARAMS_SIZE as usize]
            .copy_from_slice(bytemuck::bytes_of(&params));
        offset as u32
    }

    /// Ensure pipelines and offscreen pyramid targets exist for `target`, and stage all Kawase +
    /// composite uniform slots for this pass.
    pub(super) fn prepare_pass(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        target: &StageTarget<'_>,
        blur_logical: f32,
        desaturate: f32,
        dim: f32,
    ) -> FxPassSchedule {
        let key: FxTargetKey = (
            target.width.max(1),
            target.height.max(1),
            target.color_format,
        );
        let scale = if target.scale_factor.is_finite() && target.scale_factor > 0.0 {
            target.scale_factor
        } else {
            1.0
        };
        let sched = compute_blur_schedule((blur_logical * scale).max(0.0), key.0, key.1);

        if let Some((_, max_l)) = self.used_keys.iter_mut().find(|(k, _)| *k == key) {
            *max_l = (*max_l).max(sched.levels);
        } else {
            self.used_keys.push((key, sched.levels));
        }

        self.pipelines.entry(key.2).or_insert_with(|| {
            FxFormatPipelines::new(device, &self.pipeline_layout, &self.module, key.2, cache)
        });

        let batch_seq = self.batch_seq;
        let allocs = &mut self.target_alloc_count;
        let fx_targets = self.targets.entry(key).or_insert_with(|| {
            *allocs = allocs.saturating_add(1);
            FxTargets::new(device, &self.tex_bgl, &self.sampler, key.0, key.1, key.2)
        });
        fx_targets.last_used_batch = batch_seq;
        fx_targets.ensure_levels(device, &self.tex_bgl, &self.sampler, sched.levels);

        let (w, h) = (key.0 as f32, key.1 as f32);
        let (hw, hh) = ((key.0 / 2).max(1) as f32, (key.1 / 2).max(1) as f32);
        let (qw, qh) = (
            ((key.0 / 2).max(1) / 2).max(1) as f32,
            ((key.1 / 2).max(1) / 2).max(1) as f32,
        );
        let (ew, eh) = (
            (((key.0 / 2).max(1) / 2).max(1) / 2).max(1) as f32,
            (((key.1 / 2).max(1) / 2).max(1) / 2).max(1) as f32,
        );
        let [o1, o2, o3] = sched.offsets;

        let slot_down1 = (sched.levels >= 1).then(|| {
            self.push_uniform(FxParams {
                blur_and_desat: [o1 / w, o1 / h, 0.0, 0.0],
                dim_and_flags: [0.0; 4],
            })
        });
        let slot_down2 = (sched.levels >= 2).then(|| {
            self.push_uniform(FxParams {
                blur_and_desat: [o2 / hw, o2 / hh, 0.0, 0.0],
                dim_and_flags: [0.0; 4],
            })
        });
        let slot_down3 = (sched.levels >= 3).then(|| {
            self.push_uniform(FxParams {
                blur_and_desat: [o3 / qw, o3 / qh, 0.0, 0.0],
                dim_and_flags: [0.0; 4],
            })
        });
        let slot_up2 = (sched.levels >= 3).then(|| {
            self.push_uniform(FxParams {
                blur_and_desat: [0.5 * o3 / ew, 0.5 * o3 / eh, 0.0, 0.0],
                dim_and_flags: [0.0; 4],
            })
        });
        let slot_up1 = (sched.levels >= 2).then(|| {
            self.push_uniform(FxParams {
                blur_and_desat: [0.5 * o2 / qw, 0.5 * o2 / qh, 0.0, 0.0],
                dim_and_flags: [0.0; 4],
            })
        });

        let mut flags = 0u32;
        if key.2.is_srgb() {
            flags |= FX_FLAG_TARGET_SRGB;
        }
        let comp_delta = if sched.levels >= 1 {
            [0.5 * o1 / hw, 0.5 * o1 / hh]
        } else {
            [0.0, 0.0]
        };
        let slot_composite = self.push_uniform(FxParams {
            blur_and_desat: [
                comp_delta[0],
                comp_delta[1],
                sched.blur_mix,
                desaturate.clamp(0.0, 1.0),
            ],
            dim_and_flags: [dim.clamp(0.0, 1.0), flags as f32, 0.0, 0.0],
        });

        FxPassSchedule {
            key,
            levels: sched.levels,
            slot_down1,
            slot_down2,
            slot_down3,
            slot_up2,
            slot_up1,
            slot_composite,
        }
    }

    /// Evict aged-out or LRU-overflow target sizes, trim deeper unused Kawase levels on targets
    /// used in this batch, and upload all staged uniforms in a single `queue.write_buffer`.
    pub(super) fn finish_batch_upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let now = self.batch_seq;
        self.targets
            .retain(|_, t| now.saturating_sub(t.last_used_batch) <= FX_TARGET_IDLE_BATCHES);
        while self.targets.len() > MAX_CACHED_FX_TARGETS {
            let Some(&oldest_key) = self
                .targets
                .iter()
                .filter(|(k, _)| !self.used_keys.iter().any(|(uk, _)| uk == *k))
                .min_by_key(|(_, t)| t.last_used_batch)
                .map(|(k, _)| k)
            else {
                break;
            };
            self.targets.remove(&oldest_key);
        }
        for &(key, max_levels) in &self.used_keys {
            if let Some(t) = self.targets.get_mut(&key) {
                t.trim_levels(max_levels);
            }
        }
        if self.uniform_staging.is_empty() {
            return;
        }
        let need = self.uniform_staging.len() as u64;
        if need > self.uniform_cap {
            self.uniform_cap = need.next_power_of_two().max(self.uniform_stride);
            self.uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("stage unfocused fx uniforms"),
                size: self.uniform_cap,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.uniform_bg = make_uniform_bg(device, &self.uniform_bgl, &self.uniform_buf);
        }
        queue.write_buffer(&self.uniform_buf, 0, &self.uniform_staging);
    }

    /// Construct a [`StageTarget`] pointing at the offscreen background scene colour + depth
    /// attachments for `key`.
    pub(super) fn scene_target<'a>(
        &'a self,
        key: FxTargetKey,
        outer: &StageTarget<'_>,
    ) -> StageTarget<'a> {
        let t = &self.targets[&key];
        StageTarget {
            color_view: &t.scene.view,
            depth_view: &t.depth_view,
            color_format: outer.color_format,
            width: outer.width,
            height: outer.height,
            scale_factor: outer.scale_factor,
        }
    }

    fn encode_fullscreen_pass(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        profile: bool,
        desc: FullscreenPassDesc<'_>,
    ) {
        let profiler = profile.then_some(gpu.profiler.as_ref()).flatten();
        let query = profiler.map(|p| p.borrow().begin_pass_query(desc.label, encoder));
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(desc.label),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: desc.color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: desc.load,
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: query
                    .as_ref()
                    .and_then(|q| q.render_pass_timestamp_writes()),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(desc.pipeline);
            pass.set_bind_group(0, desc.tex_bg, &[]);
            pass.set_bind_group(1, &self.uniform_bg, &[desc.uniform_offset]);
            pass.draw(0..3, 0..1);
        }
        if let (Some(p), Some(q)) = (profiler, query) {
            p.borrow().end_query(encoder, q);
        }
    }

    /// Encode the Dual-Kawase downsample/upsample chain (when `levels > 0`) and final
    /// premultiplied-alpha desaturate + dim composite pass directly into `target.color_view`.
    pub(super) fn encode_blur_and_composite(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &StageTarget<'_>,
        sched: FxPassSchedule,
        comp_load: wgpu::LoadOp<wgpu::Color>,
        profile: bool,
    ) {
        let fx_targets = &self.targets[&sched.key];
        let pipes = &self.pipelines[&sched.key.2];
        let clear_zero = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);

        if let Some(off) = sched.slot_down1 {
            let half = fx_targets.half.as_ref().expect("half allocated");
            self.encode_fullscreen_pass(
                gpu,
                encoder,
                profile,
                FullscreenPassDesc {
                    label: "stage_unfocused_blur_down1",
                    color_view: &half.tex.view,
                    load: clear_zero,
                    pipeline: &pipes.kawase_down,
                    tex_bg: &fx_targets.bg_scene_only,
                    uniform_offset: off,
                },
            );
        }
        if let Some(off) = sched.slot_down2 {
            let half = fx_targets.half.as_ref().expect("half allocated");
            let quarter = fx_targets.quarter.as_ref().expect("quarter allocated");
            self.encode_fullscreen_pass(
                gpu,
                encoder,
                profile,
                FullscreenPassDesc {
                    label: "stage_unfocused_blur_down2",
                    color_view: &quarter.tex.view,
                    load: clear_zero,
                    pipeline: &pipes.kawase_down,
                    tex_bg: &half.bg_only,
                    uniform_offset: off,
                },
            );
        }
        if let Some(off) = sched.slot_down3 {
            let quarter = fx_targets.quarter.as_ref().expect("quarter allocated");
            let eighth = fx_targets.eighth.as_ref().expect("eighth allocated");
            self.encode_fullscreen_pass(
                gpu,
                encoder,
                profile,
                FullscreenPassDesc {
                    label: "stage_unfocused_blur_down3",
                    color_view: &eighth.tex.view,
                    load: clear_zero,
                    pipeline: &pipes.kawase_down,
                    tex_bg: &quarter.bg_only,
                    uniform_offset: off,
                },
            );
        }
        if let Some(off) = sched.slot_up2 {
            let quarter = fx_targets.quarter.as_ref().expect("quarter allocated");
            let eighth = fx_targets.eighth.as_ref().expect("eighth allocated");
            self.encode_fullscreen_pass(
                gpu,
                encoder,
                profile,
                FullscreenPassDesc {
                    label: "stage_unfocused_blur_up2",
                    color_view: &quarter.tex.view,
                    load: clear_zero,
                    pipeline: &pipes.kawase_up,
                    tex_bg: &eighth.bg_only,
                    uniform_offset: off,
                },
            );
        }
        if let Some(off) = sched.slot_up1 {
            let half = fx_targets.half.as_ref().expect("half allocated");
            let quarter = fx_targets.quarter.as_ref().expect("quarter allocated");
            self.encode_fullscreen_pass(
                gpu,
                encoder,
                profile,
                FullscreenPassDesc {
                    label: "stage_unfocused_blur_up1",
                    color_view: &half.tex.view,
                    load: clear_zero,
                    pipeline: &pipes.kawase_up,
                    tex_bg: &quarter.bg_only,
                    uniform_offset: off,
                },
            );
        }

        let comp_bg = if sched.levels >= 1 {
            &fx_targets
                .half
                .as_ref()
                .expect("half allocated")
                .bg_composite_blur
        } else {
            &fx_targets.bg_scene_only
        };
        self.encode_fullscreen_pass(
            gpu,
            encoder,
            profile,
            FullscreenPassDesc {
                label: "stage_unfocused_composite",
                color_view: target.color_view,
                load: comp_load,
                pipeline: &pipes.composite_alpha,
                tex_bg: comp_bg,
                uniform_offset: sched.slot_composite,
            },
        );
    }

    /// Total tracked GPU bytes held by offscreen scene/depth/Kawase textures + uniform buffer.
    pub(super) fn gpu_bytes(&self) -> u64 {
        let tex_bytes: u64 = self.targets.values().map(FxTargets::gpu_bytes).sum();
        tex_bytes + self.uniform_cap
    }

    #[cfg(test)]
    pub(super) fn target_alloc_count(&self) -> u64 {
        self.target_alloc_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fx_params_layout_matches_wgsl() {
        assert_eq!(std::mem::size_of::<FxParams>(), 32);
        assert_eq!(std::mem::offset_of!(FxParams, blur_and_desat), 0);
        assert_eq!(std::mem::offset_of!(FxParams, dim_and_flags), 16);
    }

    #[test]
    fn blur_schedule_is_continuous_and_respects_resolution_caps() {
        let zero = compute_blur_schedule(0.0, 640, 400);
        assert_eq!(zero.levels, 0);
        assert_eq!(zero.blur_mix, 0.0);

        let tiny = compute_blur_schedule(0.5, 640, 400);
        assert_eq!(tiny.levels, 1);
        assert!(tiny.blur_mix > 0.1 && tiny.blur_mix < 0.5, "{tiny:?}");

        let one = compute_blur_schedule(1.0, 640, 400);
        assert_eq!(one.levels, 1);
        assert!(one.blur_mix > tiny.blur_mix && one.blur_mix < 1.0);

        let full1 = compute_blur_schedule(1.5, 640, 400);
        assert_eq!(full1.levels, 1);
        assert!((full1.blur_mix - 1.0).abs() < 1e-6);

        let two = compute_blur_schedule(10.0, 640, 400);
        assert_eq!(two.levels, 2);
        assert!((two.blur_mix - 1.0).abs() < 1e-6);

        let three = compute_blur_schedule(28.0, 640, 400);
        assert_eq!(three.levels, 3);
        assert!(three.offsets[2] > 1.0);

        // Tiny target clamps pyramid depth cleanly.
        assert_eq!(compute_blur_schedule(32.0, 2, 2).levels, 1);
        assert_eq!(compute_blur_schedule(32.0, 6, 6).levels, 2);
        // Non-finite blur safely collapses to disabled.
        assert_eq!(compute_blur_schedule(f32::NAN, 640, 400).levels, 0);
    }
}
