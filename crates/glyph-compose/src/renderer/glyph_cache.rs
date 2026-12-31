//! Lazy `R8Unorm` (or `Rgba8Unorm`) glyph coverage cache and `stage_glyph_bake` pass encoding.
//!
//! Desktop `AnalyticSlug` sessions keep [`StageCompositor::glyph_cache`] at `None` (zero VRAM and
//! zero cache pipelines) until a frame requests [`crate::GlyphRenderMode::CachedAtlas`].

use std::ops::Range;

use glam::{Mat4, Vec3};
use glyph_field::{
    split_at_chunks, FieldParams, GlesDrawUniform, GlyphField, GroupRow, ItemParamsGpu,
    FIELD_FLAG_BAKE_SQRT,
};
use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedSlot};
use glyph_font::{GlyphCacheAtlas, GlyphCacheSync, PendingGlyphBake};
use glyph_gpu::gpu::GpuContext;
use glyph_gpu::{
    FieldFrameResources, FieldLayouts, GlesFrameResources, GlyphFieldGpu, GROUP_ATLAS, GROUP_FRAME,
};

use crate::batch::{hud_view_proj_y_up, FieldCameraUniform};

use super::frame_buffers::{GrowBuffer, UI_FIELD_BLOCK_SLOTS};
use super::render::READBACK_WAIT;
use super::{lock_or_recover, StageCompositor};

/// Number of rotating bake-upload buffer slots owned by [`GlyphCacheGpu`] so consecutive
/// `stage_glyph_bake` submits never overwrite in-flight Freedreno GLES 3.1 TBDR vertex/uniform
/// buffers before the previous submit finishes executing.
pub(super) const GLYPH_BAKE_RING_SLOTS: usize = 4;

/// Desktop `@group(0)` bindings for the lazy glyph-cache bake pass.
struct DesktopBakeFrame {
    _groups_buf: wgpu::Buffer,
    _clip_boxes_buf: wgpu::Buffer,
    frame_bg: wgpu::BindGroup,
}

/// GLES 3.1 `@group(0)` bindings for the lazy glyph-cache bake pass.
pub(super) struct GlesBakeFrame {
    draw_buf: GrowBuffer,
    frame_bg: wgpu::BindGroup,
}

/// One disjoint upload slot (`DerivedFieldGpu` + optional GLES dynamic uniform buffer) for a
/// `stage_glyph_bake` pass inside [`GlyphCacheGpu`].
pub(super) struct GlyphBakeSlot {
    bake_field: DerivedField,
    bake_field_gpu: DerivedFieldGpu,
    desktop_tables: bool,
    item_table_cap: usize,
    pub(super) gles_bake: Option<GlesBakeFrame>,
}

impl GlyphBakeSlot {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, layouts: &FieldLayouts) -> Self {
        let bake_field = DerivedField::new_empty_with_capacity(
            256,
            UI_FIELD_BLOCK_SLOTS,
            &[ItemParamsGpu::default()],
        );
        let bake_field_gpu =
            DerivedFieldGpu::new_with_layouts(device, queue, &bake_field, layouts, READBACK_WAIT);
        Self {
            bake_field,
            bake_field_gpu,
            desktop_tables: layouts.has_desktop_layouts(),
            item_table_cap: 1,
            gles_bake: None,
        }
    }

    fn buffer_bytes(&self) -> u64 {
        let slot_bytes: u64 = self
            .bake_field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let desktop_table_bytes = if self.desktop_tables {
            let item_bytes =
                (self.item_table_cap as u64) * (std::mem::size_of::<ItemParamsGpu>() as u64);
            let override_bytes = (self.bake_field.group_overrides().len() as u64)
                * (std::mem::size_of::<u32>() as u64);
            item_bytes + override_bytes
        } else {
            0
        };
        let gles_bytes = self.gles_bake.as_ref().map_or(0, |g| g.draw_buf.cap);
        slot_bytes + desktop_table_bytes + gles_bytes
    }
}

/// Shared GPU `R8Unorm` (or `Rgba8Unorm` fallback) coverage atlas backing
/// [`crate::GlyphRenderMode::CachedAtlas`]. Missed monochrome outlines & sprites are baked once via the
/// unified `DerivedPipelines` (`PipeMode::Mask`) + `SharedGlyphAtlas` into this atlas; `MODE_BITMAP`
/// colour emojis and oversized glyphs bypass it directly to `DerivedField`.
pub(super) struct GlyphCacheGpu {
    pub(super) atlas: GlyphCacheAtlas,
    pub(super) format: wgpu::TextureFormat,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    pub(super) sample_bind_group: wgpu::BindGroup,
    pub(super) bake_slots: [GlyphBakeSlot; GLYPH_BAKE_RING_SLOTS],
    pub(super) bake_slot_cursor: usize,
    bake_camera_buf: wgpu::Buffer,
    pub(super) bake_params_buf: wgpu::Buffer,
    desktop_bake: Option<DesktopBakeFrame>,
}

impl GlyphCacheGpu {
    pub(super) fn inv_size(&self) -> [f32; 2] {
        [
            1.0 / f32::from(self.atlas.width()),
            1.0 / f32::from(self.atlas.height()),
        ]
    }

    pub(super) fn texture_bytes(&self) -> u64 {
        let bpp = u64::from(self.format.block_copy_size(None).unwrap_or(1));
        u64::from(self.atlas.width()) * u64::from(self.atlas.height()) * bpp
    }

    pub(super) fn bake_buffer_bytes(&self) -> u64 {
        let slots: u64 = self
            .bake_slots
            .iter()
            .map(GlyphBakeSlot::buffer_bytes)
            .sum();
        let desktop_bake = self
            .desktop_bake
            .as_ref()
            .map_or(0, |d| d._groups_buf.size() + d._clip_boxes_buf.size());
        slots + self.bake_camera_buf.size() + self.bake_params_buf.size() + desktop_bake
    }
}

fn create_gles_bake_frame(
    device: &wgpu::Device,
    layouts: &FieldLayouts,
    bake_camera_buf: &wgpu::Buffer,
    bake_params_buf: &wgpu::Buffer,
    stride: u32,
) -> GlesBakeFrame {
    let draw_buf = GrowBuffer::new(
        device,
        "glyph-compose gles glyph bake draws",
        wgpu::BufferUsages::UNIFORM,
        u64::from(stride) * 32,
    );
    let frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles glyph bake bg (g0)",
        &GlesFrameResources {
            camera: bake_camera_buf,
            params: bake_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    GlesBakeFrame { draw_buf, frame_bg }
}

pub(super) fn pick_glyph_cache_format(adapter: &wgpu::Adapter) -> Option<wgpu::TextureFormat> {
    let required_usages =
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    for fmt in [
        wgpu::TextureFormat::R8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
    ] {
        let features = adapter.get_texture_format_features(fmt);
        if features.allowed_usages.contains(required_usages)
            && features
                .flags
                .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
        {
            return Some(fmt);
        }
    }
    None
}

pub(super) fn glyph_bake_field_params(softness: f32) -> FieldParams {
    // `FIELD_FLAG_TARGET_SRGB` is clear during bake, so raw linear geometric coverage is baked at
    // the exact active `softness` filter width and sqrt-encoded in `R8Unorm` (`FIELD_FLAG_BAKE_SQRT`)
    // so low coverages keep sub-LSB precision when `stage_cells_cached` applies `text_gamma < 1.0`.
    let mut fp = FieldParams::stage(1, false, 1.0, softness);
    fp.flags |= FIELD_FLAG_BAKE_SQRT;
    fp
}

fn create_glyph_cache(
    gpu: &GpuContext,
    quad_bgl: &wgpu::BindGroupLayout,
    layouts: &FieldLayouts,
    sampler: &wgpu::Sampler,
    text_softness: f32,
) -> Option<GlyphCacheGpu> {
    let format = pick_glyph_cache_format(&gpu.adapter)?;
    let max_dim = gpu.device.limits().max_texture_dimension_2d;
    let dim: u16 = if max_dim >= 1024 { 1024 } else { 512 };
    if u32::from(dim) > max_dim {
        return None;
    }

    let device = &gpu.device;
    let queue = &gpu.queue;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("glyph-compose glyph coverage cache"),
        size: wgpu::Extent3d {
            width: u32::from(dim),
            height: u32::from(dim),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let sample_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph-compose glyph coverage cache bg"),
        layout: quad_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });

    let dim_f = f32::from(dim);
    let bake_cam = FieldCameraUniform::new(
        hud_view_proj_y_up((dim_f, dim_f)),
        Vec3::ZERO,
        (dim_f, dim_f),
        1.0,
    );
    let bake_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose glyph cache bake camera"),
        size: std::mem::size_of::<FieldCameraUniform>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&bake_camera_buf, 0, bytemuck::bytes_of(&bake_cam));

    let bake_params = glyph_bake_field_params(text_softness);
    let bake_params_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose glyph cache bake params"),
        size: std::mem::size_of::<FieldParams>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&bake_params_buf, 0, bytemuck::bytes_of(&bake_params));

    let desktop_bake = layouts.has_desktop_layouts().then(|| {
        let identity_group = GroupRow::default();
        let groups_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose glyph cache bake groups"),
            size: std::mem::size_of::<GroupRow>() as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&groups_buf, 0, bytemuck::bytes_of(&identity_group));

        let identity_clip = Mat4::IDENTITY.to_cols_array();
        let clip_boxes_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose glyph cache bake clip boxes"),
            size: 64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&clip_boxes_buf, 0, bytemuck::bytes_of(&identity_clip));

        let frame_bg = layouts.create_frame_bind_group(
            device,
            "glyph-compose glyph cache bake bg (g0)",
            &FieldFrameResources {
                camera: &bake_camera_buf,
                params: &bake_params_buf,
                groups: &groups_buf,
                clip_boxes: &clip_boxes_buf,
            },
        );
        DesktopBakeFrame {
            _groups_buf: groups_buf,
            _clip_boxes_buf: clip_boxes_buf,
            frame_bg,
        }
    });

    let bake_slots = std::array::from_fn(|_| GlyphBakeSlot::new(device, queue, layouts));

    Some(GlyphCacheGpu {
        atlas: GlyphCacheAtlas::new(dim, dim),
        format,
        _texture: texture,
        view,
        sample_bind_group,
        bake_slots,
        bake_slot_cursor: 0,
        bake_camera_buf,
        bake_params_buf,
        desktop_bake,
    })
}

impl StageCompositor {
    /// Whether the GPU adapter supports the shared coverage cache required by
    /// [`crate::GlyphRenderMode::CachedAtlas`].
    #[must_use]
    pub fn supports_glyph_cache(&self) -> bool {
        self.glyph_cache_format.is_some()
    }

    /// Whether the lazy [`crate::GlyphRenderMode::CachedAtlas`] GPU texture and bake resources have been
    /// allocated yet (stays `false` in pure `AnalyticSlug` sessions).
    #[must_use]
    pub fn glyph_cache_allocated(&self) -> bool {
        self.glyph_cache.is_some()
    }

    /// Lazily allocate the shared `R8Unorm` (or `Rgba8Unorm`) glyph coverage cache on the first
    /// frame that requests [`crate::GlyphRenderMode::CachedAtlas`].
    pub(super) fn ensure_glyph_cache(&mut self, gpu: &GpuContext) {
        if self.glyph_cache.is_some() || self.glyph_cache_format.is_none() {
            return;
        }
        let cache = {
            let pipelines = lock_or_recover(&self.shared_pipelines);
            create_glyph_cache(
                gpu,
                &self.stage_pipelines.quad_bgl,
                pipelines.layouts(),
                &self.textures.sampler,
                self.text_config.softness,
            )
        };
        self.glyph_cache = cache;
    }

    pub(super) fn encode_glyph_bake_pass(
        &mut self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        sync: &GlyphCacheSync,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let Some(cache_format) = self.glyph_cache.as_ref().map(|c| c.format) else {
            return;
        };
        let bake_targets = self.bake_field_targets(cache_format);
        self.ensure_field_pipeline(&gpu.device, bake_targets);

        let mut gles_runs: Vec<(GlesDrawUniform, Range<u32>)> = Vec::new();
        let slot_count: u32;
        let bake_slot_idx: usize;
        {
            let cache = self.glyph_cache.as_mut().expect("checked");
            if !sync.bakes.is_empty() {
                bake_slot_idx = cache.bake_slot_cursor % GLYPH_BAKE_RING_SLOTS;
                cache.bake_slot_cursor = (bake_slot_idx + 1) % GLYPH_BAKE_RING_SLOTS;
                let mut sorted: Vec<&PendingGlyphBake> = sync.bakes.iter().collect();
                sorted.sort_unstable_by_key(|b| (b.entry.y, b.entry.width_px, b.entry.height_px));

                let mut items: Vec<ItemParamsGpu> = Vec::new();
                let mut slots: Vec<DerivedSlot> = Vec::with_capacity(sorted.len());
                let mut cur_key: Option<(u16, u16, u16)> = None;
                let mut cur_item_idx = 0u32;
                let mut cur_start = 0u32;
                let identity_group = GroupRow::default();

                for bake in &sorted {
                    let key = (bake.entry.y, bake.entry.width_px, bake.entry.height_px);
                    if cur_key != Some(key) {
                        if cur_key.is_some() {
                            let end = slots.len() as u32;
                            if self.gles_downlevel && end > cur_start {
                                gles_runs.push((
                                    GlesDrawUniform::new(
                                        identity_group,
                                        items[cur_item_idx as usize],
                                        None,
                                        0,
                                    ),
                                    cur_start..end,
                                ));
                            }
                        }
                        cur_key = Some(key);
                        cur_item_idx = items.len() as u32;
                        cur_start = slots.len() as u32;
                        items.push(ItemParamsGpu::terminal(
                            0,
                            0.0,
                            -f32::from(bake.entry.y),
                            0.0,
                            f32::from(bake.entry.width_px),
                            f32::from(bake.entry.height_px),
                            f32::from(bake.entry.height_px),
                            0.0,
                        ));
                    }
                    slots.push(DerivedSlot::cell(
                        f32::from(bake.entry.x),
                        0,
                        bake.key.slot,
                        1,
                        0xFFFF_FFFF,
                        cur_item_idx,
                    ));
                }
                if cur_key.is_some() {
                    let end = slots.len() as u32;
                    if self.gles_downlevel && end > cur_start {
                        gles_runs.push((
                            GlesDrawUniform::new(
                                identity_group,
                                items[cur_item_idx as usize],
                                None,
                                0,
                            ),
                            cur_start..end,
                        ));
                    }
                }

                slot_count = slots.len() as u32;
                let bake_slot = &mut cache.bake_slots[bake_slot_idx];
                bake_slot.bake_field.set_items(&items);
                if items.len() > bake_slot.item_table_cap {
                    bake_slot.item_table_cap = items.len().next_power_of_two();
                }
                bake_slot.bake_field.resize(slots.len());
                bake_slot.bake_field.write_slots_slice(0, &slots);
                let _ = bake_slot.bake_field_gpu.sync_field(
                    &gpu.device,
                    &gpu.queue,
                    &bake_slot.bake_field,
                );

                if self.gles_downlevel {
                    if bake_slot.gles_bake.is_none() {
                        let pipelines = lock_or_recover(&self.shared_pipelines);
                        bake_slot.gles_bake = Some(create_gles_bake_frame(
                            &gpu.device,
                            pipelines.layouts(),
                            &cache.bake_camera_buf,
                            &cache.bake_params_buf,
                            self.gles_draw_stride,
                        ));
                    }
                    let gstride = self.gles_draw_stride as usize;
                    let gbytes_len = gles_runs.len().max(1) * gstride;
                    self.gles_staging.clear();
                    self.gles_staging.resize(gbytes_len, 0);
                    for (i, (u, _)) in gles_runs.iter().enumerate() {
                        self.gles_staging
                            [i * gstride..i * gstride + std::mem::size_of::<GlesDrawUniform>()]
                            .copy_from_slice(bytemuck::bytes_of(u));
                    }
                    if let Some(gb) = bake_slot.gles_bake.as_mut() {
                        if gb
                            .draw_buf
                            .write(&gpu.device, &gpu.queue, &self.gles_staging)
                        {
                            let pipelines = lock_or_recover(&self.shared_pipelines);
                            gb.frame_bg = pipelines.layouts().create_gles_frame_bind_group(
                                &gpu.device,
                                "glyph-compose gles glyph bake bg (g0)",
                                &GlesFrameResources {
                                    camera: &cache.bake_camera_buf,
                                    params: &cache.bake_params_buf,
                                    draw_uniform: &gb.draw_buf.buf,
                                },
                            );
                        }
                    }
                }
            } else {
                bake_slot_idx = 0;
                slot_count = 0;
            }
        }

        let cache = self.glyph_cache.as_ref().expect("checked");
        let load = if sync.needs_clear {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("stage_glyph_bake"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &cache.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if slot_count > 0 {
            let bake_slot = &cache.bake_slots[bake_slot_idx];
            let shared_pipes = self.lock_pipelines();
            let shared_atlas = self.lock_atlas();
            let bake_pipe = self
                .stage_pipelines
                .override_field_pipeline(bake_targets)
                .or_else(|| shared_pipes.get_cached(bake_targets))
                .expect("bake pipeline ensured above");
            pass.set_pipeline(bake_pipe);
            pass.set_bind_group(GROUP_ATLAS, shared_atlas.bind_group(), &[]);
            let chunk_cap = bake_slot.bake_field.chunk_capacity().max(1);
            let mut chunk_draws: Vec<(u32, Range<u32>)> = Vec::with_capacity(4);
            if self.gles_downlevel {
                let gb = bake_slot
                    .gles_bake
                    .as_ref()
                    .expect("gles bake frame initialized above");
                for (idx, (_, range)) in gles_runs.iter().enumerate() {
                    let offset = (idx as u32) * self.gles_draw_stride;
                    pass.set_bind_group(GROUP_FRAME, &gb.frame_bg, &[offset]);
                    chunk_draws.clear();
                    for (c, r, _) in split_at_chunks(range.start, range.len() as u32, chunk_cap) {
                        chunk_draws.push((c, r));
                    }
                    bake_slot
                        .bake_field_gpu
                        .record_draws_gles(&mut pass, &chunk_draws);
                }
            } else {
                let db = cache
                    .desktop_bake
                    .as_ref()
                    .expect("desktop bake frame initialized");
                pass.set_bind_group(GROUP_FRAME, &db.frame_bg, &[]);
                for (c, r, _) in split_at_chunks(0, slot_count, chunk_cap) {
                    chunk_draws.push((c, r));
                }
                bake_slot
                    .bake_field_gpu
                    .record_draws(&mut pass, &chunk_draws);
            }
        }
    }
}
