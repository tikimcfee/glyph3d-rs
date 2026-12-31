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
pub mod gpu;
#[cfg(feature = "wgpu")]
mod readback;

#[cfg(feature = "wgpu")]
pub use external::query_dmabuf_capabilities;
pub use external::DmabufCapabilities;
#[cfg(feature = "wgpu")]
pub use gpu::*;
#[cfg(feature = "wgpu")]
pub use readback::readback_rgba8;

pub const OFFSCREEN_WIDTH: u32 = 1600;
pub const OFFSCREEN_HEIGHT: u32 = 1000;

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
