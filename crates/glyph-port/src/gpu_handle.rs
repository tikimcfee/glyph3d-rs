//! Zero-copy platform GPU surface handles and DRM format/modifier constants shared across
//! `glyph-gpu`, `glyph-port`, `glyph-compose`, `glyph-wayland`, and `glyph-host`.

use crate::surface::PixelFormat;

/// DRM fourcc `AR24` — 32-bit little-endian BGRA (`[B, G, R, A]`, premultiplied alpha).
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// DRM fourcc `XR24` — 32-bit little-endian BGRX (`[B, G, R, X]`, opaque alpha).
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
/// DRM fourcc `AB24` — 32-bit little-endian RGBA (`[R, G, B, A]`, premultiplied alpha).
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
/// DRM fourcc `XB24` — 32-bit little-endian RGBX (`[R, G, B, X]`, opaque alpha).
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

/// Linear (untiled) DRM format modifier (`DRM_FORMAT_MOD_LINEAR = 0`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Invalid / implicit DRM format modifier (`DRM_FORMAT_MOD_INVALID`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Platform-native zero-copy GPU surface handle handed across [`crate::SurfaceProvider::take_gpu_surface`].
#[derive(Debug)]
pub enum GpuSurfaceHandle {
    /// Linux Vulkan DMA-BUF single-plane zero-copy GPU buffer.
    #[cfg(target_os = "linux")]
    DmaBuf {
        fd: std::os::fd::OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        /// DRM fourcc (`DRM_FORMAT_ARGB8888`, `DRM_FORMAT_XRGB8888`, `DRM_FORMAT_ABGR8888`, `DRM_FORMAT_XBGR8888`).
        drm_format: u32,
        /// DRM format modifier (`DRM_FORMAT_MOD_LINEAR` or vendor single-plane modifier).
        modifier: u64,
        /// Optional DRM `sync_file` acquire fence signalled when producer GPU writes complete.
        acquire_fence: Option<std::os::fd::OwnedFd>,
        /// Whether RGB channels are premultiplied by alpha.
        premultiplied: bool,
    },
    /// macOS cross-process `IOSurface` ID (`IOSurfaceLookup(id)` -> `MTLTexture`).
    IoSurface {
        iosurface_id: u32,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
    },
}

impl GpuSurfaceHandle {
    /// Pixel dimensions `(width, height)` of this GPU surface handle.
    #[must_use]
    pub fn size_px(&self) -> (u32, u32) {
        match self {
            #[cfg(target_os = "linux")]
            Self::DmaBuf { width, height, .. } => (*width, *height),
            Self::IoSurface { width, height, .. } => (*width, *height),
        }
    }

    /// Whether the backing pixels are premultiplied alpha.
    #[must_use]
    pub fn premultiplied(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::DmaBuf { premultiplied, .. } => *premultiplied,
            Self::IoSurface { premultiplied, .. } => *premultiplied,
        }
    }
}

/// Whether a DRM fourcc has an ignored alpha channel (must be sampled as opaque `1.0`).
#[must_use]
pub const fn drm_format_is_opaque(fourcc: u32) -> bool {
    matches!(fourcc, DRM_FORMAT_XRGB8888 | DRM_FORMAT_XBGR8888)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_fourcc_constants_match_linux_uapi() {
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
        assert_eq!(DRM_FORMAT_XRGB8888, 0x3432_5258);
        assert_eq!(DRM_FORMAT_ABGR8888, 0x3432_4241);
        assert_eq!(DRM_FORMAT_XBGR8888, 0x3432_4258);
        assert!(drm_format_is_opaque(DRM_FORMAT_XRGB8888));
        assert!(drm_format_is_opaque(DRM_FORMAT_XBGR8888));
        assert!(!drm_format_is_opaque(DRM_FORMAT_ARGB8888));
        assert!(!drm_format_is_opaque(DRM_FORMAT_ABGR8888));
    }

    #[test]
    fn iosurface_handle_reports_size_and_premul() {
        let h = GpuSurfaceHandle::IoSurface {
            iosurface_id: 42,
            width: 1280,
            height: 720,
            format: PixelFormat::Bgra8,
            premultiplied: true,
        };
        assert_eq!(h.size_px(), (1280, 720));
        assert!(h.premultiplied());
    }
}
