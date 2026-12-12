//! Platform external GPU memory capability queries (Linux Vulkan DMA-BUF format/modifier
//! tables and DRM render node discovery).
//!
//! Pure data types stay available with `--no-default-features`; the adapter query compiles
//! under the `wgpu` feature, and does real work only on Linux Vulkan.
//!
//! What gets advertised is what [`wgpu::hal`]'s Vulkan `texture_from_dmabuf_fd` (wgpu-hal 30)
//! can import: one memory plane, sampled, `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT`. A
//! modifier is listed only when the driver reports it sampleable with a single plane AND
//! `vkGetPhysicalDeviceImageFormatProperties2` reports a DMA-BUF image with that modifier
//! importable, so a client allocating from this table always gets a buffer the compositor
//! can import zero-copy.

use std::path::PathBuf;

/// Linux Vulkan DMA-BUF capabilities advertised to nested Wayland (`zwp_linux_dmabuf_v1` v4)
/// and out-of-process `SurfacePort` producers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DmabufCapabilities {
    /// `dev_t` of the DRM render node backing this Vulkan adapter.
    pub main_device: u64,
    /// Optional path to the DRM render node (e.g. `/dev/dri/renderD128`) for explicit syncobj.
    pub render_node: Option<PathBuf>,
    /// Supported single-plane `(drm_fourcc, drm_modifier)` pairs sampleable on this GPU.
    /// Per format, `DRM_FORMAT_MOD_LINEAR` (0) comes first when supported.
    pub formats: Vec<(u32, u64)>,
}

/// Upper bound on advertised `(fourcc, modifier)` pairs (a Wayland format table stays small).
pub const MAX_DMABUF_FORMAT_PAIRS: usize = 256;

/// Query single-plane Vulkan DMA-BUF import capabilities for `gpu` (Linux Vulkan only).
///
/// Returns `None` on non-Linux targets, non-Vulkan backends, or when the device lacks
/// `wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`, `VK_EXT_physical_device_drm`, or any
/// importable single-plane format.
#[cfg(feature = "wgpu")]
#[must_use]
pub fn query_dmabuf_capabilities(gpu: &crate::gpu::GpuContext) -> Option<DmabufCapabilities> {
    #[cfg(target_os = "linux")]
    {
        linux::query(gpu)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = gpu;
        None
    }
}

#[cfg(all(feature = "wgpu", target_os = "linux"))]
mod linux {
    use std::os::linux::fs::MetadataExt;
    use std::path::PathBuf;

    use ash::vk;

    use super::{DmabufCapabilities, MAX_DMABUF_FORMAT_PAIRS};

    // DRM fourccs (little-endian `fourcc_code`), the same values `glyph-port::gpu_handle`
    // names; repeated here because `glyph-gpu` sits below `glyph-port`.
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AB24: u32 = u32::from_le_bytes(*b"AB24");
    const XB24: u32 = u32::from_le_bytes(*b"XB24");
    const MOD_LINEAR: u64 = 0;

    /// Each importable fourcc and the Vulkan format whose memory layout it names.
    const FORMATS: [(u32, vk::Format); 4] = [
        (AR24, vk::Format::B8G8R8A8_UNORM),
        (XR24, vk::Format::B8G8R8A8_UNORM),
        (AB24, vk::Format::R8G8B8A8_UNORM),
        (XB24, vk::Format::R8G8B8A8_UNORM),
    ];

    pub(super) fn query(gpu: &crate::gpu::GpuContext) -> Option<DmabufCapabilities> {
        if !gpu
            .device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
        {
            return None;
        }
        // SAFETY: the hal adapter is used only inside this call, while `gpu.adapter` is
        // alive, for read-only physical-device queries.
        let hal = unsafe { gpu.adapter.as_hal::<wgpu::hal::api::Vulkan>() }?;
        let shared = hal.shared_instance();
        // `vkGetPhysicalDevice*2` are core 1.1 entry points in ash's instance table.
        if shared.instance_api_version() < vk::API_VERSION_1_1 {
            return None;
        }
        let instance = shared.raw_instance();
        let phys = hal.raw_physical_device();

        // SAFETY: `phys` was enumerated from `instance`, which outlives the call.
        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.ok()?;
        let has =
            |name: &std::ffi::CStr| exts.iter().any(|e| e.extension_name_as_c_str() == Ok(name));
        if !has(ash::ext::physical_device_drm::NAME)
            || !has(ash::ext::image_drm_format_modifier::NAME)
        {
            return None;
        }

        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        // SAFETY: VK_EXT_physical_device_drm is supported (checked above), so chaining its
        // properties struct is valid; both structs live through the call.
        unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
        let (major, minor) = if drm.has_render == vk::TRUE {
            (drm.render_major, drm.render_minor)
        } else if drm.has_primary == vk::TRUE {
            (drm.primary_major, drm.primary_minor)
        } else {
            return None;
        };
        let main_device = dev_t(major, minor)?;
        let render_node = find_render_node(main_device);

        // Query all four formats first, place `MOD_LINEAR` for every supported format up front
        // so XR24/AB24/XB24 can never be starved by the cap, then interleave vendor modifiers
        // round-robin up to `MAX_DMABUF_FORMAT_PAIRS`.
        let per_format: Vec<(u32, Vec<u64>)> = FORMATS
            .iter()
            .map(|&(fourcc, vk_format)| (fourcc, importable_modifiers(instance, phys, vk_format)))
            .collect();
        let mut formats: Vec<(u32, u64)> = Vec::new();
        for (fourcc, mods) in &per_format {
            if mods.contains(&MOD_LINEAR)
                && formats.len() < MAX_DMABUF_FORMAT_PAIRS
                && !formats.contains(&(*fourcc, MOD_LINEAR))
            {
                formats.push((*fourcc, MOD_LINEAR));
            }
        }
        let max_len = per_format.iter().map(|(_, m)| m.len()).max().unwrap_or(0);
        for idx in 0..max_len {
            if formats.len() >= MAX_DMABUF_FORMAT_PAIRS {
                break;
            }
            for (fourcc, mods) in &per_format {
                if formats.len() >= MAX_DMABUF_FORMAT_PAIRS {
                    break;
                }
                if let Some(&modifier) = mods.get(idx) {
                    if !formats.contains(&(*fourcc, modifier)) {
                        formats.push((*fourcc, modifier));
                    }
                }
            }
        }
        (main_device != 0 && !formats.is_empty()).then_some(DmabufCapabilities {
            main_device,
            render_node,
            formats,
        })
    }

    /// Linux `dev_t` for a DRM node's `(major, minor)`, refusing values that do not fit.
    fn dev_t(major: i64, minor: i64) -> Option<u64> {
        let major = u32::try_from(major).ok()?;
        let minor = u32::try_from(minor).ok()?;
        Some(libc::makedev(major, minor))
    }

    /// The `/dev/dri/renderD*` node whose `st_rdev` is `dev`. A primary-node `dev`
    /// (no render node) finds none.
    fn find_render_node(dev: u64) -> Option<PathBuf> {
        std::fs::read_dir("/dev/dri")
            .ok()?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
            .map(|e| e.path())
            .find(|p| std::fs::metadata(p).is_ok_and(|m| m.st_rdev() == dev))
    }

    /// Reject modifiers carrying auxiliary compression metadata (AMD DCC, Intel CCS, NVIDIA
    /// compressed block-linear) that a Vulkan `UNDEFINED -> SHADER_READ` layout transition is
    /// allowed to discard. Linear (`0`) and uncompressed tiled modifiers stay enabled.
    fn is_uncompressed_modifier(modifier: u64) -> bool {
        if modifier == MOD_LINEAR {
            return true;
        }
        let vendor = modifier >> 56;
        match vendor {
            // Intel (DRM_FORMAT_MOD_VENDOR_INTEL = 0x01): keep X/Y/Yf/4-tiled, skip CCS (4..=12 except 9).
            0x01 => {
                let code = modifier & 0x00ff_ffff_ffff_ffff;
                matches!(code, 1 | 2 | 3 | 9)
            }
            // AMD (DRM_FORMAT_MOD_VENDOR_AMD = 0x02): skip AMD_FMT_MOD_DCC (bit 13).
            0x02 => (modifier & (1 << 13)) == 0,
            // NVIDIA (DRM_FORMAT_MOD_VENDOR_NVIDIA = 0x03): skip block-linear compression bits 23..=25.
            0x03 => ((modifier >> 23) & 0x7) == 0,
            // Deny unknown vendors (e.g. ARM AFBC 0x08, Qualcomm UBWC 0x05) to avoid UNDEFINED-layout corruption.
            _ => false,
        }
    }

    /// Single-plane, sampleable, uncompressed, DMA-BUF-importable modifiers for `format`, linear first.
    fn importable_modifiers(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        format: vk::Format,
    ) -> Vec<u64> {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fp = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: VK_EXT_image_drm_format_modifier is supported; first call fills the count.
        unsafe { instance.get_physical_device_format_properties2(phys, format, &mut fp) };
        let count = list.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props);
        let mut fp = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above; `props` holds `count` elements and outlives the call.
        unsafe { instance.get_physical_device_format_properties2(phys, format, &mut fp) };
        let filled = (list.drm_format_modifier_count as usize).min(count);

        let mut out: Vec<u64> = props[..filled]
            .iter()
            .filter(|p| {
                p.drm_format_modifier_plane_count == 1
                    && p.drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
            })
            .map(|p| p.drm_format_modifier)
            .filter(|&m| is_uncompressed_modifier(m))
            .filter(|&m| dmabuf_importable(instance, phys, format, m))
            .collect();
        out.sort_by_key(|&m| m != MOD_LINEAR);
        out.dedup();
        out
    }

    /// Whether a sampled 2D image of `format` with `modifier` can be imported from a DMA-BUF.
    fn dmabuf_importable(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        format: vk::Format,
        modifier: u64,
    ) -> bool {
        let mut drm_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut ext_info)
            .push_next(&mut drm_info);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        // SAFETY: the extensions behind every chained struct are supported (the device has
        // VULKAN_EXTERNAL_MEMORY_DMA_BUF); all structs live through the call.
        let ok = unsafe {
            instance.get_physical_device_image_format_properties2(phys, &info, &mut props)
        }
        .is_ok();
        ok && ext_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dev_t_matches_linux_makedev_layout() {
            // renderD128 is char 226:128 on Linux.
            assert_eq!(dev_t(226, 128), Some((226 << 8) | 128));
            assert_eq!(dev_t(-1, 0), None);
            assert_eq!(dev_t(0, i64::from(u32::MAX) + 1), None);
        }

        #[test]
        fn fourccs_match_linux_uapi() {
            assert_eq!(AR24, 0x3432_5241);
            assert_eq!(XR24, 0x3432_5258);
            assert_eq!(AB24, 0x3432_4241);
            assert_eq!(XB24, 0x3432_4258);
        }

        /// The real adapter on this host advertises single-plane formats and a render node
        /// (skips with a message where the device has no DMA-BUF support).
        #[test]
        fn gpu_query_dmabuf_capabilities_reports_render_node_and_formats() {
            let gpu = crate::gpu::test_device::context();
            if !gpu
                .device
                .features()
                .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
            {
                eprintln!("skip: device lacks VULKAN_EXTERNAL_MEMORY_DMA_BUF");
                return;
            }
            let caps = query(&gpu).expect("DMA-BUF device must report capabilities");
            assert_ne!(caps.main_device, 0);
            let node = caps.render_node.as_ref().expect("render node found");
            let meta = std::fs::metadata(node).expect("render node exists");
            assert_eq!(meta.st_rdev(), caps.main_device);
            assert!(!caps.formats.is_empty());
            assert!(caps.formats.len() <= MAX_DMABUF_FORMAT_PAIRS);
            for (i, pair) in caps.formats.iter().enumerate() {
                assert!(!caps.formats[..i].contains(pair), "duplicate pair {pair:?}");
                assert!(FORMATS.iter().any(|(f, _)| *f == pair.0));
            }
            // Linear first per format, where present.
            for (fourcc, _) in FORMATS {
                let mods: Vec<u64> = caps
                    .formats
                    .iter()
                    .filter(|(f, _)| *f == fourcc)
                    .map(|(_, m)| *m)
                    .collect();
                if let Some(pos) = mods.iter().position(|&m| m == MOD_LINEAR) {
                    assert_eq!(pos, 0, "linear must lead {fourcc:#x}: {mods:x?}");
                }
            }
            eprintln!(
                "dmabuf caps: dev={:#x} node={} pairs={} (AR24 mods: {:x?})",
                caps.main_device,
                node.display(),
                caps.formats.len(),
                caps.formats
                    .iter()
                    .filter(|(f, _)| *f == AR24)
                    .map(|(_, m)| *m)
                    .collect::<Vec<_>>()
            );
        }
    }
}
