//! Registered slab textures, owned CPU/SHM uploads (`PixelFrame`, `PixelBatch`, 2-plane NV12),
//! and zero-copy GPU surface imports (Linux DMA-BUF, macOS `IOSurface`).

use std::collections::HashMap;

use glyph_gpu::gpu::GpuContext;

use crate::gpu_import;

use super::plan::{Cmd, Plan};
use super::{Nv12ColorRange, StageCompositor, TextureEncoding};

pub(super) enum RegisteredViews {
    Single(wgpu::TextureView),
    Nv12 {
        y_view: wgpu::TextureView,
        uv_view: wgpu::TextureView,
        range: Nv12ColorRange,
    },
}

pub(super) struct RegisteredTexture {
    pub(super) views: RegisteredViews,
    pub(super) encoding: TextureEncoding,
    pub(super) force_opaque: bool,
    pub(super) bind_group: Option<wgpu::BindGroup>,
}

impl RegisteredTexture {
    pub(super) const fn is_nv12(&self) -> bool {
        matches!(self.views, RegisteredViews::Nv12 { .. })
    }
}

enum OwnedTextureBacking {
    Single {
        texture: wgpu::Texture,
        format: wgpu::TextureFormat,
    },
    Nv12 {
        y_texture: wgpu::Texture,
        uv_texture: wgpu::Texture,
    },
}

pub(super) struct OwnedTexture {
    backing: OwnedTextureBacking,
    pub(super) width: u32,
    pub(super) height: u32,
    /// Aliases a producer's memory (`import_gpu_surface` / `import_iosurface_nv12`): never a CPU upload target.
    pub(super) imported: bool,
}

impl OwnedTexture {
    fn single_texture(&self) -> Option<&wgpu::Texture> {
        match &self.backing {
            OwnedTextureBacking::Single { texture, .. } => Some(texture),
            OwnedTextureBacking::Nv12 { .. } => None,
        }
    }

    fn single_format(&self) -> Option<wgpu::TextureFormat> {
        match &self.backing {
            OwnedTextureBacking::Single { format, .. } => Some(*format),
            OwnedTextureBacking::Nv12 { .. } => None,
        }
    }

    fn is_nv12(&self) -> bool {
        matches!(self.backing, OwnedTextureBacking::Nv12 { .. })
    }

    fn byte_size(&self) -> u64 {
        match &self.backing {
            OwnedTextureBacking::Single { format, .. } => {
                let bpp = u64::from(format.block_copy_size(None).unwrap_or(4));
                u64::from(self.width) * u64::from(self.height) * bpp
            }
            OwnedTextureBacking::Nv12 { .. } => {
                let y = u64::from(self.width) * u64::from(self.height);
                let uv = u64::from(self.width / 2) * u64::from(self.height / 2) * 2;
                y + uv
            }
        }
    }
}

/// Slab texture registry, owned/imported texture backings, linear sampler, and lazy DMA-BUF caps.
pub(super) struct TextureStore {
    pub(super) registered: HashMap<u64, RegisteredTexture>,
    pub(super) owned: HashMap<u64, OwnedTexture>,
    pub(super) sampler: wgpu::Sampler,
    /// The device's DMA-BUF import table, queried on the first GPU import.
    gpu_import_caps: Option<Option<glyph_gpu::DmabufCapabilities>>,
}

impl TextureStore {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyph-compose slab sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            registered: HashMap::new(),
            owned: HashMap::new(),
            sampler,
            gpu_import_caps: None,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.registered.len()
    }

    pub(super) fn get(&self, id: u64) -> Option<&RegisteredTexture> {
        self.registered.get(&id)
    }

    pub(super) fn has_nv12(&self) -> bool {
        self.registered.values().any(RegisteredTexture::is_nv12)
    }

    /// Return `(owned_texture_bytes, owned_texture_count, imported_texture_count)` for GPU
    /// memory accounting.
    pub(super) fn memory_stats(&self) -> (u64, usize, usize) {
        let mut owned_bytes = 0u64;
        let mut owned_count = 0usize;
        let mut imported_count = 0usize;
        for t in self.owned.values() {
            if t.imported {
                imported_count += 1;
            } else {
                owned_bytes += t.byte_size();
                owned_count += 1;
            }
        }
        // Views registered from outside (`register_texture*`) alias memory someone else owns.
        imported_count += self
            .registered
            .keys()
            .filter(|id| !self.owned.contains_key(id))
            .count();
        (owned_bytes, owned_count, imported_count)
    }

    pub(super) fn register_with_encoding(
        &mut self,
        id: u64,
        view: wgpu::TextureView,
        encoding: TextureEncoding,
    ) {
        self.owned.remove(&id);
        self.registered.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Single(view),
                encoding,
                force_opaque: false,
                bind_group: None,
            },
        );
    }

    pub(super) fn register_nv12_planes(
        &mut self,
        id: u64,
        y_view: wgpu::TextureView,
        uv_view: wgpu::TextureView,
        range: Nv12ColorRange,
    ) {
        self.owned.remove(&id);
        self.registered.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Nv12 {
                    y_view,
                    uv_view,
                    range,
                },
                encoding: TextureEncoding::SrgbValues,
                force_opaque: true,
                bind_group: None,
            },
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "takes explicit Y and UV plane slices, strides, dimensions, and BT.709 range"
    )]
    pub(super) fn upload_nv12_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: u32,
        uv_plane: &[u8],
        uv_stride: u32,
        range: Nv12ColorRange,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if width < 2
            || height < 2
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || width > max_dim
            || height > max_dim
        {
            return false;
        }
        let uv_w = width / 2;
        let uv_h = height / 2;
        if y_stride < width || uv_stride < width {
            return false;
        }
        let Some(y_needed) = (y_stride as usize).checked_mul(height as usize) else {
            return false;
        };
        let Some(uv_needed) = (uv_stride as usize).checked_mul(uv_h as usize) else {
            return false;
        };
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return false;
        }

        let needs_alloc = self
            .owned
            .get(&id)
            .is_none_or(|o| o.imported || !o.is_nv12() || o.width != width || o.height != height);
        if needs_alloc {
            let y_texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph-compose NV12 Y plane (R8Unorm)"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let uv_texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph-compose NV12 UV plane (Rg8Unorm)"),
                size: wgpu::Extent3d {
                    width: uv_w,
                    height: uv_h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
            let uv_view = uv_texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.owned.insert(
                id,
                OwnedTexture {
                    backing: OwnedTextureBacking::Nv12 {
                        y_texture,
                        uv_texture,
                    },
                    width,
                    height,
                    imported: false,
                },
            );
            self.registered.insert(
                id,
                RegisteredTexture {
                    views: RegisteredViews::Nv12 {
                        y_view,
                        uv_view,
                        range,
                    },
                    encoding: TextureEncoding::SrgbValues,
                    force_opaque: true,
                    bind_group: None,
                },
            );
        } else if let Some(reg) = self.registered.get_mut(&id) {
            if let RegisteredViews::Nv12 {
                range: cur_range, ..
            } = &mut reg.views
            {
                *cur_range = range;
            }
        }

        let Some(OwnedTexture {
            backing:
                OwnedTextureBacking::Nv12 {
                    y_texture,
                    uv_texture,
                },
            ..
        }) = self.owned.get(&id)
        else {
            return false;
        };
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: y_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &y_plane[..y_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(y_stride),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: uv_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &uv_plane[..uv_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(uv_stride),
                rows_per_image: Some(uv_h),
            },
            wgpu::Extent3d {
                width: uv_w,
                height: uv_h,
                depth_or_array_layers: 1,
            },
        );
        true
    }

    pub(super) fn import_iosurface_nv12(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        iosurface_id: u32,
        width: u32,
        height: u32,
        range: Nv12ColorRange,
    ) -> Result<(), String> {
        let imported = gpu_import::import_iosurface_nv12(gpu, iosurface_id, width, height)?;
        let y_view = imported
            .y_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = imported
            .uv_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.owned.insert(
            id,
            OwnedTexture {
                backing: OwnedTextureBacking::Nv12 {
                    y_texture: imported.y_texture,
                    uv_texture: imported.uv_texture,
                },
                width: imported.width,
                height: imported.height,
                imported: true,
            },
        );
        self.registered.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Nv12 {
                    y_view,
                    uv_view,
                    range,
                },
                encoding: TextureEncoding::SrgbValues,
                force_opaque: true,
                bind_group: None,
            },
        );
        Ok(())
    }

    /// Map a [`glyph_port::PixelFormat`] + `premultiplied` flag to its `(wgpu::TextureFormat,
    /// TextureEncoding, force_opaque)` triple so full-frame and dirty-tile batch uploads share
    /// identical sRGB/linear encoding semantics.
    fn pixel_format_to_wgpu(
        pixel_format: glyph_port::PixelFormat,
        premultiplied: bool,
    ) -> (wgpu::TextureFormat, TextureEncoding, bool) {
        let force_opaque = pixel_format == glyph_port::PixelFormat::Xrgb8;
        let use_shader_premul_srgb = premultiplied && !force_opaque;
        let (format, encoding) = match (pixel_format, use_shader_premul_srgb) {
            (glyph_port::PixelFormat::Rgba8, true) => {
                (wgpu::TextureFormat::Rgba8Unorm, TextureEncoding::SrgbValues)
            }
            (glyph_port::PixelFormat::Bgra8 | glyph_port::PixelFormat::Xrgb8, true) => {
                (wgpu::TextureFormat::Bgra8Unorm, TextureEncoding::SrgbValues)
            }
            (glyph_port::PixelFormat::Rgba8, false) => {
                (wgpu::TextureFormat::Rgba8UnormSrgb, TextureEncoding::Linear)
            }
            (glyph_port::PixelFormat::Bgra8 | glyph_port::PixelFormat::Xrgb8, false) => {
                (wgpu::TextureFormat::Bgra8UnormSrgb, TextureEncoding::Linear)
            }
        };
        (format, encoding, force_opaque)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal single-texture allocation helper threading dimensions, format, encoding, opacity, and label"
    )]
    fn ensure_owned_single_texture(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        encoding: TextureEncoding,
        force_opaque: bool,
        label: &'static str,
    ) {
        let needs_alloc = self.owned.get(&id).is_none_or(|o| {
            o.imported
                || o.width != width
                || o.height != height
                || o.single_format() != Some(format)
        });
        if needs_alloc {
            let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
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
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.owned.insert(
                id,
                OwnedTexture {
                    backing: OwnedTextureBacking::Single { texture, format },
                    width,
                    height,
                    imported: false,
                },
            );
            self.registered.insert(
                id,
                RegisteredTexture {
                    views: RegisteredViews::Single(view),
                    encoding,
                    force_opaque,
                    bind_group: None,
                },
            );
        } else if let Some(reg) = self.registered.get_mut(&id) {
            reg.encoding = encoding;
            reg.force_opaque = force_opaque;
        }
    }

    fn write_texture_region(
        gpu: &GpuContext,
        texture: &wgpu::Texture,
        origin: (u32, u32),
        size: (u32, u32),
        stride: u32,
        data: &[u8],
    ) {
        let needed = (stride as usize) * (size.1 as usize);
        gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin.0,
                    y: origin.1,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &data[..needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
    }

    pub(super) fn upload_pixel_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        frame: &glyph_port::PixelFrame,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if let Err(err) = frame.validate(max_dim) {
            log::debug!("glyph-compose: rejecting pixel frame for texture {id}: {err}");
            return false;
        }
        let (format, encoding, force_opaque) =
            Self::pixel_format_to_wgpu(frame.format, frame.premultiplied);
        self.ensure_owned_single_texture(
            gpu,
            id,
            frame.width,
            frame.height,
            format,
            encoding,
            force_opaque,
            "glyph-compose uploaded pixel surface",
        );

        if let Some(texture) = self.owned.get(&id).and_then(OwnedTexture::single_texture) {
            Self::write_texture_region(
                gpu,
                texture,
                (0, 0),
                (frame.width, frame.height),
                frame.stride,
                &frame.data,
            );
            return true;
        }
        false
    }

    pub(super) fn upload_pixel_batch(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        batch: &glyph_port::PixelBatch,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if let Err(err) = batch.validate(max_dim) {
            log::debug!("glyph-compose: rejecting pixel batch for texture {id}: {err}");
            return false;
        }

        let (format, encoding, force_opaque) =
            Self::pixel_format_to_wgpu(batch.format, batch.premultiplied);

        if !batch.full_frame {
            let Some(owned) = self.owned.get(&id) else {
                return false;
            };
            if owned.imported
                || owned.width != batch.width
                || owned.height != batch.height
                || owned.single_format() != Some(format)
            {
                return false;
            }
            let Some(reg) = self.registered.get(&id) else {
                return false;
            };
            if reg.is_nv12() || reg.encoding != encoding || reg.force_opaque != force_opaque {
                return false;
            }
        } else {
            self.ensure_owned_single_texture(
                gpu,
                id,
                batch.width,
                batch.height,
                format,
                encoding,
                force_opaque,
                "glyph-compose uploaded tile surface",
            );
        }

        let Some(texture) = self.owned.get(&id).and_then(OwnedTexture::single_texture) else {
            return false;
        };
        for rect in &batch.rects {
            Self::write_texture_region(
                gpu,
                texture,
                (rect.x, rect.y),
                (rect.width, rect.height),
                rect.stride,
                &rect.data,
            );
        }
        true
    }

    pub(super) fn import_gpu_surface(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        handle: glyph_port::GpuSurfaceHandle,
    ) -> Result<(), String> {
        let caps = self
            .gpu_import_caps
            .get_or_insert_with(|| glyph_gpu::query_dmabuf_capabilities(gpu));
        let imported = gpu_import::import_handle(gpu, handle, caps.as_ref())?;
        let view = imported
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.owned.insert(
            id,
            OwnedTexture {
                backing: OwnedTextureBacking::Single {
                    texture: imported.texture,
                    format: imported.format,
                },
                width: imported.width,
                height: imported.height,
                imported: true,
            },
        );
        self.registered.insert(
            id,
            RegisteredTexture {
                views: RegisteredViews::Single(view),
                encoding: imported.encoding,
                force_opaque: imported.force_opaque,
                bind_group: None,
            },
        );
        Ok(())
    }

    pub(super) fn unregister(&mut self, id: u64) {
        self.owned.remove(&id);
        self.registered.remove(&id);
    }

    pub(super) fn prepare_bind_groups(
        &mut self,
        device: &wgpu::Device,
        quad_bgl: &wgpu::BindGroupLayout,
        quad_nv12_bgl: &wgpu::BindGroupLayout,
        plan: &Plan,
    ) {
        for cmd in &plan.world {
            if let Cmd::Quad { texture, .. } | Cmd::PopupQuad { texture, .. } = cmd {
                if let Some(t) = self.registered.get_mut(texture) {
                    if t.bind_group.is_none() {
                        t.bind_group = Some(match &t.views {
                            RegisteredViews::Single(view) => {
                                device.create_bind_group(&wgpu::BindGroupDescriptor {
                                    label: Some("glyph-compose slab texture bg"),
                                    layout: quad_bgl,
                                    entries: &[
                                        wgpu::BindGroupEntry {
                                            binding: 0,
                                            resource: wgpu::BindingResource::TextureView(view),
                                        },
                                        wgpu::BindGroupEntry {
                                            binding: 1,
                                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                                        },
                                    ],
                                })
                            }
                            RegisteredViews::Nv12 {
                                y_view, uv_view, ..
                            } => device.create_bind_group(&wgpu::BindGroupDescriptor {
                                label: Some("glyph-compose slab nv12 texture bg"),
                                layout: quad_nv12_bgl,
                                entries: &[
                                    wgpu::BindGroupEntry {
                                        binding: 0,
                                        resource: wgpu::BindingResource::TextureView(y_view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 1,
                                        resource: wgpu::BindingResource::TextureView(uv_view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 2,
                                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                                    },
                                ],
                            }),
                        });
                    }
                }
            }
        }
    }
}

impl StageCompositor {
    /// Number of currently registered external/offscreen GPU textures.
    #[must_use]
    pub fn texture_count(&self) -> usize {
        self.textures.count()
    }

    /// Register or replace an external/offscreen texture view by opaque surface texture id.
    /// The view is sampled as linear colour (see [`Self::register_texture_with_encoding`]).
    pub fn register_texture(&mut self, id: u64, view: wgpu::TextureView) {
        self.register_texture_with_encoding(id, view, TextureEncoding::Linear);
    }

    /// Register or replace a texture view, stating how its values are encoded.
    pub fn register_texture_with_encoding(
        &mut self,
        id: u64,
        view: wgpu::TextureView,
        encoding: TextureEncoding,
    ) {
        self.textures.register_with_encoding(id, view, encoding);
    }

    /// Register or replace a 2-plane NV12 texture (`R8Unorm` Y plane + `Rg8Unorm` UV plane)
    /// backed by external views (e.g. Vulkan `TextureAspect::Plane0`/`Plane1` views or macOS
    /// `IOSurface` plane textures) without requiring `TextureFormat::NV12`.
    pub fn register_nv12_planes(
        &mut self,
        id: u64,
        y_view: wgpu::TextureView,
        uv_view: wgpu::TextureView,
        range: Nv12ColorRange,
    ) {
        self.textures
            .register_nv12_planes(id, y_view, uv_view, range);
    }

    /// Upload a CPU 2-plane NV12 frame (`R8Unorm` full-res luma `y_plane` + `Rg8Unorm` half-res
    /// interleaved chroma `uv_plane`) into owned GPU textures registered under `id`.
    ///
    /// Works identically on Metal and Vulkan without `TextureFormat::NV12`. Dimensions must be
    /// non-zero, even, and within the device texture limit.
    #[expect(
        clippy::too_many_arguments,
        reason = "takes explicit Y and UV plane slices, strides, dimensions, and BT.709 range"
    )]
    pub fn upload_nv12_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        width: u32,
        height: u32,
        y_plane: &[u8],
        y_stride: u32,
        uv_plane: &[u8],
        uv_stride: u32,
        range: Nv12ColorRange,
    ) -> bool {
        self.textures.upload_nv12_frame(
            gpu, id, width, height, y_plane, y_stride, uv_plane, uv_stride, range,
        )
    }

    /// Import a 2-plane NV12 macOS `IOSurface` (plane 0 `R8Unorm` + plane 1 `Rg8Unorm`) zero-copy
    /// and register it under `id` for rendering via `stage_quad_nv12.wgsl`.
    pub fn import_iosurface_nv12(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        iosurface_id: u32,
        width: u32,
        height: u32,
        range: Nv12ColorRange,
    ) -> Result<(), String> {
        self.textures
            .import_iosurface_nv12(gpu, id, iosurface_id, width, height, range)
    }

    /// Upload a CPU/SHM [`glyph_port::PixelFrame`] into an owned GPU texture registered under `id`.
    ///
    /// Delegates dimension, stride, and byte-length validation to
    /// [`glyph_port::PixelFrame::validate`] against the device's `max_texture_dimension_2d`.
    /// Wayland `ARGB8888`/`XRGB8888` frames map directly to `Bgra8UnormSrgb` with zero CPU
    /// channel swizzling; `Xrgb8` sets `FLAG_FORCE_OPAQUE` in `stage_quad.wgsl`.
    pub fn upload_pixel_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        frame: &glyph_port::PixelFrame,
    ) -> bool {
        self.textures.upload_pixel_frame(gpu, id, frame)
    }

    /// Atomically validate and upload a [`glyph_port::PixelBatch`] (full frame or dirty-tile
    /// patch) into an owned GPU texture registered under `id`.
    ///
    /// Delegates surface geometry, scale, color space, every rectangle's bounds/stride/payload
    /// length, and `full_frame` coverage checks to [`glyph_port::PixelBatch::validate`] (zero
    /// intermediate `Vec` allocation), then checks (for partial patches) an existing non-imported
    /// (`!owned.imported`) backing texture of matching dimensions, format, and encoding **before**
    /// mutating `TextureStore::owned` or submitting any `queue.write_texture` call. All rects in a
    /// valid batch land in one GPU submission before the next render pass.
    pub fn upload_pixel_batch(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        batch: &glyph_port::PixelBatch,
    ) -> bool {
        self.textures.upload_pixel_batch(gpu, id, batch)
    }

    /// Query Linux Vulkan DMA-BUF single-plane capabilities for advertising to Wayland clients.
    #[must_use]
    pub fn dmabuf_capabilities(gpu: &GpuContext) -> Option<glyph_gpu::DmabufCapabilities> {
        glyph_gpu::query_dmabuf_capabilities(gpu)
    }

    /// Import a platform-native zero-copy GPU surface handle (Linux DMA-BUF or macOS `IOSurface`)
    /// and register it under `id` without copying pixels through the CPU.
    pub fn import_gpu_surface(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        handle: glyph_port::GpuSurfaceHandle,
    ) -> Result<(), String> {
        self.textures.import_gpu_surface(gpu, id, handle)
    }

    /// Remove a previously registered texture view.
    pub fn unregister_texture(&mut self, id: u64) {
        self.textures.unregister(id);
    }

    pub(super) fn prepare_textures(&mut self, device: &wgpu::Device, plan: &Plan) {
        self.textures.prepare_bind_groups(
            device,
            &self.stage_pipelines.quad_bgl,
            &self.stage_pipelines.quad_nv12_bgl,
            plan,
        );
    }
}
