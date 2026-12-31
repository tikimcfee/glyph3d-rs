//! Stage L — the pooled view target + composite machinery (L3) and the
//! lazy selection mask/tint resources (L4): the single primary `POOL_FORMAT`
//! color target + depth allocated up front, with the ping-pong tint target
//! (`color_b`) and `Rgba8Unorm` selection mask allocated lazily only on the
//! first frame carrying an active selection (cutting idle `ViewTarget` VRAM
//! in half: `-12.8 MiB` at 1600×1000, `-66.4 MiB` at 3840×2160).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use glyph_field::Footprint;
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::{FieldTargets, PipeMode};

use super::pipelines::ScenePipelineCache;

/// Pooled view-target format: matches the offscreen oracle's target exactly.
pub(super) const POOL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Both scene pipelines (glyph + backdrop) are non-MSAA. The pool's copy
/// composite is invalid on multisample targets — this was a silent
/// assumption before L3; now it is loud at both ends (the pipeline
/// multisample states and ViewTarget::new's assert).
pub(super) const SCENE_SAMPLE_COUNT: u32 = 1;

/// The persistent half of the composite: shared `ScenePipelineCache`, per-renderer
/// cached composite pipelines keyed per target `wgpu::TextureFormat` (cloned handles
/// backed by `scene_cache`), current `ViewTarget`, and lazily built `SelectionFx`.
pub(super) struct CompositeState {
    pub(super) scene_cache: Arc<ScenePipelineCache>,
    pub(super) pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    pub(super) target: Option<ViewTarget>,
    /// Stage L (L4): selection mask/tint machinery, built lazily on the first frame
    /// with an active selection (`frame.selection.is_some()`). Zero `PipeMode::Mask`
    /// or `fs_tint` shader compilation on scenes without a selection.
    pub(super) selection_fx: Option<SelectionFx>,
}

impl CompositeState {
    /// Ensure a composite render pipeline targeting `color_format` is cached.
    pub(super) fn ensure_pipeline(
        &mut self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
    ) {
        let cache = &self.scene_cache;
        self.pipelines
            .entry(color_format)
            .or_insert_with(|| cache.composite_pipeline(device, color_format));
    }

    /// Lazily build and cache [`SelectionFx`] (`PipeMode::Mask` + `fs_tint`) when a
    /// frame carries an active selection.
    ///
    /// Lock ordering: acquires `pipelines` alone, releases it, then acquires
    /// `self.scene_cache` alone — zero nested locks.
    pub(super) fn ensure_selection_fx(
        &mut self,
        device: &wgpu::Device,
        pipelines: &Arc<Mutex<DerivedPipelines>>,
        footprint: Footprint,
    ) {
        if self.selection_fx.is_some() {
            return;
        }
        let mask_pipeline = {
            let mut pl = pipelines.lock().unwrap_or_else(|e| e.into_inner());
            let mask_targets =
                FieldTargets::flat(MASK_FORMAT, SCENE_SAMPLE_COUNT, footprint, PipeMode::Mask);
            pl.pipeline(device, mask_targets, None).clone()
        };
        self.selection_fx = Some(super::pipelines::build_selection_fx(
            device,
            &self.scene_cache,
            mask_pipeline,
        ));
    }
}

/// The per-size half: primary pool color target + depth allocated up front;
/// ping-pong tint target (`color_b`) and selection mask allocated lazily only
/// when a selection is rendered.
pub(super) struct ViewTarget {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) color_a: wgpu::Texture,
    pub(super) color_view_a: wgpu::TextureView,
    pub(super) depth: wgpu::TextureView,
    pub(super) bind_group_a: wgpu::BindGroup,
    /// Stage L (L4): ping-pong target + selection mask + tint bind group, allocated
    /// lazily on first active selection (`None` when no selection has been drawn).
    pub(super) selection: Option<SelectionTargets>,
}

/// Stage L (L4): lazily allocated selection mask target + ping-pong tinted color target.
pub(super) struct SelectionTargets {
    pub(super) color_b: wgpu::Texture,
    pub(super) color_view_b: wgpu::TextureView,
    pub(super) bind_group_b: wgpu::BindGroup,
    pub(super) mask_view: wgpu::TextureView,
    /// Tint-pass bind group: `color_view_a` + sampler + `mask_view` + tint uniform.
    pub(super) tint_bg: wgpu::BindGroup,
}

/// Stage L (L4): mask/tint pass resources.
pub(super) struct SelectionFx {
    /// Glyph geometry drawn into the mask: same glyph_field_derived.wgsl and the
    /// same per-chunk bind groups, blend disabled, `Rgba8Unorm` target.
    pub(super) mask_pipeline: wgpu::RenderPipeline,
    /// `composite.wgsl`'s `fs_tint`: `color_a` + mask → `color_b`, additive tint.
    pub(super) tint_pipeline: wgpu::RenderPipeline,
    pub(super) tint_bgl: wgpu::BindGroupLayout,
    /// Static tint uniform (shared via `ScenePipelineCache`).
    pub(super) tint_buf: wgpu::Buffer,
}

/// Stage L (L4): mask target format. `Rgba8Unorm` (not the sRGB pool format):
/// the mask is data (coverage in alpha), and the mask pipeline needs a
/// non-pool format to coexist with the glyph pipeline's sRGB target.
pub(super) const MASK_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn create_pool_color_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: SCENE_SAMPLE_COUNT,
        dimension: wgpu::TextureDimension::D2,
        format: POOL_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

fn create_composite_bind_group(
    device: &wgpu::Device,
    label: &str,
    bgl: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

impl ViewTarget {
    /// Allocate only the primary color target (`color_a`) and depth texture (`selection: None`).
    pub(super) fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) -> Self {
        assert_eq!(
            SCENE_SAMPLE_COUNT, 1,
            "L3: copy composite requires non-MSAA scene pipelines/targets"
        );
        let color_a = create_pool_color_texture(device, "view target A", width, height);
        let color_view_a = color_a.create_view(&Default::default());
        let bind_group_a =
            create_composite_bind_group(device, "composite bg A", bgl, &color_view_a, sampler);
        let depth =
            glyph_gpu::create_depth(device, wgpu::TextureFormat::Depth32Float, width, height);
        Self {
            width,
            height,
            color_a,
            color_view_a,
            depth,
            bind_group_a,
            selection: None,
        }
    }

    /// Lazily allocate the ping-pong color target (`color_b`), `Rgba8Unorm` selection
    /// mask texture, and tint bind group on the first frame carrying an active selection.
    pub(super) fn ensure_selection(
        &mut self,
        device: &wgpu::Device,
        bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        fx: &SelectionFx,
    ) -> &SelectionTargets {
        if self.selection.is_none() {
            let color_b =
                create_pool_color_texture(device, "view target B", self.width, self.height);
            let color_view_b = color_b.create_view(&Default::default());
            let bind_group_b =
                create_composite_bind_group(device, "composite bg B", bgl, &color_view_b, sampler);
            let mask_texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("selection mask"),
                size: wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: MASK_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let mask_view = mask_texture.create_view(&Default::default());
            let tint_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("tint bg A"),
                layout: &fx.tint_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&self.color_view_a),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&mask_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: fx.tint_buf.as_entire_binding(),
                    },
                ],
            });
            self.selection = Some(SelectionTargets {
                color_b,
                color_view_b,
                bind_group_b,
                mask_view,
                tint_bg,
            });
        }
        self.selection
            .as_ref()
            .expect("selection targets initialized")
    }
}
