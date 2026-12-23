//! `@group(2)` per-chunk binding layout for the Derived field and the shared
//! [`DerivedPipelines`] cache over `glyph_field_derived.wgsl` (desktop Hardware,
//! Apple TBDR Analytic, and GLES 3.1 zero-storage-buffer downlevel).
//!
//! `@group(2)` binding map:
//! - `0`: `instances` (`DerivedSlot[]`, supplied by `glyph_field::FieldLayouts`)
//! - `1`: `item_table` (`ItemParamsGpu[]`, 80 B/item)
//! - `2`: `group_overrides` (`u32[]`, index 0 unused)
//!
//! Note: `glyph_advances` is no longer a separate storage buffer — exact IEEE-754
//! `f32` advance is packed inline in `glyphmap.z` (`@group(1) @binding(0)`),
//! eliminating one GPU buffer + binding and making `@group(1)` 0-SSBO for GLES 3.1.

use glyph_field::{FieldLayouts, FieldPipelines, FieldShape, FieldTargets};

use crate::slot::DERIVED_SLOT_VERTEX_LAYOUT;

/// `@group(2) @binding(0)`: per-chunk `DerivedSlot[]` storage buffer.
pub const BINDING_INSTANCES: u32 = glyph_field::BINDING_SLOTS;
/// `@group(2) @binding(1)`: per-field `ItemParamsGpu[]` (80 B/item) storage buffer.
pub const BINDING_ITEM_TABLE: u32 = 1;
/// `@group(2) @binding(2)`: per-field `u32[]` group-override storage buffer.
pub const BINDING_GROUP_OVERRIDES: u32 = 2;

const fn vertex_storage(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Extra `@group(2)` layout entries appended after `@binding(0)` (`instances`).
pub const CHUNK_EXTRA_LAYOUT: [wgpu::BindGroupLayoutEntry; 2] = [
    vertex_storage(BINDING_ITEM_TABLE),
    vertex_storage(BINDING_GROUP_OVERRIDES),
];

/// Shared shader modules, 3-bind-group + GLES layouts, and render-pipeline cache
/// for the Derived field.
///
/// Construct one per host (`StageCompositor`, `GlyphRenderer`, `WorldFieldHost`)
/// and share its [`FieldLayouts`] across any number of lightweight [`crate::DerivedFieldGpu`]
/// instances.
pub struct DerivedPipelines {
    inner: FieldPipelines,
}

impl DerivedPipelines {
    pub fn new(device: &wgpu::Device) -> Self {
        let shape = FieldShape {
            label_prefix: "derived ",
            shader_label: "glyph_field_derived.wgsl",
            shader_source: crate::GLYPH_FIELD_DERIVED_WGSL,
            gles_shader_source: None,
            gles_vertex_layout: Some(DERIVED_SLOT_VERTEX_LAYOUT),
            chunk_extra_layout: &CHUNK_EXTRA_LAYOUT,
        };
        Self {
            inner: FieldPipelines::new(device, &shape)
                .with_gles_shader_fn(crate::gles::gles_source),
        }
    }

    /// True if the GLES 3.1 WGSL source string has been materialized lazily.
    pub fn has_materialized_gles_source(&self) -> bool {
        self.inner.has_materialized_gles_source()
    }

    pub fn layouts(&self) -> &FieldLayouts {
        self.inner.layouts()
    }

    pub fn quad_index_buffer(&self) -> &wgpu::Buffer {
        self.inner.quad_index_buffer()
    }

    /// Look up an already-cached pipeline for `targets` without mutating.
    pub fn get_cached(&self, targets: FieldTargets) -> Option<&wgpu::RenderPipeline> {
        self.inner.get_cached(targets)
    }

    /// Fetch or lazily build the cached pipeline for `targets` (supports
    /// `PipeMode::{Normal, Overdraw, Mask}`, `Footprint::{Hardware, Analytic}`,
    /// `depth_format: Option<TextureFormat>`, and `gles_downlevel: bool`).
    pub fn pipeline(
        &mut self,
        device: &wgpu::Device,
        targets: FieldTargets,
        cache: Option<&wgpu::PipelineCache>,
    ) -> &wgpu::RenderPipeline {
        self.inner.pipeline(device, targets, cache)
    }

    /// Build a standalone pipeline without caching.
    pub fn build_pipeline_uncached(
        &mut self,
        device: &wgpu::Device,
        targets: FieldTargets,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        self.inner.build_pipeline_uncached(device, targets, cache)
    }

    /// Build a standalone pipeline for `targets` from a caller-supplied shader
    /// `module` (e.g. hot-reloaded `glyph_field_derived.wgsl`), without caching.
    pub fn build_pipeline_with_module(
        &self,
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        targets: FieldTargets,
        label: &str,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        self.inner
            .build_pipeline_with_module(device, module, targets, label, cache)
    }
}
