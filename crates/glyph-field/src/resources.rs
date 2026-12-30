//! The 3-bind-group GPU resource contract shared across every consumer of the
//! unified `GlyphField` (`glyph3d-native`, `glyph-engine`, `StageCompositor`,
//! `Scene3DProvider`), plus the GLES 3.1 zero-storage-buffer
//! downlevel layout.
//!
//! ## Desktop 3-Bind-Group Map (`max_storage_buffers_per_shader_stage >= 4`)
//! - `@group(0)` **Frame / Scene** (bound once per pass):
//!   - `0`: `camera` (`FrameUniform` / `Camera`, uniform, `VERTEX`)
//!   - `1`: `params` (`FieldParams` 48 B, uniform, `VERTEX | FRAGMENT`)
//!   - `2`: `groups` (`GroupRow[]` 96 B/row, storage read, `VERTEX`)
//!   - `3`: `clip_boxes` (`mat4x4<f32>[]` 64 B/box, storage read, `FRAGMENT`)
//! - `@group(1)` **Shared Rebindable Atlas** (**0 storage buffers**, rebuilt only on atlas growth):
//!   - `0`: `glyphmap` (`texture_2d<u32>`, `VERTEX`)
//!   - `1`: `curves` (4×4 banded `texture_2d<u32>`, `VERTEX | FRAGMENT` — `VERTEX` reads inline `MODE_INK` bounds header)
//!   - `2`: `emoji_tex` (`texture_2d_array<f32>`, `FRAGMENT`)
//!   - `3`: `emoji_samp` (filtering sampler, `FRAGMENT`)
//!   - `4`: `atlas_params` (`EmojiAtlasParams` 32 B, uniform, `VERTEX | FRAGMENT`)
//! - `@group(2)` **Per-Field / Per-Chunk** (never rebuilt on atlas growth):
//!   - `0`: `instances` (slot storage, `VERTEX`)
//!   - `1..`: mode-specific tables (`item_table`, `group_overrides` in Derived)
//!
//! ## GLES 3.1 Downlevel Map (`max_storage_buffers_per_shader_stage < 4`)
//! - `@group(0)` **Frame + Dynamic Draw Uniform** (0 storage buffers):
//!   - `0`: `camera` (uniform, `VERTEX`)
//!   - `1`: `params` (`FieldParams` 48 B, uniform, `VERTEX | FRAGMENT`)
//!   - `2`: `draw` (`GlesDrawUniform` 256 B, dynamic uniform, `VERTEX | FRAGMENT`)
//! - `@group(1)` **Shared Rebindable Atlas** — **identical** to desktop `@group(1)`.
//! - Vertex buffer slot 0: the same `SlotStorage` buffer (`STORAGE | VERTEX`),
//!   bound with `VertexStepMode::Instance`.

use std::num::NonZeroU64;

use wgpu::util::DeviceExt;

use crate::{EmojiAtlasParams, FieldParams, GlesDrawUniform};

/// Bind group index for frame/scene resources (`camera`, `params`, `groups`, `clip_boxes`).
pub const GROUP_FRAME: u32 = 0;
/// Bind group index for the shared rebindable glyph + emoji atlas (`glyphmap`, `curves`,
/// `emoji_tex`, `emoji_samp`, `atlas_params`).
pub const GROUP_ATLAS: u32 = 1;
/// Bind group index for per-field / per-chunk buffers (`instances`, `item_table`, `group_overrides`).
pub const GROUP_CHUNK: u32 = 2;

/// Minimum `max_storage_buffers_per_shader_stage` needed for the desktop 3-bind-group path
/// (`groups` + `instances` + `item_table` + `group_overrides` = 4 vertex storage buffers).
pub const MIN_DESKTOP_STORAGE_BUFFERS: u32 = 4;

/// `@group(0) @binding(0)`: camera / `FrameUniform`.
pub const BINDING_FRAME_CAMERA: u32 = 0;
/// `@group(0) @binding(1)`: `FieldParams` (48 B).
pub const BINDING_FRAME_PARAMS: u32 = 1;
/// `@group(0) @binding(2)`: `GroupRow[]` storage buffer (desktop) or dynamic `GlesDrawUniform` (GLES).
pub const BINDING_FRAME_GROUPS: u32 = 2;
/// `@group(0) @binding(3)`: `clip_boxes` `mat4x4<f32>[]` storage buffer (desktop only).
pub const BINDING_FRAME_CLIP_BOXES: u32 = 3;

/// `@group(1) @binding(0)`: `glyphmap` `Rgba32Uint` 2D texture.
pub const BINDING_ATLAS_GLYPHMAP: u32 = 0;
/// `@group(1) @binding(1)`: 4×4 banded `curves` `Rgba32Uint` 2D texture.
pub const BINDING_ATLAS_CURVES: u32 = 1;
/// `@group(1) @binding(2)`: `SparseEmojiTexture` `D2Array` texture.
pub const BINDING_ATLAS_EMOJI_TEX: u32 = 2;
/// `@group(1) @binding(3)`: filtering emoji sampler.
pub const BINDING_ATLAS_EMOJI_SAMP: u32 = 3;
/// `@group(1) @binding(4)`: `EmojiAtlasParams` (32 B) uniform buffer.
pub const BINDING_ATLAS_PARAMS: u32 = 4;

/// `@group(2) @binding(0)`: per-chunk slot storage buffer.
pub const BINDING_SLOTS: u32 = 0;

/// Render pipeline blend/depth mode over the unified shader and layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PipeMode {
    /// Premultiplied alpha composite (`One / OneMinusSrcAlpha`), depth test + write
    /// (`GreaterEqual` reverse-Z when `depth_format.is_some()`).
    #[default]
    Normal,
    /// Additive debug overdraw heat (`One / One`), no depth write (`Always` test if
    /// depth attached).
    Overdraw,
    /// Selection mask or `R8Unorm` glyph-cache bake pass: no blend (overwrite), no depth.
    Mask,
}

/// Render targets and shader variant key for caching [`wgpu::RenderPipeline`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FieldTargets {
    /// Color attachment format (sRGB surface/pool, linear offscreen, or `R8Unorm` mask/bake).
    pub color_format: wgpu::TextureFormat,
    /// Depth attachment format (`Some(Depth32Float)` for 3D reverse-Z passes, `None` for 2D/mask/bake).
    pub depth_format: Option<wgpu::TextureFormat>,
    /// MSAA sample count (1 for analytic coverage).
    pub sample_count: u32,
    /// AA derivative source (`Hardware` everywhere except Apple TBDR `Analytic`).
    pub footprint: crate::Footprint,
    /// Blend/depth pipeline variant (`Normal`, `Overdraw`, or `Mask`).
    pub pipe_mode: PipeMode,
    /// Use the GLES 3.1 zero-storage-buffer vertex-instance path.
    pub gles_downlevel: bool,
}

impl FieldTargets {
    /// Standard 3D reverse-Z scene targets (`PipeMode::Normal`, desktop 3-bind-group path).
    pub const fn scene(
        color_format: wgpu::TextureFormat,
        depth_format: wgpu::TextureFormat,
        sample_count: u32,
        footprint: crate::Footprint,
    ) -> Self {
        Self {
            color_format,
            depth_format: Some(depth_format),
            sample_count,
            footprint,
            pipe_mode: PipeMode::Normal,
            gles_downlevel: false,
        }
    }

    /// Standard 2D / HUD / mask targets with no depth attachment.
    pub const fn flat(
        color_format: wgpu::TextureFormat,
        sample_count: u32,
        footprint: crate::Footprint,
        pipe_mode: PipeMode,
    ) -> Self {
        Self {
            color_format,
            depth_format: None,
            sample_count,
            footprint,
            pipe_mode,
            gles_downlevel: false,
        }
    }

    /// Return a copy targeting `pipe_mode` (clears `depth_format` for [`PipeMode::Mask`]).
    pub const fn with_mode(mut self, pipe_mode: PipeMode) -> Self {
        self.pipe_mode = pipe_mode;
        if matches!(pipe_mode, PipeMode::Mask) {
            self.depth_format = None;
        }
        self
    }

    /// Return a copy with `gles_downlevel` set.
    pub const fn with_gles(mut self, gles_downlevel: bool) -> Self {
        self.gles_downlevel = gles_downlevel;
        self
    }
}

/// Borrowed resources for building a desktop `@group(0)` frame/scene bind group.
pub struct FieldFrameResources<'a> {
    pub camera: &'a wgpu::Buffer,
    pub params: &'a wgpu::Buffer,
    pub groups: &'a wgpu::Buffer,
    /// Storage buffer of `mat4x4<f32>` oriented 3D clip boxes (minimum 1×64 B identity).
    pub clip_boxes: &'a wgpu::Buffer,
}

/// Borrowed resources for building the shared rebindable `@group(1)` atlas bind group.
/// Contains zero storage buffers so desktop and GLES 3.1 bind it identically.
pub struct FieldAtlasResources<'a> {
    pub glyph_map: &'a wgpu::TextureView,
    pub curves: &'a wgpu::TextureView,
    pub emoji_sheet: &'a wgpu::TextureView,
    pub emoji_sampler: &'a wgpu::Sampler,
    pub atlas_params: &'a wgpu::Buffer,
}

/// Borrowed resources for building a GLES 3.1 `@group(0)` dynamic-uniform bind group.
pub struct GlesFrameResources<'a> {
    pub camera: &'a wgpu::Buffer,
    pub params: &'a wgpu::Buffer,
    /// Dynamic uniform buffer holding [`GlesDrawUniform`] slices aligned to
    /// `limits.min_uniform_buffer_offset_alignment.max(256)`.
    pub draw_uniform: &'a wgpu::Buffer,
}

/// One device buffer holding a chunk of a mode's slots (`offset` is always 0
/// for `SlotStorage`-owned buffers; `slots <= cap_slots`).
#[derive(Clone, Debug)]
pub struct SlotChunk {
    pub buffer: wgpu::Buffer,
    pub offset: u64,
    /// Live slots currently drawn in this chunk.
    pub slots: u32,
    /// Allocated slot capacity of `buffer` (`buffer.size() == cap_slots * SLOT_BYTES`).
    pub cap_slots: u32,
}

fn uniform_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
    has_dynamic_offset: bool,
    min_binding_size: Option<u64>,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset,
            min_binding_size: min_binding_size.and_then(NonZeroU64::new),
        },
        count: None,
    }
}

fn storage_read_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn uint_texture_entry(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Uint,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

/// `@group(0)` layout entries for desktop (camera, params, groups, clip_boxes).
pub fn frame_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    [
        uniform_entry(
            BINDING_FRAME_CAMERA,
            wgpu::ShaderStages::VERTEX,
            false,
            None,
        ),
        uniform_entry(
            BINDING_FRAME_PARAMS,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            false,
            Some(std::mem::size_of::<FieldParams>() as u64),
        ),
        storage_read_entry(BINDING_FRAME_GROUPS, wgpu::ShaderStages::VERTEX),
        storage_read_entry(BINDING_FRAME_CLIP_BOXES, wgpu::ShaderStages::FRAGMENT),
    ]
}

/// `@group(1)` layout entries for the shared rebindable atlas (0 storage buffers).
pub fn atlas_layout_entries() -> [wgpu::BindGroupLayoutEntry; 5] {
    [
        uint_texture_entry(BINDING_ATLAS_GLYPHMAP, wgpu::ShaderStages::VERTEX),
        uint_texture_entry(
            BINDING_ATLAS_CURVES,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
        ),
        wgpu::BindGroupLayoutEntry {
            binding: BINDING_ATLAS_EMOJI_TEX,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: BINDING_ATLAS_EMOJI_SAMP,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
        uniform_entry(
            BINDING_ATLAS_PARAMS,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            false,
            Some(std::mem::size_of::<EmojiAtlasParams>() as u64),
        ),
    ]
}

/// `@group(2)` base entry (`@binding(0)` per-chunk slot storage); modes append
/// their own per-field tables after it (`item_table`, `group_overrides`).
pub fn chunk_slot_layout_entry() -> wgpu::BindGroupLayoutEntry {
    storage_read_entry(BINDING_SLOTS, wgpu::ShaderStages::VERTEX)
}

/// `@group(0)` layout entries for the GLES 3.1 zero-storage-buffer path.
pub fn gles_frame_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        uniform_entry(
            BINDING_FRAME_CAMERA,
            wgpu::ShaderStages::VERTEX,
            false,
            None,
        ),
        uniform_entry(
            BINDING_FRAME_PARAMS,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            false,
            Some(std::mem::size_of::<FieldParams>() as u64),
        ),
        uniform_entry(
            BINDING_FRAME_GROUPS,
            wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            true,
            Some(std::mem::size_of::<GlesDrawUniform>() as u64),
        ),
    ]
}

/// Desktop 3-bind-group layouts (`@group(0)` frame, `@group(2)` chunk, and the
/// 3-group pipeline layout), created only when the device supports
/// [`MIN_DESKTOP_STORAGE_BUFFERS`].
pub struct DesktopLayouts {
    pub frame_bgl: wgpu::BindGroupLayout,
    pub chunk_bgl: wgpu::BindGroupLayout,
    pub pipeline_layout: wgpu::PipelineLayout,
}

/// Shared bind-group layouts and pipeline layouts for a glyph field mode
/// (desktop 3-bind-group when supported + GLES 3.1 2-bind-group downlevel
/// sharing `@group(1)`).
///
/// On GLES 3.1 / WebGL2 adapters with `max_storage_buffers_per_shader_stage == 0`,
/// `desktop` is `None` so no storage-buffer bind-group layout is ever submitted
/// to the device.
pub struct FieldLayouts {
    pub desktop: Option<DesktopLayouts>,
    pub atlas_bgl: wgpu::BindGroupLayout,
    pub gles_frame_bgl: wgpu::BindGroupLayout,
    pub gles_pipeline_layout: wgpu::PipelineLayout,
    quad_index_buffer: wgpu::Buffer,
    dummy_u32_storage: Option<wgpu::Buffer>,
    label_prefix: &'static str,
}

impl FieldLayouts {
    /// True if `device` supports the desktop 3-bind-group storage-buffer path
    /// (false on GLES 3.1 downlevel adapters where `max_storage_buffers_per_shader_stage == 0`).
    pub fn supports_storage_buffers(device: &wgpu::Device) -> bool {
        device.limits().max_storage_buffers_per_shader_stage >= MIN_DESKTOP_STORAGE_BUFFERS
    }

    /// Build the shared `@group(1)` atlas layout, GLES 3.1 downlevel layouts, and
    /// (when supported by `device`) the desktop 3-bind-group layouts, plus the
    /// shared quad index buffer and desktop dummy `u32` storage buffer.
    /// `chunk_extra_entries` are appended after `@group(2) @binding(0)` (`instances`).
    pub fn new(
        device: &wgpu::Device,
        label_prefix: &'static str,
        chunk_extra_entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        let atlas_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(&format!("{label_prefix}field atlas bgl (g1)")),
            entries: &atlas_layout_entries(),
        });

        let (desktop, dummy_u32_storage) = if Self::supports_storage_buffers(device) {
            let frame_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(&format!("{label_prefix}field frame bgl (g0)")),
                entries: &frame_layout_entries(),
            });
            let mut chunk_entries = Vec::with_capacity(1 + chunk_extra_entries.len());
            chunk_entries.push(chunk_slot_layout_entry());
            chunk_entries.extend_from_slice(chunk_extra_entries);
            let chunk_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(&format!("{label_prefix}field chunk bgl (g2)")),
                entries: &chunk_entries,
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(&format!("{label_prefix}field pipeline layout")),
                bind_group_layouts: &[Some(&frame_bgl), Some(&atlas_bgl), Some(&chunk_bgl)],
                immediate_size: 0,
            });
            let dummy = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(&format!("{label_prefix}dummy u32 storage")),
                contents: bytemuck::cast_slice(&[0u32]),
                usage: wgpu::BufferUsages::STORAGE,
            });
            (
                Some(DesktopLayouts {
                    frame_bgl,
                    chunk_bgl,
                    pipeline_layout,
                }),
                Some(dummy),
            )
        } else {
            (None, None)
        };

        let gles_frame_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(&format!("{label_prefix}field gles frame bgl (g0)")),
            entries: &gles_frame_layout_entries(),
        });
        let gles_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(&format!("{label_prefix}field gles pipeline layout")),
            bind_group_layouts: &[Some(&gles_frame_bgl), Some(&atlas_bgl)],
            immediate_size: 0,
        });
        let quad_index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(&format!("{label_prefix}quad index buffer")),
            contents: bytemuck::cast_slice(&[0u16, 1, 2, 0, 2, 3]),
            usage: wgpu::BufferUsages::INDEX,
        });

        Self {
            desktop,
            atlas_bgl,
            gles_frame_bgl,
            gles_pipeline_layout,
            quad_index_buffer,
            dummy_u32_storage,
            label_prefix,
        }
    }

    /// True if desktop storage-buffer layouts were created for this device.
    pub fn has_desktop_layouts(&self) -> bool {
        self.desktop.is_some()
    }

    /// Shared 12 B `[0, 1, 2, 0, 2, 3]` `Uint16` quad index buffer reused by
    /// [`crate::FieldPipelines`] and every [`crate::FieldCore`] created with these layouts.
    pub fn quad_index_buffer(&self) -> &wgpu::Buffer {
        &self.quad_index_buffer
    }

    /// Shared 4 B `[0u32]` read-only storage buffer for optional per-field tables
    /// (such as `group_overrides` before any override is written). `None` on GLES 3.1
    /// adapters without storage-buffer support.
    pub fn dummy_u32_storage(&self) -> Option<&wgpu::Buffer> {
        self.dummy_u32_storage.as_ref()
    }

    /// Create a desktop `@group(0)` frame/scene bind group.
    ///
    /// # Panics
    /// Panics if called on a GLES 3.1 device without desktop storage-buffer support.
    pub fn create_frame_bind_group(
        &self,
        device: &wgpu::Device,
        label: &str,
        resources: &FieldFrameResources<'_>,
    ) -> wgpu::BindGroup {
        let desktop = self.desktop.as_ref().expect(
            "desktop frame bind group requested on a GLES 3.1 device without storage buffers",
        );
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &desktop.frame_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_CAMERA,
                    resource: resources.camera.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_PARAMS,
                    resource: resources.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_GROUPS,
                    resource: resources.groups.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_CLIP_BOXES,
                    resource: resources.clip_boxes.as_entire_binding(),
                },
            ],
        })
    }

    /// Create the shared rebindable `@group(1)` atlas bind group (identical for
    /// desktop and GLES 3.1).
    pub fn create_atlas_bind_group(
        &self,
        device: &wgpu::Device,
        label: &str,
        resources: &FieldAtlasResources<'_>,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &self.atlas_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: BINDING_ATLAS_GLYPHMAP,
                    resource: wgpu::BindingResource::TextureView(resources.glyph_map),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_ATLAS_CURVES,
                    resource: wgpu::BindingResource::TextureView(resources.curves),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_ATLAS_EMOJI_TEX,
                    resource: wgpu::BindingResource::TextureView(resources.emoji_sheet),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_ATLAS_EMOJI_SAMP,
                    resource: wgpu::BindingResource::Sampler(resources.emoji_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_ATLAS_PARAMS,
                    resource: resources.atlas_params.as_entire_binding(),
                },
            ],
        })
    }

    /// Create a GLES 3.1 `@group(0)` dynamic-uniform bind group.
    pub fn create_gles_frame_bind_group(
        &self,
        device: &wgpu::Device,
        label: &str,
        resources: &GlesFrameResources<'_>,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &self.gles_frame_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_CAMERA,
                    resource: resources.camera.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_PARAMS,
                    resource: resources.params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: BINDING_FRAME_GROUPS,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: resources.draw_uniform,
                        offset: 0,
                        size: NonZeroU64::new(std::mem::size_of::<GlesDrawUniform>() as u64),
                    }),
                },
            ],
        })
    }

    /// Build one `@group(2)` chunk bind group binding `chunk` at `@binding(0)` plus
    /// `extra_entries` (`item_table`, `group_overrides`).
    ///
    /// # Panics
    /// Panics if called on a GLES 3.1 device without desktop storage-buffer support.
    pub fn create_chunk_bind_group(
        &self,
        device: &wgpu::Device,
        label: &str,
        chunk: &SlotChunk,
        extra_entries: &[wgpu::BindGroupEntry<'_>],
    ) -> wgpu::BindGroup {
        let desktop = self.desktop.as_ref().expect(
            "desktop chunk bind group requested on a GLES 3.1 device without storage buffers",
        );
        let mut entries = Vec::with_capacity(1 + extra_entries.len());
        entries.push(wgpu::BindGroupEntry {
            binding: BINDING_SLOTS,
            resource: chunk.buffer.as_entire_binding(),
        });
        entries.extend_from_slice(extra_entries);
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &desktop.chunk_bgl,
            entries: &entries,
        })
    }

    pub fn label_prefix(&self) -> &'static str {
        self.label_prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_layout_has_zero_storage_buffers() {
        let entries = atlas_layout_entries();
        let bindings: Vec<u32> = entries.iter().map(|e| e.binding).collect();
        assert_eq!(bindings, [0, 1, 2, 3, 4]);
        assert!(
            entries[1]
                .visibility
                .contains(wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT),
            "@group(1) binding 1 (curves) must be visible to VERTEX (MODE_INK header) and FRAGMENT"
        );
        for e in &entries {
            assert!(
                !matches!(
                    e.ty,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { .. },
                        ..
                    }
                ),
                "@group(1) binding {} must not be a storage buffer (GLES 3.1 compatibility)",
                e.binding
            );
        }
    }

    #[test]
    fn gles_frame_layout_has_zero_storage_buffers_and_dynamic_draw_uniform() {
        let entries = gles_frame_layout_entries();
        let bindings: Vec<u32> = entries.iter().map(|e| e.binding).collect();
        assert_eq!(bindings, [0, 1, 2]);
        for e in &entries {
            assert!(
                !matches!(
                    e.ty,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { .. },
                        ..
                    }
                ),
                "GLES @group(0) binding {} must not be a storage buffer",
                e.binding
            );
        }
        assert!(matches!(
            entries[2].ty,
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: Some(sz),
            } if sz.get() == 256
        ));
    }

    #[test]
    fn frame_layout_bindings_are_0_through_3() {
        let bindings: Vec<u32> = frame_layout_entries().iter().map(|e| e.binding).collect();
        assert_eq!(bindings, [0, 1, 2, 3]);
    }
}
