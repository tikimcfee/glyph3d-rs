//! Shared GPU context, hardware profile, memory budgets, depth target helper,
//! and offscreen dimensions.
//!
//! With the `wgpu` feature off (`--no-default-features`), only the host-side
//! [`budget`] types/checks and [`OFFSCREEN_WIDTH`]/[`OFFSCREEN_HEIGHT`]
//! constants compile, keeping wgpu out of the dependency tree.

#![recursion_limit = "256"]

pub mod budget;
pub mod external;
#[cfg(feature = "wgpu")]
mod field_core;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "wgpu")]
mod readback;
#[cfg(feature = "wgpu")]
mod resources;
#[cfg(feature = "wgpu")]
pub mod shared_atlas;
#[cfg(feature = "wgpu")]
pub mod sparse_emoji;
#[cfg(feature = "wgpu")]
mod storage;
#[cfg(feature = "wgpu")]
mod wait;

#[cfg(feature = "wgpu")]
pub use external::query_dmabuf_capabilities;
pub use external::DmabufCapabilities;
#[cfg(feature = "wgpu")]
pub use field_core::{FieldCore, FieldPipelines, FieldShape, GlyphFieldGpu};
#[cfg(feature = "wgpu")]
pub use gpu::*;
#[cfg(feature = "wgpu")]
pub use readback::readback_rgba8;
#[cfg(feature = "wgpu")]
pub use resources::{
    atlas_layout_entries, chunk_slot_layout_entry, frame_layout_entries, gles_frame_layout_entries,
    DesktopLayouts, FieldAtlasResources, FieldFrameResources, FieldLayouts, FieldTargets,
    GlesFrameResources, PipeMode, SlotChunk, BINDING_ATLAS_CURVES, BINDING_ATLAS_EMOJI_SAMP,
    BINDING_ATLAS_EMOJI_TEX, BINDING_ATLAS_GLYPHMAP, BINDING_ATLAS_PARAMS, BINDING_FRAME_CAMERA,
    BINDING_FRAME_CLIP_BOXES, BINDING_FRAME_GROUPS, BINDING_FRAME_PARAMS, BINDING_SLOTS,
    GROUP_ATLAS, GROUP_CHUNK, GROUP_FRAME, MIN_DESKTOP_STORAGE_BUFFERS,
};
#[cfg(feature = "wgpu")]
pub use shared_atlas::SharedGlyphAtlas;
#[cfg(feature = "wgpu")]
pub use sparse_emoji::SparseEmojiTexture;
#[cfg(feature = "wgpu")]
pub use storage::{SlotStorage, SyncStats, UploadLabels, SLOT_USAGE, SLOT_USAGE_GLES};
#[cfg(feature = "wgpu")]
pub use wait::{map_read, wait_for};

pub const OFFSCREEN_WIDTH: u32 = 1600;
pub const OFFSCREEN_HEIGHT: u32 = 1000;

#[cfg(feature = "wgpu")]
/// An `[r, g, b, a]` colour setting as a [`wgpu::Color`].
pub const fn wgpu_color([r, g, b, a]: [f64; 4]) -> wgpu::Color {
    wgpu::Color { r, g, b, a }
}

#[cfg(feature = "wgpu")]
/// Helper: depth texture matching a given target size. Both modes need one.
pub fn create_depth(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("depth"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default())
}
