//! Per-pass GPU upload buffers (`GrowBuffer`, `FrameBuffers`) and diff-gated slot syncing.
//!
//! Single-pass [`StageCompositor::render`] allocates only slot 0; [`StageCompositor::render_batch`]
//! grows a double-buffered ring of [`FrameBuffers`] slots so back-to-back submits never overwrite
//! in-flight uniform/vertex/field buffers on Freedreno GLES 3.1 TBDR.

use glam::{Mat4, Vec3};
use glyph_field::{
    FieldParams, GlesDrawUniform, GlyphField, GroupRow, ItemParamsGpu, FIELD_FLAG_DEBUG_OVERDRAW,
};
use glyph_field_derived::{DerivedField, DerivedFieldGpu};
use glyph_gpu::gpu::GpuContext;
use glyph_gpu::{FieldFrameResources, FieldLayouts, GlesFrameResources};

use crate::batch::{hud_view_proj_y_up, FieldCameraUniform, DRAW_UNIFORM_SIZE};

use super::plan::Plan;
use super::render::READBACK_WAIT;
use super::{lock_or_recover, StageCompositor};

/// Block capacity for the per-frame `UiText` `DerivedField`.
pub(super) const UI_FIELD_BLOCK_SLOTS: usize = 65_536;

/// A vertex/uniform/storage buffer that grows (doubling) to fit what is written to it.
pub(super) struct GrowBuffer {
    pub buf: wgpu::Buffer,
    pub cap: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl GrowBuffer {
    pub fn new(
        device: &wgpu::Device,
        label: &'static str,
        usage: wgpu::BufferUsages,
        cap: u64,
    ) -> Self {
        let usage = usage | wgpu::BufferUsages::COPY_DST;
        let cap = cap.max(256);
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: cap,
            usage,
            mapped_at_creation: false,
        });
        Self {
            buf,
            cap,
            usage,
            label,
        }
    }

    /// Write `bytes` from offset 0, growing first when needed. Returns whether it grew.
    pub fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> bool {
        let need = bytes.len() as u64;
        let mut grew = false;
        if need > self.cap {
            self.cap = need.next_power_of_two().max(256);
            self.buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: self.cap,
                usage: self.usage,
                mapped_at_creation: false,
            });
            grew = true;
        }
        if !bytes.is_empty() {
            queue.write_buffer(&self.buf, 0, bytes);
        }
        grew
    }
}

/// Desktop `@group(0)` storage-buffer frame bindings shared by world and HUD `DerivedField` draws.
pub(super) struct DesktopFieldFrame {
    groups_buf: GrowBuffer,
    clip_boxes_buf: GrowBuffer,
    pub(super) world_frame_bg: wgpu::BindGroup,
    pub(super) hud_frame_bg: wgpu::BindGroup,
    uploaded_groups: Vec<u8>,
    uploaded_clip_boxes: Vec<u8>,
}

/// GLES 3.1 `@group(0)` dynamic-uniform frame bindings (0 storage buffers anywhere).
pub(super) struct GlesFieldFrame {
    draw_buf: GrowBuffer,
    pub(super) world_frame_bg: wgpu::BindGroup,
    pub(super) hud_frame_bg: wgpu::BindGroup,
    uploaded_draws: Vec<u8>,
}

/// Disjoint per-pass GPU upload buffers for one [`StageCompositor`] render pass.
///
/// Single-pass [`StageCompositor::render`] allocates only slot 0 (zero extra VRAM).
/// [`StageCompositor::render_batch`] lazily grows a double-buffered ring of slots so multiple
/// offscreen passes encode into one `CommandEncoder` + one `queue.submit()` and back-to-back
/// submits never overwrite in-flight uniform/vertex/field buffers on Freedreno GLES 3.1 TBDR.
pub(super) struct FrameBuffers {
    world_camera_buf: wgpu::Buffer,
    hud_camera_buf: wgpu::Buffer,
    field_params_buf: wgpu::Buffer,
    uploaded_world_cam: Option<[u8; std::mem::size_of::<FieldCameraUniform>()]>,
    uploaded_hud_cam: Option<[u8; std::mem::size_of::<FieldCameraUniform>()]>,
    uploaded_field_params: Option<[u8; std::mem::size_of::<FieldParams>()]>,
    pub(super) desktop_frame: Option<DesktopFieldFrame>,
    pub(super) gles_frame: Option<GlesFieldFrame>,
    pub(super) ui_field: DerivedField,
    pub(super) ui_field_gpu: DerivedFieldGpu,
    ui_desktop_tables: bool,
    ui_item_table_cap: usize,
    uploaded_ui_items: Vec<u8>,
    uploaded_ui_slots: Vec<u8>,
    draw_buf: GrowBuffer,
    pub(super) draw_bind_group: wgpu::BindGroup,
    uploaded_draws: Vec<u8>,
    pub(super) shape_buf: GrowBuffer,
    uploaded_shapes: Vec<u8>,
    pub(super) cached_cell_buf: GrowBuffer,
    uploaded_cached_cells: Vec<u8>,
}

impl FrameBuffers {
    #[expect(
        clippy::too_many_arguments,
        reason = "allocates one self-contained per-pass GPU upload slot from compositor layouts"
    )]
    pub(super) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
        draw_bgl: &wgpu::BindGroupLayout,
        draw_stride: u64,
        gles_draw_stride: u32,
        gles_downlevel: bool,
        primary: bool,
    ) -> Self {
        let cam_size = std::mem::size_of::<FieldCameraUniform>() as u64;
        let world_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose world field camera"),
            size: cam_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let hud_camera_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose hud field camera"),
            size: cam_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let field_params_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose field params"),
            size: std::mem::size_of::<FieldParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let supports_desktop = layouts.has_desktop_layouts();
        let desktop_frame = supports_desktop.then(|| {
            let groups_buf = GrowBuffer::new(
                device,
                "glyph-compose field groups",
                wgpu::BufferUsages::STORAGE,
                64 * std::mem::size_of::<GroupRow>() as u64,
            );
            let clip_boxes_buf = GrowBuffer::new(
                device,
                "glyph-compose field clip boxes",
                wgpu::BufferUsages::STORAGE,
                16 * 64,
            );
            let world_frame_bg = layouts.create_frame_bind_group(
                device,
                "glyph-compose world field bg (g0)",
                &FieldFrameResources {
                    camera: &world_camera_buf,
                    params: &field_params_buf,
                    groups: &groups_buf.buf,
                    clip_boxes: &clip_boxes_buf.buf,
                },
            );
            let hud_frame_bg = layouts.create_frame_bind_group(
                device,
                "glyph-compose hud field bg (g0)",
                &FieldFrameResources {
                    camera: &hud_camera_buf,
                    params: &field_params_buf,
                    groups: &groups_buf.buf,
                    clip_boxes: &clip_boxes_buf.buf,
                },
            );
            DesktopFieldFrame {
                groups_buf,
                clip_boxes_buf,
                world_frame_bg,
                hud_frame_bg,
                uploaded_groups: Vec::new(),
                uploaded_clip_boxes: Vec::new(),
            }
        });
        let gles_frame = gles_downlevel.then(|| {
            create_gles_field_frame(
                device,
                layouts,
                &world_camera_buf,
                &hud_camera_buf,
                &field_params_buf,
                gles_draw_stride,
            )
        });
        let ui_initial_cap = if primary { 4096 } else { 256 };
        let ui_field = DerivedField::new_empty_with_capacity(
            ui_initial_cap,
            UI_FIELD_BLOCK_SLOTS,
            &[ItemParamsGpu::default()],
        );
        let ui_field_gpu =
            DerivedFieldGpu::new_with_layouts(device, queue, &ui_field, layouts, READBACK_WAIT);
        let draw_initial_slots = if primary { 64 } else { 16 };
        let draw_buf = GrowBuffer::new(
            device,
            "glyph-compose draws",
            wgpu::BufferUsages::UNIFORM,
            draw_stride * draw_initial_slots,
        );
        let draw_bind_group = draw_bind_group(device, draw_bgl, &draw_buf.buf);
        let shape_initial_cap = if primary { 64 * 1024 } else { 8 * 1024 };
        let shape_buf = GrowBuffer::new(
            device,
            "glyph-compose shapes",
            wgpu::BufferUsages::VERTEX,
            shape_initial_cap,
        );
        let cached_cell_buf = GrowBuffer::new(
            device,
            "glyph-compose cached cells",
            wgpu::BufferUsages::VERTEX,
            256,
        );
        Self {
            world_camera_buf,
            hud_camera_buf,
            field_params_buf,
            uploaded_world_cam: None,
            uploaded_hud_cam: None,
            uploaded_field_params: None,
            desktop_frame,
            gles_frame,
            ui_field,
            ui_field_gpu,
            ui_desktop_tables: supports_desktop,
            ui_item_table_cap: 1,
            uploaded_ui_items: Vec::new(),
            uploaded_ui_slots: Vec::new(),
            draw_buf,
            draw_bind_group,
            uploaded_draws: Vec::new(),
            shape_buf,
            uploaded_shapes: Vec::new(),
            cached_cell_buf,
            uploaded_cached_cells: Vec::new(),
        }
    }

    pub(super) fn buffer_bytes(&self) -> u64 {
        let ui_field_bytes: u64 = self
            .ui_field_gpu
            .storage()
            .chunks()
            .iter()
            .map(|c| c.buffer.size())
            .sum();
        let ui_desktop_table_bytes = if self.ui_desktop_tables {
            let item_bytes =
                (self.ui_item_table_cap as u64) * (std::mem::size_of::<ItemParamsGpu>() as u64);
            let override_bytes = (self.ui_field.group_overrides().len() as u64)
                * (std::mem::size_of::<u32>() as u64);
            item_bytes + override_bytes
        } else {
            0
        };
        let desktop_frame_bytes = self
            .desktop_frame
            .as_ref()
            .map_or(0, |f| f.groups_buf.cap + f.clip_boxes_buf.cap);
        let gles_frame_bytes = self.gles_frame.as_ref().map_or(0, |f| f.draw_buf.cap);
        let uniform_bytes = self.world_camera_buf.size()
            + self.hud_camera_buf.size()
            + self.field_params_buf.size();
        self.draw_buf.cap
            + self.shape_buf.cap
            + self.cached_cell_buf.cap
            + uniform_bytes
            + ui_field_bytes
            + ui_desktop_table_bytes
            + desktop_frame_bytes
            + gles_frame_bytes
    }
}

/// Upload `bytes` into `buf` only when non-empty and different from `uploaded`. Returns whether
/// `buf` reallocated (`GrowBuffer::write`).
fn sync_grow_buf(
    buf: &mut GrowBuffer,
    uploaded: &mut Vec<u8>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bytes: &[u8],
    uploaded_bytes: &mut u64,
) -> bool {
    if bytes.is_empty() || uploaded.as_slice() == bytes {
        return false;
    }
    let grew = buf.write(device, queue, bytes);
    uploaded.clear();
    uploaded.extend_from_slice(bytes);
    *uploaded_bytes += bytes.len() as u64;
    grew
}

fn sync_fixed_uniform<const N: usize>(
    buf: &wgpu::Buffer,
    uploaded: &mut Option<[u8; N]>,
    queue: &wgpu::Queue,
    bytes: &[u8],
    uploaded_bytes: &mut u64,
) {
    if uploaded
        .as_ref()
        .is_some_and(|prev| prev.as_slice() == bytes)
    {
        return;
    }
    queue.write_buffer(buf, 0, bytes);
    let mut copy = [0u8; N];
    copy.copy_from_slice(bytes);
    *uploaded = Some(copy);
    *uploaded_bytes += bytes.len() as u64;
}

fn create_gles_field_frame(
    device: &wgpu::Device,
    layouts: &FieldLayouts,
    world_camera_buf: &wgpu::Buffer,
    hud_camera_buf: &wgpu::Buffer,
    field_params_buf: &wgpu::Buffer,
    stride: u32,
) -> GlesFieldFrame {
    let draw_buf = GrowBuffer::new(
        device,
        "glyph-compose gles field draws",
        wgpu::BufferUsages::UNIFORM,
        u64::from(stride) * 64,
    );
    let world_frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles world field bg (g0)",
        &GlesFrameResources {
            camera: world_camera_buf,
            params: field_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    let hud_frame_bg = layouts.create_gles_frame_bind_group(
        device,
        "glyph-compose gles hud field bg (g0)",
        &GlesFrameResources {
            camera: hud_camera_buf,
            params: field_params_buf,
            draw_uniform: &draw_buf.buf,
        },
    );
    GlesFieldFrame {
        draw_buf,
        world_frame_bg,
        hud_frame_bg,
        uploaded_draws: Vec::new(),
    }
}

fn draw_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buf: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph-compose draw bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: buf,
                offset: 0,
                size: wgpu::BufferSize::new(DRAW_UNIFORM_SIZE),
            }),
        }],
    })
}

impl StageCompositor {
    #[expect(
        clippy::too_many_arguments,
        reason = "uploads all per-pass uniform, shape, cached-cell, and unified field buffers into one FrameBuffers slot"
    )]
    pub(super) fn upload_slot(
        &mut self,
        gpu: &GpuContext,
        slot_idx: usize,
        plan: &Plan,
        world_view_proj: Mat4,
        logical_viewport: (f32, f32),
        physical_viewport: (f32, f32),
        scale: f32,
        target_srgb: bool,
        overdraw: bool,
    ) -> u64 {
        let device = &gpu.device;
        let queue = &gpu.queue;
        let draw_stride = self.draw_stride as usize;
        let gles_downlevel = self.gles_downlevel;
        let gles_draw_stride = self.gles_draw_stride;
        let text_gamma = self.text_config.gamma;
        let text_softness = self.text_config.softness;
        let draw_bgl = &self.stage_pipelines.draw_bgl;
        let shared_pipelines = &self.shared_pipelines;
        let draw_staging = &mut self.draw_staging;
        let gles_staging = &mut self.gles_staging;
        let slot = &mut self.frame_slots[slot_idx];
        let mut uploaded_bytes = 0u64;

        let draw_bytes_len = plan.draws.len().max(1) * draw_stride;
        draw_staging.clear();
        draw_staging.resize(draw_bytes_len, 0);
        for (i, d) in plan.draws.iter().enumerate() {
            draw_staging[i * draw_stride..i * draw_stride + DRAW_UNIFORM_SIZE as usize]
                .copy_from_slice(bytemuck::bytes_of(d));
        }
        if sync_grow_buf(
            &mut slot.draw_buf,
            &mut slot.uploaded_draws,
            device,
            queue,
            draw_staging,
            &mut uploaded_bytes,
        ) {
            slot.draw_bind_group = draw_bind_group(device, draw_bgl, &slot.draw_buf.buf);
        }
        let _ = sync_grow_buf(
            &mut slot.shape_buf,
            &mut slot.uploaded_shapes,
            device,
            queue,
            bytemuck::cast_slice(&plan.shapes),
            &mut uploaded_bytes,
        );
        if !plan.cached_cells.is_empty() {
            let _ = sync_grow_buf(
                &mut slot.cached_cell_buf,
                &mut slot.uploaded_cached_cells,
                device,
                queue,
                bytemuck::cast_slice(&plan.cached_cells),
                &mut uploaded_bytes,
            );
        }

        // Unified `DerivedField` per-pass cameras & params.
        let world_cam =
            FieldCameraUniform::new(world_view_proj, Vec3::ZERO, physical_viewport, scale);
        let hud_cam = FieldCameraUniform::new(
            hud_view_proj_y_up(logical_viewport),
            Vec3::ZERO,
            physical_viewport,
            scale,
        );
        let mut field_params = FieldParams::stage(
            plan.field_groups.len() as u32,
            target_srgb,
            text_gamma,
            text_softness,
        );
        if overdraw {
            field_params.flags |= FIELD_FLAG_DEBUG_OVERDRAW;
        }
        sync_fixed_uniform(
            &slot.world_camera_buf,
            &mut slot.uploaded_world_cam,
            queue,
            bytemuck::bytes_of(&world_cam),
            &mut uploaded_bytes,
        );
        sync_fixed_uniform(
            &slot.hud_camera_buf,
            &mut slot.uploaded_hud_cam,
            queue,
            bytemuck::bytes_of(&hud_cam),
            &mut uploaded_bytes,
        );
        sync_fixed_uniform(
            &slot.field_params_buf,
            &mut slot.uploaded_field_params,
            queue,
            bytemuck::bytes_of(&field_params),
            &mut uploaded_bytes,
        );

        if gles_downlevel {
            if slot.gles_frame.is_none() {
                let gf = {
                    let pipelines = lock_or_recover(shared_pipelines);
                    create_gles_field_frame(
                        device,
                        pipelines.layouts(),
                        &slot.world_camera_buf,
                        &slot.hud_camera_buf,
                        &slot.field_params_buf,
                        gles_draw_stride,
                    )
                };
                slot.gles_frame = Some(gf);
            }
            let gstride = gles_draw_stride as usize;
            let gbytes_len = plan.gles_draws.len().max(1) * gstride;
            gles_staging.clear();
            gles_staging.resize(gbytes_len, 0);
            for (i, u) in plan.gles_draws.iter().enumerate() {
                gles_staging[i * gstride..i * gstride + std::mem::size_of::<GlesDrawUniform>()]
                    .copy_from_slice(bytemuck::bytes_of(u));
            }
            if let Some(gf) = slot.gles_frame.as_mut() {
                if sync_grow_buf(
                    &mut gf.draw_buf,
                    &mut gf.uploaded_draws,
                    device,
                    queue,
                    gles_staging,
                    &mut uploaded_bytes,
                ) {
                    let pipelines = lock_or_recover(shared_pipelines);
                    let layouts = pipelines.layouts();
                    gf.world_frame_bg = layouts.create_gles_frame_bind_group(
                        device,
                        "glyph-compose gles world field bg (g0)",
                        &GlesFrameResources {
                            camera: &slot.world_camera_buf,
                            params: &slot.field_params_buf,
                            draw_uniform: &gf.draw_buf.buf,
                        },
                    );
                    gf.hud_frame_bg = layouts.create_gles_frame_bind_group(
                        device,
                        "glyph-compose gles hud field bg (g0)",
                        &GlesFrameResources {
                            camera: &slot.hud_camera_buf,
                            params: &slot.field_params_buf,
                            draw_uniform: &gf.draw_buf.buf,
                        },
                    );
                }
            }
        } else if let Some(df) = slot.desktop_frame.as_mut() {
            let grew_groups = sync_grow_buf(
                &mut df.groups_buf,
                &mut df.uploaded_groups,
                device,
                queue,
                bytemuck::cast_slice(&plan.field_groups),
                &mut uploaded_bytes,
            );
            let identity_clip = [Mat4::IDENTITY.to_cols_array()];
            let clip_slice: &[[f32; 16]] = if plan.field_clip_boxes.is_empty() {
                &identity_clip
            } else {
                &plan.field_clip_boxes
            };
            let grew_clips = sync_grow_buf(
                &mut df.clip_boxes_buf,
                &mut df.uploaded_clip_boxes,
                device,
                queue,
                bytemuck::cast_slice(clip_slice),
                &mut uploaded_bytes,
            );
            if grew_groups || grew_clips {
                let pipelines = lock_or_recover(shared_pipelines);
                let layouts = pipelines.layouts();
                df.world_frame_bg = layouts.create_frame_bind_group(
                    device,
                    "glyph-compose world field bg (g0)",
                    &FieldFrameResources {
                        camera: &slot.world_camera_buf,
                        params: &slot.field_params_buf,
                        groups: &df.groups_buf.buf,
                        clip_boxes: &df.clip_boxes_buf.buf,
                    },
                );
                df.hud_frame_bg = layouts.create_frame_bind_group(
                    device,
                    "glyph-compose hud field bg (g0)",
                    &FieldFrameResources {
                        camera: &slot.hud_camera_buf,
                        params: &slot.field_params_buf,
                        groups: &df.groups_buf.buf,
                        clip_boxes: &df.clip_boxes_buf.buf,
                    },
                );
            }
        }

        if !plan.ui_slots.is_empty() {
            let items_bytes: &[u8] = bytemuck::cast_slice(&plan.ui_items);
            let slots_bytes: &[u8] = bytemuck::cast_slice(&plan.ui_slots);
            let items_changed = slot.uploaded_ui_items.as_slice() != items_bytes;
            let slots_changed = slot.uploaded_ui_slots.as_slice() != slots_bytes;
            if items_changed {
                slot.ui_field.set_items(&plan.ui_items);
                if plan.ui_items.len() > slot.ui_item_table_cap {
                    slot.ui_item_table_cap = plan.ui_items.len().next_power_of_two();
                }
                slot.uploaded_ui_items.clear();
                slot.uploaded_ui_items.extend_from_slice(items_bytes);
            }
            if slots_changed {
                slot.ui_field.resize(plan.ui_slots.len());
                slot.ui_field.write_slots_slice(0, &plan.ui_slots);
                slot.uploaded_ui_slots.clear();
                slot.uploaded_ui_slots.extend_from_slice(slots_bytes);
            }
            if items_changed || slots_changed {
                let sync = slot.ui_field_gpu.sync_field(device, queue, &slot.ui_field);
                uploaded_bytes += sync.slot_bytes_uploaded
                    + sync.item_bytes_uploaded
                    + sync.override_bytes_uploaded;
            }
        }

        uploaded_bytes
    }
}
