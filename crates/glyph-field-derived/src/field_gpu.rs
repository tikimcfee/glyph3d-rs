//! [`DerivedFieldGpu`]: device buffers (`SlotStorage`, and on desktop adapters
//! `item_table` + `group_overrides`) and `@group(2)` per-chunk bind groups for
//! a [`crate::DerivedField`].
//!
//! Two construction modes:
//! - [`DerivedFieldGpu::new_with_layouts`]: lightweight per-field buffers sharing
//!   a host's central [`crate::DerivedPipelines`] (zero duplicate shaders/pipelines
//!   for Stage's terminals and UI layers).
//! - [`DerivedFieldGpu::new`]: standalone scene field owning its own
//!   [`crate::DerivedPipelines`] for `glyph-engine` / `GlyphRenderer`.
//!
//! On GLES 3.1 adapters (`max_storage_buffers_per_shader_stage == 0`), neither
//! `item_table`/`group_overrides` SSBOs nor `@group(2)` bind groups are created;
//! `SlotStorage` uses `VERTEX | COPY_DST | COPY_SRC` and draws stream through
//! [`glyph_field::GlyphFieldGpu::record_draws_gles`].

use std::ops::Range;

use glyph_field::{
    FieldCore, FieldLayouts, FieldTargets, GlyphField, GlyphFieldGpu, ItemParamsGpu, PipeMode,
    SlotStorage, SyncStats,
};
use wgpu::util::DeviceExt;

use crate::pipeline::{DerivedPipelines, BINDING_GROUP_OVERRIDES, BINDING_ITEM_TABLE};
use crate::slot::DerivedSlot;
use crate::upload::LABELS;

const ITEM_BYTES: u64 = std::mem::size_of::<ItemParamsGpu>() as u64;

struct OwnedPipelines {
    pipelines: DerivedPipelines,
    normal_targets: FieldTargets,
}

struct DesktopTables {
    item_table: wgpu::Buffer,
    item_table_cap: usize,
    item_table_uploaded: u64,
    group_overrides: wgpu::Buffer,
    overrides_uploaded: u64,
}

/// The device copy of a Derived field's blocks, growable `item_table`, and
/// `group_overrides`, plus per-chunk `@group(2)` bind groups.
pub struct DerivedFieldGpu {
    core: FieldCore<DerivedSlot>,
    /// Present on desktop adapters (`FieldLayouts::has_desktop_layouts`); `None` on
    /// GLES 3.1 where `item` and `group` stream via dynamic `GlesDrawUniform`.
    desktop_tables: Option<DesktopTables>,
    owned_pipelines: Option<OwnedPipelines>,
}

impl DerivedFieldGpu {
    /// Lightweight constructor for hosts that own a shared [`DerivedPipelines`]
    /// (`StageCompositor`, `WorldFieldHost`): allocates only per-field GPU buffers
    /// and `@group(2)` bind groups, compiling zero shaders or pipelines.
    pub fn new_with_layouts(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
        layouts: &FieldLayouts,
        wait_limit: std::time::Duration,
    ) -> Self {
        let storage = {
            let mut slots = field.host_slots_mut();
            let storage = SlotStorage::from_host_slots(device, queue, &slots, &LABELS, wait_limit);
            // Mark every uploaded block clean immediately so even the very first
            // streaming edit after construction uploads only its dirty sub-range.
            for k in 0..slots.blocks().len() {
                let ver = slots.version(k);
                slots.mark_clean(k, ver);
            }
            storage
        };

        let (desktop_tables, core) = if layouts.has_desktop_layouts() {
            let items = field.item_table();
            let item_table_cap = items.len().max(1);
            let item_table = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("derived item table"),
                contents: bytemuck::cast_slice(items),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });
            let group_overrides = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("derived group overrides"),
                contents: bytemuck::cast_slice(&field.group_overrides()),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });
            let extra_entries = [
                wgpu::BindGroupEntry {
                    binding: BINDING_ITEM_TABLE,
                    resource: item_table.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_GROUP_OVERRIDES,
                    resource: group_overrides.as_entire_binding(),
                },
            ];
            let core = FieldCore::new(device, storage, layouts, &extra_entries, "derived ");
            (
                Some(DesktopTables {
                    item_table,
                    item_table_cap,
                    item_table_uploaded: field.item_table_version(),
                    group_overrides,
                    overrides_uploaded: field.group_overrides_version(),
                }),
                core,
            )
        } else {
            let core = FieldCore::new(device, storage, layouts, &[], "derived ");
            (None, core)
        };

        Self {
            core,
            desktop_tables,
            owned_pipelines: None,
        }
    }

    /// Standalone constructor that also owns a [`DerivedPipelines`] cache
    /// pre-warmed for `targets` (used by `glyph-engine` / `GlyphRenderer`).
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
        targets: FieldTargets,
        cache: Option<&wgpu::PipelineCache>,
        wait_limit: std::time::Duration,
    ) -> Self {
        let mut pipelines = DerivedPipelines::new(device);
        let _ = pipelines.pipeline(device, targets, cache);
        let mut gpu = Self::new_with_layouts(device, queue, field, pipelines.layouts(), wait_limit);
        gpu.owned_pipelines = Some(OwnedPipelines {
            pipelines,
            normal_targets: targets,
        });
        gpu
    }

    /// Layouts owned by this field (only `Some` when created via [`Self::new`]).
    pub fn layouts(&self) -> Option<&FieldLayouts> {
        self.owned_pipelines.as_ref().map(|o| o.pipelines.layouts())
    }

    /// Mutable access to owned pipelines for caching extra target formats / `PipeMode`s.
    pub fn pipelines_mut(&mut self) -> Option<&mut DerivedPipelines> {
        self.owned_pipelines.as_mut().map(|o| &mut o.pipelines)
    }

    pub fn storage(&self) -> &SlotStorage<DerivedSlot> {
        self.core.storage()
    }

    /// Sync dirty slot sub-ranges, mutable `item_table`, and active `group_overrides`
    /// prefix from `field` to the GPU, rebuilding only reallocated chunk `@group(2)`
    /// bind groups.
    pub fn sync_field(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
    ) -> SyncStats {
        let mut stats = {
            let mut slots = field.host_slots_mut();
            self.core.storage_mut().sync(device, queue, &mut slots)
        };

        if let Some(tables) = &mut self.desktop_tables {
            let item_ver = field.item_table_version();
            if item_ver != tables.item_table_uploaded {
                let items = field.item_table();
                let raw: &[u8] = bytemuck::cast_slice(items);
                if items.len() > tables.item_table_cap {
                    let new_cap = items.len().next_power_of_two();
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("derived item table"),
                        size: (new_cap as u64) * ITEM_BYTES,
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    if !raw.is_empty() {
                        queue.write_buffer(&buffer, 0, raw);
                    }
                    tables.item_table = buffer;
                    tables.item_table_cap = new_cap;
                    stats.tables_reallocated = true;
                } else if !raw.is_empty() {
                    queue.write_buffer(&tables.item_table, 0, raw);
                }
                stats.item_bytes_uploaded += raw.len() as u64;
                tables.item_table_uploaded = item_ver;
            }

            let ov_ver = field.group_overrides_version();
            if ov_ver != tables.overrides_uploaded {
                let overrides = field.group_overrides();
                let used = field.group_overrides_used_len().min(overrides.len());
                let raw: &[u8] = bytemuck::cast_slice(&overrides[..used]);
                if !raw.is_empty() {
                    queue.write_buffer(&tables.group_overrides, 0, raw);
                    stats.override_bytes_uploaded += raw.len() as u64;
                }
                tables.overrides_uploaded = ov_ver;
            }

            if stats.tables_reallocated
                || stats.chunk_count_changed
                || !stats.reallocated_chunks.is_empty()
            {
                let extra_entries = [
                    wgpu::BindGroupEntry {
                        binding: BINDING_ITEM_TABLE,
                        resource: tables.item_table.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: BINDING_GROUP_OVERRIDES,
                        resource: tables.group_overrides.as_entire_binding(),
                    },
                ];
                self.core.update_chunk_bind_groups(
                    device,
                    &extra_entries,
                    &stats.reallocated_chunks,
                    stats.tables_reallocated,
                );
            }
        }

        stats
    }
}

impl GlyphFieldGpu for DerivedFieldGpu {
    fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
    ) -> SyncStats {
        self.sync_field(device, queue, field)
    }

    fn glyph_pipeline(&self) -> Option<&wgpu::RenderPipeline> {
        self.owned_pipelines
            .as_ref()
            .and_then(|o| o.pipelines.get_cached(o.normal_targets))
    }

    fn create_pipeline(
        &mut self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: Option<wgpu::TextureFormat>,
        sample_count: u32,
        pipe_mode: PipeMode,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Option<wgpu::RenderPipeline> {
        let owned = self.owned_pipelines.as_mut()?;
        let targets = FieldTargets {
            color_format,
            depth_format,
            sample_count,
            footprint: owned.normal_targets.footprint,
            pipe_mode,
            gles_downlevel: owned.normal_targets.gles_downlevel,
        };
        Some(
            owned
                .pipelines
                .build_pipeline_uncached(device, targets, cache),
        )
    }

    fn record_draws(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]) {
        self.core.record_draws(pass, draws);
    }

    fn record_draws_gles(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]) {
        self.core.record_draws_gles(pass, draws);
    }

    fn read_slot_words(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: u32,
        out: &mut [u32],
        wait_limit: std::time::Duration,
    ) {
        self.core
            .read_slot_words(device, queue, slot, out, wait_limit);
    }
}
