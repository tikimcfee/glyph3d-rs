//! Zero-copy GPU surface import for [`crate::StageCompositor`]:
//! - Linux Vulkan DMA-BUF import (`wgpu-hal` `texture_from_dmabuf_fd`)
//! - macOS Metal `IOSurface` import (`IOSurfaceLookup` + `MTLDevice::newTextureWithDescriptor:iosurface:plane:` + `wgpu-hal` `texture_from_raw`)
//!
//! Every import samples as a non-sRGB `*Unorm` format holding sRGB values
//! ([`TextureEncoding::SrgbValues`]): `stage_quad.wgsl` decodes after sampling, which is
//! right for both premultiplied translucent and opaque producers (hardware `*UnormSrgb`
//! decode of premultiplied bytes would darken them), and it is the format the DRM
//! modifier tables are queried for (`VK_FORMAT_B8G8R8A8_UNORM` / `R8G8B8A8_UNORM`).
//!
//! Nothing here panics on a bad external handle: every refusal is an `Err(String)`, and a
//! refused DMA-BUF fd is closed (by us before the Vulkan call, by `wgpu-hal` after it).
//!
//! The imported texture aliases the producer's memory. Synchronisation is the producer's
//! acquire fence (waited, bounded) plus the transport's release protocol (e.g. Wayland
//! `wl_buffer.release`), which the caller owns; the texture holds the memory alive until
//! the compositor drops it.

use glyph_gpu::gpu::GpuContext;
use glyph_gpu::DmabufCapabilities;
use glyph_port::GpuSurfaceHandle;

use crate::renderer::TextureEncoding;

/// Result of importing a platform zero-copy GPU surface handle into a `wgpu::Texture`.
pub(crate) struct ImportedGpuTexture {
    pub texture: wgpu::Texture,
    pub width: u32,
    pub height: u32,
    pub format: wgpu::TextureFormat,
    pub encoding: TextureEncoding,
    pub force_opaque: bool,
}

/// Result of importing a zero-copy 2-plane NV12 (`R8Unorm` Y + `Rg8Unorm` UV) surface.
pub(crate) struct ImportedNv12Textures {
    pub y_texture: wgpu::Texture,
    pub uv_texture: wgpu::Texture,
    pub width: u32,
    pub height: u32,
}

/// Import a 2-plane NV12 macOS `IOSurface` (plane 0 `R8Unorm` + plane 1 `Rg8Unorm`) without
/// requiring `TextureFormat::NV12`.
pub(crate) fn import_iosurface_nv12(
    gpu: &GpuContext,
    iosurface_id: u32,
    width: u32,
    height: u32,
) -> Result<ImportedNv12Textures, String> {
    let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
    check_dims(width, height, max_dim)?;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "NV12 IOSurface dimensions {width}x{height} must be even"
        ));
    }
    if iosurface_id == 0 {
        return Err("IOSurface id 0 is not a surface".to_owned());
    }
    #[cfg(target_os = "macos")]
    {
        macos::import_iosurface_nv12(gpu, iosurface_id, width, height)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (gpu, iosurface_id, width, height);
        Err("NV12 IOSurface import requires macOS Metal".to_owned())
    }
}

/// Import a platform-native zero-copy [`GpuSurfaceHandle`] into a `wgpu::Texture`.
///
/// `dmabuf` is the device's advertised DMA-BUF table ([`glyph_gpu::query_dmabuf_capabilities`]):
/// a DMA-BUF whose `(fourcc, modifier)` is not in it is refused before Vulkan sees it, since
/// creating an image with an unsupported explicit modifier is invalid usage, not an error code.
pub(crate) fn import_handle(
    gpu: &GpuContext,
    handle: GpuSurfaceHandle,
    dmabuf: Option<&DmabufCapabilities>,
) -> Result<ImportedGpuTexture, String> {
    let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
    match handle {
        #[cfg(target_os = "linux")]
        GpuSurfaceHandle::DmaBuf {
            fd,
            width,
            height,
            stride,
            offset,
            drm_format,
            modifier,
            acquire_fence,
            premultiplied: _,
        } => linux::import_dmabuf(
            gpu,
            linux::DmabufParams {
                fd,
                width,
                height,
                stride,
                offset,
                drm_format,
                modifier,
                acquire_fence,
            },
            max_dim,
            dmabuf,
        ),
        GpuSurfaceHandle::IoSurface {
            iosurface_id,
            width,
            height,
            format,
            premultiplied: _,
        } => {
            let _ = dmabuf;
            check_dims(width, height, max_dim)?;
            if iosurface_id == 0 {
                return Err("IOSurface id 0 is not a surface".to_owned());
            }
            #[cfg(target_os = "macos")]
            {
                macos::import_iosurface(gpu, iosurface_id, width, height, format)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (gpu, format);
                Err("IOSurface import requires macOS Metal".to_owned())
            }
        }
    }
}

/// Refuse empty or over-limit dimensions.
fn check_dims(width: u32, height: u32, max_dim: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!("empty GPU surface {width}x{height}"));
    }
    if width > max_dim || height > max_dim {
        return Err(format!(
            "GPU surface {width}x{height} exceeds the device's {max_dim}px texture limit"
        ));
    }
    Ok(())
}

/// The `wgpu` descriptor every import wraps: one mip, sampled only.
fn sampled_desc(
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::TextureDescriptor<'static> {
    wgpu::TextureDescriptor {
        label: Some("glyph-compose imported GPU surface"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::{AsRawFd, OwnedFd};

    use glyph_port::{
        drm_format_is_opaque, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID,
        DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };

    use super::{check_dims, sampled_desc, DmabufCapabilities, GpuContext, ImportedGpuTexture};
    use crate::renderer::TextureEncoding;

    pub(super) struct DmabufParams {
        pub fd: OwnedFd,
        pub width: u32,
        pub height: u32,
        pub stride: u32,
        pub offset: u32,
        pub drm_format: u32,
        pub modifier: u64,
        pub acquire_fence: Option<OwnedFd>,
    }

    /// The `wgpu` format whose memory layout a DRM fourcc names.
    pub(super) fn wgpu_format(drm_format: u32) -> Option<wgpu::TextureFormat> {
        match drm_format {
            DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => Some(wgpu::TextureFormat::Bgra8Unorm),
            DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => Some(wgpu::TextureFormat::Rgba8Unorm),
            _ => None,
        }
    }

    pub(super) fn import_dmabuf(
        gpu: &GpuContext,
        p: DmabufParams,
        max_dim: u32,
        caps: Option<&DmabufCapabilities>,
    ) -> Result<ImportedGpuTexture, String> {
        // Every early return drops `p.fd` (and the fence), closing them.
        check_dims(p.width, p.height, max_dim)?;
        let format = wgpu_format(p.drm_format)
            .ok_or_else(|| format!("unsupported DRM fourcc {:#010x}", p.drm_format))?;
        let min_stride = u64::from(p.width) * 4;
        if u64::from(p.stride) < min_stride {
            return Err(format!(
                "DMA-BUF stride {} below width*4 = {min_stride}",
                p.stride
            ));
        }
        if !p.stride.is_multiple_of(4) {
            return Err(format!(
                "DMA-BUF stride {} is not 4-byte pixel aligned",
                p.stride
            ));
        }
        if p.modifier == DRM_FORMAT_MOD_INVALID {
            return Err(
                "DMA-BUF with an implicit modifier (DRM_FORMAT_MOD_INVALID) is not importable"
                    .to_owned(),
            );
        }
        // Validate the backing DMA-BUF fd byte length before handing it to Vulkan.
        // SAFETY: `lseek(fd, 0, SEEK_END)` queries the backing DMA-BUF object size without mutating state.
        let fd_len = unsafe { libc::lseek(p.fd.as_raw_fd(), 0, libc::SEEK_END) };
        if fd_len >= 0 {
            let fd_len = fd_len as u64;
            let offset = u64::from(p.offset);
            if p.modifier == glyph_port::DRM_FORMAT_MOD_LINEAR {
                let rows_bytes = u64::from(p.height.saturating_sub(1))
                    .checked_mul(u64::from(p.stride))
                    .and_then(|v| v.checked_add(min_stride))
                    .and_then(|v| v.checked_add(offset))
                    .ok_or_else(|| "DMA-BUF linear plane span overflow".to_owned())?;
                if rows_bytes > fd_len {
                    return Err(format!(
                        "DMA-BUF fd length {fd_len} is smaller than linear plane span {rows_bytes}"
                    ));
                }
            } else if offset >= fd_len {
                return Err(format!(
                    "DMA-BUF plane offset {offset} exceeds backing fd length {fd_len}"
                ));
            }
        }
        let Some(caps) = caps else {
            return Err("this device has no Vulkan DMA-BUF import support".to_owned());
        };
        if !caps.formats.contains(&(p.drm_format, p.modifier)) {
            return Err(format!(
                "DMA-BUF (fourcc {:#010x}, modifier {:#x}) is not an advertised single-plane format",
                p.drm_format, p.modifier
            ));
        }
        if let Some(fence) = &p.acquire_fence {
            check_fence_nonblocking(fence);
        }
        drop(p.acquire_fence);

        let wgpu_desc = sampled_desc(p.width, p.height, format);
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some("glyph-compose imported DMA-BUF"),
            size: wgpu_desc.size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        // SAFETY: the hal device is used only inside this block while `gpu.device` lives.
        let hal_texture = unsafe {
            let Some(hal_device) = gpu.device.as_hal::<wgpu::hal::api::Vulkan>() else {
                return Err("DMA-BUF import requires the Vulkan backend".to_owned());
            };
            // SAFETY: the device has VULKAN_EXTERNAL_MEMORY_DMA_BUF (implied by a non-empty
            // capability table, which only such a device reports); `(fourcc, modifier)` is one
            // the driver reports single-plane, sampleable and DMA-BUF-importable for this
            // format; `hal_desc` matches `wgpu_desc`. The fd's ownership passes to wgpu-hal,
            // which closes it on failure and hands it to Vulkan on success. A fd that is not a
            // DMA-BUF, or is too small for the layout, fails `vkGetMemoryFdPropertiesKHR` /
            // `vkAllocateMemory` with an error code.
            hal_device.texture_from_dmabuf_fd(
                p.fd,
                &hal_desc,
                p.modifier,
                u64::from(p.stride),
                u64::from(p.offset),
            )
        }
        .map_err(|e| format!("Vulkan DMA-BUF import failed: {e}"))?;
        // SAFETY: `hal_texture` was created on this device from `hal_desc`, which matches
        // `wgpu_desc`. `wgpu-hal` creates the `VkImage` in `VK_IMAGE_LAYOUT_UNDEFINED` so we pass
        // `TextureUses::UNINITIALIZED` to match wgpu's layout tracker; `external.rs` filters out
        // compressed auxiliary-plane modifiers (DCC/CCS) so the `UNDEFINED -> SHADER_READ`
        // transition preserves linear and uncompressed tiled producer pixels.
        let texture = unsafe {
            gpu.device
                .create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                    hal_texture,
                    &wgpu_desc,
                    wgpu::TextureUses::UNINITIALIZED,
                )
        };
        Ok(ImportedGpuTexture {
            texture,
            width: p.width,
            height: p.height,
            format,
            encoding: TextureEncoding::SrgbValues,
            force_opaque: drm_format_is_opaque(p.drm_format),
        })
    }

    /// Non-blocking readiness check on a `sync_file` fence (retries `EINTR`, never stalls the
    /// render thread; `glyph-wayland` already waits asynchronously on epoll before emitting).
    fn check_fence_nonblocking(fence: &OwnedFd) {
        let mut pfd = libc::pollfd {
            fd: fence.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one valid pollfd, borrowed for the call.
            let r = unsafe { libc::poll(&mut pfd, 1, 0) };
            if r < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("glyph-compose: polling DMA-BUF acquire fence failed: {err}");
                return;
            }
            if r == 0 {
                log::debug!("glyph-compose: DMA-BUF acquire fence still unsignalled at import");
            }
            return;
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use glyph_port::PixelFormat;
    use objc2_io_surface::IOSurfaceRef;
    use objc2_metal::{
        MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
    };

    use super::{sampled_desc, GpuContext, ImportedGpuTexture, ImportedNv12Textures};
    use crate::renderer::TextureEncoding;

    /// CoreVideo pixel-format codes (`kCVPixelFormatType_32BGRA`, `kCVPixelFormatType_32RGBA`,
    /// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` = `'420v'`,
    /// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` = `'420f'`).
    const CV_32BGRA: u32 = u32::from_be_bytes(*b"BGRA");
    const CV_32RGBA: u32 = u32::from_be_bytes(*b"RGBA");
    const CV_420V: u32 = u32::from_be_bytes(*b"420v");
    const CV_420F: u32 = u32::from_be_bytes(*b"420f");

    pub(super) fn import_iosurface(
        gpu: &GpuContext,
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Result<ImportedGpuTexture, String> {
        let (mtl_format, wgpu_format, cv_format) = match format {
            PixelFormat::Bgra8 | PixelFormat::Xrgb8 => (
                MTLPixelFormat::BGRA8Unorm,
                wgpu::TextureFormat::Bgra8Unorm,
                CV_32BGRA,
            ),
            PixelFormat::Rgba8 => (
                MTLPixelFormat::RGBA8Unorm,
                wgpu::TextureFormat::Rgba8Unorm,
                CV_32RGBA,
            ),
        };
        // `lookup` returns a +1 reference; `surface` releases it on drop. The Metal texture
        // made from it retains the IOSurface itself for as long as the texture lives.
        let surface = IOSurfaceRef::lookup(iosurface_id)
            .ok_or_else(|| format!("IOSurface {iosurface_id} not found"))?;
        let (sw, sh) = (surface.width(), surface.height());
        if (sw, sh) != (width as usize, height as usize) {
            return Err(format!(
                "IOSurface {iosurface_id} is {sw}x{sh}, frame claims {width}x{height}"
            ));
        }
        if surface.plane_count() > 1 {
            return Err(format!("IOSurface {iosurface_id} is multi-planar"));
        }
        if surface.bytes_per_element() != 4 {
            return Err(format!(
                "IOSurface {iosurface_id} has {} bytes per element, expected 4",
                surface.bytes_per_element()
            ));
        }
        if surface.element_width() != 1 || surface.element_height() != 1 {
            return Err(format!(
                "IOSurface {iosurface_id} has non-unit element dims {}x{}",
                surface.element_width(),
                surface.element_height()
            ));
        }
        let bpr = surface.bytes_per_row();
        let min_bpr = (width as usize).saturating_mul(4);
        if bpr < min_bpr {
            return Err(format!(
                "IOSurface {iosurface_id} bytes_per_row {bpr} below width*4 = {min_bpr}"
            ));
        }
        let needed = (height as usize).saturating_mul(bpr);
        if surface.alloc_size() < needed {
            return Err(format!(
                "IOSurface {iosurface_id} alloc_size {} below {needed}",
                surface.alloc_size()
            ));
        }
        let pf = surface.pixel_format();
        if pf != 0 && pf != cv_format {
            return Err(format!(
                "IOSurface {iosurface_id} pixel format {pf:#010x} does not match {format:?}"
            ));
        }

        // SAFETY: the hal device is used only inside this block while `gpu.device` lives.
        let hal_texture = unsafe {
            let Some(hal_device) = gpu.device.as_hal::<wgpu::hal::api::Metal>() else {
                return Err("IOSurface import requires the Metal backend".to_owned());
            };
            // SAFETY: plain descriptor construction with a valid pixel format and sizes
            // bounded by the device texture limit (checked by the caller).
            let desc =
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    mtl_format,
                    width as usize,
                    height as usize,
                    false,
                );
            desc.setUsage(MTLTextureUsage::ShaderRead);
            let raw_device = hal_device.raw_device();
            let min_align = raw_device.minimumLinearTextureAlignmentForPixelFormat(mtl_format);
            if min_align > 0 && !bpr.is_multiple_of(min_align) {
                return Err(format!(
                    "IOSurface {iosurface_id} bytes_per_row {bpr} is not aligned to Metal minimum {min_align}"
                ));
            }
            let raw = raw_device
                .newTextureWithDescriptor_iosurface_plane(&desc, &surface, 0)
                .ok_or_else(|| format!("Metal refused a texture over IOSurface {iosurface_id}"))?;
            // SAFETY: `raw` is a 2D, single-mip, single-layer texture of `wgpu_format`'s
            // Metal format and `width`x`height`, created on this device.
            wgpu::hal::metal::Device::texture_from_raw(
                raw,
                wgpu_format,
                MTLTextureType::Type2D,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width,
                    height,
                    depth: 1,
                },
                None,
            )
        };
        let wgpu_desc = sampled_desc(width, height, wgpu_format);
        // SAFETY: `hal_texture` wraps a texture made on this device matching `wgpu_desc`; its
        // memory is the producer's rendered IOSurface (initialised). Metal tracks no layouts.
        let texture = unsafe {
            gpu.device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                hal_texture,
                &wgpu_desc,
                wgpu::TextureUses::RESOURCE,
            )
        };
        Ok(ImportedGpuTexture {
            texture,
            width,
            height,
            format: wgpu_format,
            encoding: TextureEncoding::SrgbValues,
            force_opaque: format == PixelFormat::Xrgb8,
        })
    }

    pub(super) fn import_iosurface_nv12(
        gpu: &GpuContext,
        iosurface_id: u32,
        width: u32,
        height: u32,
    ) -> Result<ImportedNv12Textures, String> {
        let surface = IOSurfaceRef::lookup(iosurface_id)
            .ok_or_else(|| format!("IOSurface {iosurface_id} not found"))?;
        if surface.plane_count() < 2 {
            return Err(format!(
                "IOSurface {iosurface_id} has {} plane(s), expected >= 2 for NV12",
                surface.plane_count()
            ));
        }
        let pf = surface.pixel_format();
        if pf != 0 && pf != CV_420V && pf != CV_420F {
            return Err(format!(
                "IOSurface {iosurface_id} pixel format {pf:#010x} is not NV12 (420v/420f)"
            ));
        }
        let (uv_w, uv_h) = (width / 2, height / 2);
        let (y_sw, y_sh) = (surface.width_of_plane(0), surface.height_of_plane(0));
        if (y_sw, y_sh) != (width as usize, height as usize) {
            return Err(format!(
                "IOSurface {iosurface_id} Y plane is {y_sw}x{y_sh}, frame claims {width}x{height}"
            ));
        }
        if surface.bytes_per_element_of_plane(0) != 1 {
            return Err(format!(
                "IOSurface {iosurface_id} Y plane has {} bytes/element, expected 1",
                surface.bytes_per_element_of_plane(0)
            ));
        }
        let y_bpr = surface.bytes_per_row_of_plane(0);
        if y_bpr < width as usize {
            return Err(format!(
                "IOSurface {iosurface_id} Y bytes_per_row {y_bpr} below width {width}"
            ));
        }
        let (uv_sw, uv_sh) = (surface.width_of_plane(1), surface.height_of_plane(1));
        if (uv_sw, uv_sh) != (uv_w as usize, uv_h as usize) {
            return Err(format!(
                "IOSurface {iosurface_id} UV plane is {uv_sw}x{uv_sh}, expected {uv_w}x{uv_h}"
            ));
        }
        if surface.bytes_per_element_of_plane(1) != 2 {
            return Err(format!(
                "IOSurface {iosurface_id} UV plane has {} bytes/element, expected 2",
                surface.bytes_per_element_of_plane(1)
            ));
        }
        let uv_bpr = surface.bytes_per_row_of_plane(1);
        let min_uv_bpr = (uv_w as usize).saturating_mul(2);
        if uv_bpr < min_uv_bpr {
            return Err(format!(
                "IOSurface {iosurface_id} UV bytes_per_row {uv_bpr} below {min_uv_bpr}"
            ));
        }
        let needed = (height as usize)
            .saturating_mul(y_bpr)
            .saturating_add((uv_h as usize).saturating_mul(uv_bpr));
        if surface.alloc_size() < needed {
            return Err(format!(
                "IOSurface {iosurface_id} alloc_size {} below NV12 planes total {needed}",
                surface.alloc_size()
            ));
        }

        // SAFETY: `surface` is a validated 2-plane NV12 `IOSurface` whose plane counts, pixel
        // format, dimensions, bytes-per-element, bytes-per-row, and total `alloc_size` were
        // verified above; `as_hal::<Metal>()` returns the live Metal device while `gpu.device`
        // lives, Metal linear texture alignments are checked for both planes before creation, and
        // `Device::texture_from_raw` transfers ownership of the retained Metal Y (`R8Unorm`) and
        // UV (`Rg8Unorm`) plane textures into `wgpu::hal::metal::Texture` wrappers.
        let (y_hal, uv_hal) = unsafe {
            let Some(hal_device) = gpu.device.as_hal::<wgpu::hal::api::Metal>() else {
                return Err("IOSurface NV12 import requires the Metal backend".to_owned());
            };
            let raw_device = hal_device.raw_device();

            let y_align =
                raw_device.minimumLinearTextureAlignmentForPixelFormat(MTLPixelFormat::R8Unorm);
            if y_align > 0 && !y_bpr.is_multiple_of(y_align) {
                return Err(format!(
                    "IOSurface {iosurface_id} Y bytes_per_row {y_bpr} not aligned to Metal minimum {y_align}"
                ));
            }
            let uv_align =
                raw_device.minimumLinearTextureAlignmentForPixelFormat(MTLPixelFormat::RG8Unorm);
            if uv_align > 0 && !uv_bpr.is_multiple_of(uv_align) {
                return Err(format!(
                    "IOSurface {iosurface_id} UV bytes_per_row {uv_bpr} not aligned to Metal minimum {uv_align}"
                ));
            }

            let y_desc =
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::R8Unorm,
                    width as usize,
                    height as usize,
                    false,
                );
            y_desc.setUsage(MTLTextureUsage::ShaderRead);
            let y_raw = raw_device
                .newTextureWithDescriptor_iosurface_plane(&y_desc, &surface, 0)
                .ok_or_else(|| {
                    format!("Metal refused Y plane texture over IOSurface {iosurface_id}")
                })?;

            let uv_desc =
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::RG8Unorm,
                    uv_w as usize,
                    uv_h as usize,
                    false,
                );
            uv_desc.setUsage(MTLTextureUsage::ShaderRead);
            let uv_raw = raw_device
                .newTextureWithDescriptor_iosurface_plane(&uv_desc, &surface, 1)
                .ok_or_else(|| {
                    format!("Metal refused UV plane texture over IOSurface {iosurface_id}")
                })?;

            let y_hal = wgpu::hal::metal::Device::texture_from_raw(
                y_raw,
                wgpu::TextureFormat::R8Unorm,
                MTLTextureType::Type2D,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width,
                    height,
                    depth: 1,
                },
                None,
            );
            let uv_hal = wgpu::hal::metal::Device::texture_from_raw(
                uv_raw,
                wgpu::TextureFormat::Rg8Unorm,
                MTLTextureType::Type2D,
                1,
                1,
                wgpu::hal::CopyExtent {
                    width: uv_w,
                    height: uv_h,
                    depth: 1,
                },
                None,
            );
            (y_hal, uv_hal)
        };
        let y_wgpu_desc = sampled_desc(width, height, wgpu::TextureFormat::R8Unorm);
        let uv_wgpu_desc = sampled_desc(uv_w, uv_h, wgpu::TextureFormat::Rg8Unorm);
        // SAFETY: `y_hal` wraps a Metal `R8Unorm` texture created on this `gpu.device` with extent
        // `(width, height, 1)` matching `y_wgpu_desc`, backed by the validated IOSurface plane 0
        // and used strictly as a sampled `RESOURCE` texture.
        let y_texture = unsafe {
            gpu.device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                y_hal,
                &y_wgpu_desc,
                wgpu::TextureUses::RESOURCE,
            )
        };
        // SAFETY: `uv_hal` wraps a Metal `Rg8Unorm` texture created on this `gpu.device` with
        // extent `(uv_w, uv_h, 1)` matching `uv_wgpu_desc`, backed by the validated IOSurface
        // plane 1 and used strictly as a sampled `RESOURCE` texture.
        let uv_texture = unsafe {
            gpu.device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                uv_hal,
                &uv_wgpu_desc,
                wgpu::TextureUses::RESOURCE,
            )
        };
        Ok(ImportedNv12Textures {
            y_texture,
            uv_texture,
            width,
            height,
        })
    }
}
