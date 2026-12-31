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
//! [`glyph_gpu::GlyphFieldGpu::record_draws_gles`].

use std::ops::Range;

use glyph_field::{GlyphField, ItemParamsGpu};
use glyph_gpu::{
    FieldCore, FieldLayouts, FieldTargets, GlyphFieldGpu, PipeMode, SlotStorage, SyncStats,
};
use wgpu::util::DeviceExt;

use crate::derive::OVERRIDE_MAX;
use crate::pipeline::{DerivedPipelines, BINDING_GROUP_OVERRIDES, BINDING_ITEM_TABLE};
use crate::slot::DerivedSlot;
use crate::upload::LABELS;

const ITEM_BYTES: u64 = std::mem::size_of::<ItemParamsGpu>() as u64;
const OVERRIDES_BUF_BYTES: u64 = ((OVERRIDE_MAX as usize + 1) * std::mem::size_of::<u32>()) as u64;

struct OwnedPipelines {
    pipelines: DerivedPipelines,
    normal_targets: FieldTargets,
}

struct DesktopTables {
    item_table: wgpu::Buffer,
    item_table_cap: usize,
    item_table_uploaded: u64,
    /// Shared 4 B `[0u32]` dummy storage buffer from [`FieldLayouts`], bound at
    /// `@group(2) @binding(2)` until the first real override is written.
    dummy_overrides: wgpu::Buffer,
    /// Lazily allocated 16 KiB override buffer (`None` while `group_overrides_used_len() <= 1`).
    group_overrides: Option<wgpu::Buffer>,
    overrides_uploaded: u64,
}

impl DesktopTables {
    fn overrides_buffer(&self) -> &wgpu::Buffer {
        self.group_overrides
            .as_ref()
            .unwrap_or(&self.dummy_overrides)
    }
}

fn create_overrides_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("derived group overrides"),
        size: OVERRIDES_BUF_BYTES,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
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
            let dummy_overrides = layouts
                .dummy_u32_storage()
                .expect("desktop FieldLayouts owns a shared dummy u32 storage buffer")
                .clone();
            let group_overrides = if field.group_overrides_used_len() > 1 {
                let buf = create_overrides_buffer(device);
                let overrides = field.group_overrides();
                let used = field.group_overrides_used_len().min(overrides.len());
                if used > 0 {
                    queue.write_buffer(&buf, 0, bytemuck::cast_slice(&overrides[..used]));
                }
                Some(buf)
            } else {
                None
            };
            let tables = DesktopTables {
                item_table,
                item_table_cap,
                item_table_uploaded: field.item_table_version(),
                dummy_overrides,
                group_overrides,
                overrides_uploaded: field.group_overrides_version(),
            };
            let extra_entries = [
                wgpu::BindGroupEntry {
                    binding: BINDING_ITEM_TABLE,
                    resource: tables.item_table.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_GROUP_OVERRIDES,
                    resource: tables.overrides_buffer().as_entire_binding(),
                },
            ];
            let core = FieldCore::new(device, storage, layouts, &extra_entries, "derived ");
            (Some(tables), core)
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

    /// The shared quad index buffer bound during draw recording.
    pub fn quad_index_buffer(&self) -> &wgpu::Buffer {
        self.core.quad_index_buffer()
    }

    /// True once this field has lazily allocated its dedicated 16 KiB
    /// `group_overrides` GPU buffer (false while bound to the shared 4 B dummy).
    pub fn has_dedicated_overrides_buffer(&self) -> bool {
        self.desktop_tables
            .as_ref()
            .is_some_and(|t| t.group_overrides.is_some())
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
                if used > 1 {
                    if tables.group_overrides.is_none() {
                        tables.group_overrides = Some(create_overrides_buffer(device));
                        stats.tables_reallocated = true;
                    }
                    let buf = tables
                        .group_overrides
                        .as_ref()
                        .expect("overrides buffer initialized above");
                    let raw: &[u8] = bytemuck::cast_slice(&overrides[..used]);
                    queue.write_buffer(buf, 0, raw);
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
                        resource: tables.overrides_buffer().as_entire_binding(),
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

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::Thread;
    use std::time::Duration;

    use glyph_field::Footprint;
    use glyph_gpu::PipeMode;

    use super::*;
    use crate::DerivedField;

    struct ThreadWake(Thread);

    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(fut);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    fn test_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .ok()?;
        block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("glyph-field-derived test device"),
            required_limits: adapter.limits(),
            ..Default::default()
        }))
        .ok()
    }

    #[test]
    fn shared_quad_index_lazy_gles_and_lazy_group_overrides_buffer() {
        let Some((device, queue)) = test_device() else {
            return;
        };
        let mut pipelines = DerivedPipelines::new(&device);
        assert!(
            !pipelines.has_materialized_gles_source(),
            "desktop boot must not eagerly rewrite GLES WGSL"
        );

        // Requesting a desktop pipeline leaves GLES WGSL unmaterialized.
        let desktop_targets = FieldTargets::flat(
            wgpu::TextureFormat::Rgba8UnormSrgb,
            1,
            Footprint::Hardware,
            PipeMode::Normal,
        );
        let _ = pipelines.pipeline(&device, desktop_targets, None);
        assert!(
            !pipelines.has_materialized_gles_source(),
            "desktop pipeline build must not materialize GLES WGSL"
        );

        // Two fields share the exact same quad_index_buffer from FieldLayouts.
        let mut f1 = DerivedField::new_empty(64, &[ItemParamsGpu::default()]);
        f1.resize(4);
        let mut f2 = DerivedField::new_empty(64, &[ItemParamsGpu::default()]);
        f2.resize(4);

        let mut gpu1 = DerivedFieldGpu::new_with_layouts(
            &device,
            &queue,
            &f1,
            pipelines.layouts(),
            Duration::from_secs(5),
        );
        let gpu2 = DerivedFieldGpu::new_with_layouts(
            &device,
            &queue,
            &f2,
            pipelines.layouts(),
            Duration::from_secs(5),
        );
        assert_eq!(
            gpu1.quad_index_buffer(),
            pipelines.quad_index_buffer(),
            "FieldCore reuses FieldLayouts::quad_index_buffer"
        );
        assert_eq!(
            gpu1.quad_index_buffer(),
            gpu2.quad_index_buffer(),
            "multiple fields share one quad_index_buffer"
        );

        // Neither field allocates a 16 KiB group_overrides GPU buffer before first override.
        assert!(!gpu1.has_dedicated_overrides_buffer());
        assert!(!gpu2.has_dedicated_overrides_buffer());

        // Writing own group (0) does not allocate a dedicated overrides buffer.
        f1.write_group_id(0, 0, 0);
        let s0 = gpu1.sync_field(&device, &queue, &f1);
        assert!(!gpu1.has_dedicated_overrides_buffer());
        assert!(!s0.tables_reallocated);
        assert_eq!(s0.override_bytes_uploaded, 0);

        // First real override lazily allocates the 16 KiB buffer and rebuilds @group(2).
        f1.write_group_id(0, 0, 42);
        let s1 = gpu1.sync_field(&device, &queue, &f1);
        assert!(gpu1.has_dedicated_overrides_buffer());
        assert!(s1.tables_reallocated);
        assert_eq!(s1.override_bytes_uploaded, 8);

        // Subsequent new override reuses the allocated buffer with no @group(2) rebuild.
        f1.write_group_id(1, 0, 99);
        let s2 = gpu1.sync_field(&device, &queue, &f1);
        assert!(gpu1.has_dedicated_overrides_buffer());
        assert!(!s2.tables_reallocated);
        assert_eq!(s2.override_bytes_uploaded, 12);

        // Requesting a GLES pipeline lazily materializes GLES WGSL on demand.
        let gles_targets = desktop_targets.with_gles(true);
        let _ = pipelines.pipeline(&device, gles_targets, None);
        assert!(pipelines.has_materialized_gles_source());
    }

    #[test]
    fn released_host_blocks_preserve_untouched_gpu_words_across_sparse_edits_and_resize() {
        let Some((device, queue)) = test_device() else {
            return;
        };
        let pipelines = DerivedPipelines::new(&device);
        let mut field = DerivedField::new_empty(4, &[ItemParamsGpu::default()]);
        field.resize(10);
        let initial: Vec<DerivedSlot> = (0..10u32)
            .map(|i| DerivedSlot::new(i as f32 + 0.5, 20 + i, 65 + i, 1, 0xFF00_0000 + i, 0))
            .collect();
        field.write_slots_slice(0, &initial);

        let mut gpu = DerivedFieldGpu::new_with_layouts(
            &device,
            &queue,
            &field,
            pipelines.layouts(),
            Duration::from_secs(5),
        );

        // Release all 3 clean blocks (4 + 4 + 2 = 10 slots * 20 B = 200 B).
        let freed = field.release_clean_host_blocks();
        assert_eq!(freed, 200);
        assert_eq!(field.host_slots().resident_bytes(), 0);
        assert_eq!(field.host_slots().released_block_count(), 3);

        // Sparse color edit on slot 1 + cross-block write_colors on slots 3..6 + clear slot 7.
        field.write_color(1, 0xDEAD_BEEF);
        field.write_colors(3, &[0x1111_1111, 0x2222_2222, 0x3333_3333]);
        let replacement = DerivedSlot::new(99.0, 77, 120, 2, 0xCAFE_BABE, 0);
        field.write_slots_slice(6, &[replacement]);
        field.clear_slots_range(7, 1);

        let stats = gpu.sync_field(&device, &queue, &field);
        assert!(!stats.chunk_count_changed);
        assert!(stats.reallocated_chunks.is_empty());
        assert!(stats.slot_bytes_uploaded > 0);

        let read_slot = |gpu: &DerivedFieldGpu, slot: u32| -> DerivedSlot {
            let mut words = [0u32; 5];
            gpu.read_slot_words(&device, &queue, slot, &mut words, Duration::from_secs(5));
            *bytemuck::from_bytes(bytemuck::cast_slice(&words))
        };

        // Untouched slot 0 intact; slot 1 changed ONLY color, preserving x/row/glyph/wrap/item.
        assert_eq!(read_slot(&gpu, 0), initial[0]);
        let s1 = read_slot(&gpu, 1);
        assert_eq!(s1.x, initial[1].x);
        assert_eq!(s1.row, initial[1].row);
        assert_eq!(s1.glyph_and_wrap, initial[1].glyph_and_wrap);
        assert_eq!(s1.color, 0xDEAD_BEEF);
        assert_eq!(s1.item_and_group, initial[1].item_and_group);

        // Cross-block write_colors updated slots 3, 4, 5 while preserving all other words.
        for (idx, expected_color) in [(3, 0x1111_1111), (4, 0x2222_2222), (5, 0x3333_3333)] {
            let got = read_slot(&gpu, idx);
            assert_eq!(got.x, initial[idx as usize].x);
            assert_eq!(got.row, initial[idx as usize].row);
            assert_eq!(got.glyph_and_wrap, initial[idx as usize].glyph_and_wrap);
            assert_eq!(got.color, expected_color);
            assert_eq!(got.item_and_group, initial[idx as usize].item_and_group);
        }
        assert_eq!(read_slot(&gpu, 6), replacement);
        assert_eq!(read_slot(&gpu, 7), DerivedSlot::blank());

        // Grow released block 2 past cap (2 -> 4) and append fresh resident block 3 (2 slots).
        field.resize(14);
        let grow_stats = gpu.sync_field(&device, &queue, &field);
        assert!(grow_stats.chunk_count_changed);
        assert_eq!(grow_stats.reallocated_chunks, vec![2, 3]);
        // GPU->GPU copy preserved slots 8..10 and zeroed newly grown slots 10..14.
        assert_eq!(read_slot(&gpu, 8), initial[8]);
        assert_eq!(read_slot(&gpu, 9), initial[9]);
        assert_eq!(read_slot(&gpu, 10), DerivedSlot::blank());
        assert_eq!(read_slot(&gpu, 13), DerivedSlot::blank());
    }
}
