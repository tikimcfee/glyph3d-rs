//! Platform zero-copy GPU surface imports (Linux Vulkan DMA-BUF and macOS `IOSurface`).

use super::*;

/// Zero-copy DMA-BUF import end to end on the real Vulkan device: a linear, exportable
/// `VkImage` filled from the host is exported with `vkGetMemoryFdKHR`, imported through
/// [`StageCompositor::import_gpu_surface`], drawn as a window slab, and read back.
#[cfg(target_os = "linux")]
mod dmabuf {
    use std::os::fd::{FromRawFd, OwnedFd};

    use ash::vk;
    use glyph_port::{
        GpuSurfaceHandle, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID,
        DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888,
    };

    use super::*;

    const SRC: u32 = 64;

    /// An exporter image and its memory, destroyed on drop (before the device: bind the
    /// [`glyph_gpu::gpu::test_device`] context first).
    struct Exported {
        device: ash::Device,
        image: vk::Image,
        memory: vk::DeviceMemory,
    }

    impl Drop for Exported {
        fn drop(&mut self) {
            // SAFETY: both were made on `device` by `export_linear`; the GPU finished with
            // the aliasing import (render_to_rgba waits for its readback).
            unsafe {
                self.device.destroy_image(self.image, None);
                self.device.free_memory(self.memory, None);
            }
        }
    }

    fn dmabuf_device(gpu: &GpuContext) -> bool {
        let ok = gpu
            .device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
            && StageCompositor::dmabuf_capabilities(gpu).is_some_and(|c| {
                c.formats
                    .contains(&(DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR))
            });
        if !ok {
            eprintln!("skip: device has no linear AR24 DMA-BUF import");
        }
        ok
    }

    /// A `SRC`×`SRC` linear DMA-BUF of `format` whose every texel holds `texel` bytes, as
    /// `(fd, row_pitch, offset, exporter)`.
    fn export_linear(
        gpu: &GpuContext,
        format: vk::Format,
        texel: [u8; 4],
    ) -> (OwnedFd, u32, u32, Exported) {
        // SAFETY: raw Vulkan calls on the test device's own handles, each struct living
        // through its call; the hal guard is dropped before wgpu is used again.
        unsafe {
            let hal = gpu
                .device
                .as_hal::<wgpu::hal::api::Vulkan>()
                .expect("Vulkan device");
            let device = hal.raw_device().clone();
            let instance = hal.shared_instance().raw_instance().clone();
            let phys = hal.raw_physical_device();
            drop(hal);

            let mods = [DRM_FORMAT_MOD_LINEAR];
            let mut mod_list =
                vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);
            let mut ext = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D {
                    width: SRC,
                    height: SRC,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext)
                .push_next(&mut mod_list);
            let image = device.create_image(&info, None).expect("exportable image");
            let req = device.get_image_memory_requirements(image);
            let props = instance.get_physical_device_memory_properties(phys);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let type_index = (0..props.memory_type_count)
                .find(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && props.memory_types[i as usize].property_flags.contains(want)
                })
                .expect("a host-visible memory type for a linear exportable image");
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(type_index)
                .push_next(&mut export)
                .push_next(&mut dedicated);
            let memory = device.allocate_memory(&alloc, None).expect("export memory");
            let exported = Exported {
                device: device.clone(),
                image,
                memory,
            };
            device
                .bind_image_memory(image, memory, 0)
                .expect("bind export memory");
            let layout = device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            );
            let ptr = device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .expect("map export memory")
                .cast::<u8>();
            for y in 0..u64::from(SRC) {
                let row = ptr.add((layout.offset + y * layout.row_pitch) as usize);
                for x in 0..SRC as usize {
                    std::ptr::copy_nonoverlapping(texel.as_ptr(), row.add(x * 4), 4);
                }
            }
            device.unmap_memory(memory);
            let fd_fn = ash::khr::external_memory_fd::Device::new(&instance, &device);
            let raw_fd = fd_fn
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
                )
                .expect("vkGetMemoryFdKHR");
            (
                OwnedFd::from_raw_fd(raw_fd),
                u32::try_from(layout.row_pitch).expect("row pitch fits"),
                u32::try_from(layout.offset).expect("offset fits"),
                exported,
            )
        }
    }

    fn handle(fd: OwnedFd, stride: u32, offset: u32, drm_format: u32) -> GpuSurfaceHandle {
        GpuSurfaceHandle::DmaBuf {
            fd,
            width: SRC,
            height: SRC,
            stride,
            offset,
            drm_format,
            modifier: DRM_FORMAT_MOD_LINEAR,
            acquire_fence: None,
            premultiplied: true,
        }
    }

    /// Draw texture `id` on one 200×200 slab and return the pixel at its centre.
    fn draw_centre(comp: &mut StageCompositor, gpu: &GpuContext, id: u64) -> [u8; 4] {
        let slab = Transform3D::from_translation(Vec3::ZERO);
        let windows = [WindowDraw {
            id: WindowId(id),
            transform: slab,
            bounds: Bounds3D::flat(200.0, 200.0),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: id,
                size_px: (SRC, SRC),
                expect_px: (SRC, SRC),
                premultiplied: true,
                src_rect: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let buf = comp.render_to_rgba(gpu, W, H, &frame);
        assert_eq!(comp.stats().missing_textures, 0, "texture {id} registered");
        let (gx, gy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
        pixel(&buf, gx, gy)
    }

    fn assert_near(got: [u8; 4], want: [u8; 3], what: &str) {
        let ok = got
            .iter()
            .zip(want)
            .all(|(&g, w)| (i32::from(g) - i32::from(w)).abs() <= 6);
        assert!(ok, "{what}: got {got:?}, want ~{want:?}");
    }

    #[test]
    fn gpu_dmabuf_import_renders_linear_bgra_and_rgba_zero_copy() {
        let gpu = glyph_gpu::gpu::test_device::context();
        if !dmabuf_device(&gpu) {
            return;
        }
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

        // Teal, AR24: memory bytes [B, G, R, A].
        let (fd, stride, offset, _teal_src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [180, 160, 20, 255]);
        comp.import_gpu_surface(&gpu, 301, handle(fd, stride, offset, DRM_FORMAT_ARGB8888))
            .expect("AR24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 301),
            [20, 160, 180],
            "AR24 teal",
        );

        // Coral, AB24: memory bytes [R, G, B, A].
        let (fd, stride, offset, _coral_src) =
            export_linear(&gpu, vk::Format::R8G8B8A8_UNORM, [240, 110, 80, 255]);
        comp.import_gpu_surface(&gpu, 302, handle(fd, stride, offset, DRM_FORMAT_ABGR8888))
            .expect("AB24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 302),
            [240, 110, 80],
            "AB24 coral",
        );

        // XR24 with a zero X byte: the alpha channel is ignored, so the slab shows the colour.
        let (fd, stride, offset, _x_src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [180, 160, 20, 0]);
        comp.import_gpu_surface(&gpu, 303, handle(fd, stride, offset, DRM_FORMAT_XRGB8888))
            .expect("XR24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 303),
            [20, 160, 180],
            "XR24 opaque",
        );

        // A later CPU frame under an imported id gets its own texture, never written into the
        // producer's memory (the import has no COPY_DST usage: a write would fail validation).
        // Same size and wgpu format as import 301 (premultiplied BGRA -> `Bgra8Unorm`), so
        // only the import mark forces the new allocation.
        let cpu = glyph_port::PixelFrame {
            width: SRC,
            height: SRC,
            stride: SRC * 4,
            format: glyph_port::PixelFormat::Bgra8,
            premultiplied: true,
            data: [30u8, 200, 10, 255].repeat((SRC * SRC) as usize),
        };
        assert!(comp.upload_pixel_frame(&gpu, 301, &cpu));
        assert_near(
            draw_centre(&mut comp, &gpu, 301),
            [10, 200, 30],
            "CPU frame after import",
        );
    }

    #[test]
    fn gpu_dmabuf_import_refuses_bad_params_and_non_dmabuf_fds() {
        let gpu = glyph_gpu::gpu::test_device::context();
        if !dmabuf_device(&gpu) {
            return;
        }
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let (fd, stride, offset, _src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [1, 2, 3, 255]);
        let dup = |fd: &OwnedFd| fd.try_clone().expect("dup dmabuf fd");
        let with = |f: &dyn Fn(&mut GpuSurfaceHandle)| {
            let mut h = handle(dup(&fd), stride, offset, DRM_FORMAT_ARGB8888);
            f(&mut h);
            h
        };
        let cases: [(&str, GpuSurfaceHandle); 6] = [
            (
                "zero width",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { width, .. } = h {
                        *width = 0;
                    }
                }),
            ),
            (
                "over-limit height",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { height, .. } = h {
                        *height = u32::MAX;
                    }
                }),
            ),
            (
                "unknown fourcc",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { drm_format, .. } = h {
                        *drm_format = u32::from_le_bytes(*b"NV12");
                    }
                }),
            ),
            (
                "stride below width*4",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { stride, .. } = h {
                        *stride = SRC * 4 - 4;
                    }
                }),
            ),
            (
                "implicit modifier",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { modifier, .. } = h {
                        *modifier = DRM_FORMAT_MOD_INVALID;
                    }
                }),
            ),
            (
                "unadvertised modifier",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { modifier, .. } = h {
                        *modifier = 0x00de_adbe_ef00_0001;
                    }
                }),
            ),
        ];
        for (what, h) in cases {
            let err = comp.import_gpu_surface(&gpu, 400, h).expect_err(what);
            eprintln!("{what}: {err}");
        }
        // A fd that is not a DMA-BUF at all: Vulkan refuses it with an error code.
        let not_dmabuf: OwnedFd = std::fs::File::open("/dev/null").expect("/dev/null").into();
        let err = comp
            .import_gpu_surface(
                &gpu,
                400,
                handle(not_dmabuf, stride, offset, DRM_FORMAT_ARGB8888),
            )
            .expect_err("non-DMA-BUF fd");
        eprintln!("non-DMA-BUF fd: {err}");
        assert!(
            !comp.textures.registered.contains_key(&400),
            "no refused import registered"
        );
        // The valid handle still imports after all the refusals.
        comp.import_gpu_surface(&gpu, 401, handle(fd, stride, offset, DRM_FORMAT_ARGB8888))
            .expect("valid import after refusals");
    }

    #[test]
    fn iosurface_handle_is_refused_off_macos() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let err = comp
            .import_gpu_surface(
                &gpu,
                500,
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: 7,
                    width: 16,
                    height: 16,
                    format: glyph_port::PixelFormat::Bgra8,
                    premultiplied: true,
                },
            )
            .expect_err("no IOSurface off macOS");
        assert!(err.contains("macOS"), "{err}");
    }
}

#[cfg(target_os = "macos")]
mod iosurface_import {
    use std::ffi::c_void;

    use glyph_port::{GpuSurfaceHandle, PixelFormat};

    use super::*;

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type IOSurfaceRef = *mut c_void;

    const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFTypeRef;
        fn CFDictionaryCreateMutable(
            allocator: CFTypeRef,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFMutableDictionaryRef;
        fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
        fn CFNumberCreate(allocator: CFTypeRef, the_type: isize, value: *const c_void)
            -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        static kIOSurfaceWidth: CFStringRef;
        static kIOSurfaceHeight: CFStringRef;
        static kIOSurfaceBytesPerElement: CFStringRef;
        static kIOSurfaceBytesPerRow: CFStringRef;
        static kIOSurfacePixelFormat: CFStringRef;
        static kIOSurfaceIsGlobal: CFStringRef;
        fn IOSurfaceCreate(properties: CFMutableDictionaryRef) -> IOSurfaceRef;
        fn IOSurfaceGetID(buffer: IOSurfaceRef) -> u32;
        fn IOSurfaceLock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceGetBaseAddress(buffer: IOSurfaceRef) -> *mut c_void;
        fn IOSurfaceGetBytesPerRow(buffer: IOSurfaceRef) -> usize;
    }

    struct OwnedIoSurface(IOSurfaceRef);

    impl OwnedIoSurface {
        fn new_solid_bgra(width: u32, height: u32, bgra: [u8; 4]) -> Self {
            let number = |v: i32| {
                // SAFETY: `v` lives across `CFNumberCreate`, which copies the i32 by value.
                unsafe {
                    CFNumberCreate(
                        std::ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw const v).cast(),
                    )
                }
            };
            // SAFETY: CoreFoundation/IOSurface FFI calls with valid non-null dictionary and
            // surface handles; every temporary CF object is released after insertion, and the
            // locked base address covers `height * stride` bytes (`stride >= width * 4`).
            unsafe {
                let dict = CFDictionaryCreateMutable(
                    std::ptr::null(),
                    0,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                );
                assert!(!dict.is_null(), "CFDictionaryCreateMutable failed");
                let pairs = [
                    (kIOSurfaceWidth, number(width as i32)),
                    (kIOSurfaceHeight, number(height as i32)),
                    (kIOSurfaceBytesPerElement, number(4)),
                    (kIOSurfaceBytesPerRow, number(width as i32 * 4)),
                    (kIOSurfacePixelFormat, number(PIXEL_FORMAT_BGRA)),
                ];
                for (k, v) in pairs {
                    assert!(!v.is_null(), "CFNumberCreate failed");
                    CFDictionarySetValue(dict, k, v);
                    CFRelease(v);
                }
                CFDictionarySetValue(dict, kIOSurfaceIsGlobal, kCFBooleanTrue);
                let surf = IOSurfaceCreate(dict);
                CFRelease(dict.cast());
                assert!(!surf.is_null(), "IOSurfaceCreate failed");
                assert_eq!(IOSurfaceLock(surf, 0, std::ptr::null_mut()), 0);
                let base = IOSurfaceGetBaseAddress(surf).cast::<u8>();
                let stride = IOSurfaceGetBytesPerRow(surf);
                assert!(!base.is_null(), "IOSurfaceGetBaseAddress returned null");
                assert!(
                    stride >= width as usize * 4,
                    "IOSurface stride {stride} < width*4"
                );
                for y in 0..height as usize {
                    let row =
                        std::slice::from_raw_parts_mut(base.add(y * stride), width as usize * 4);
                    for px in row.as_chunks_mut::<4>().0 {
                        *px = bgra;
                    }
                }
                assert_eq!(IOSurfaceUnlock(surf, 0, std::ptr::null_mut()), 0);
                Self(surf)
            }
        }

        fn id(&self) -> u32 {
            // SAFETY: `self.0` is a live retained `IOSurfaceRef`.
            unsafe { IOSurfaceGetID(self.0) }
        }
    }

    impl Drop for OwnedIoSurface {
        fn drop(&mut self) {
            // SAFETY: `self.0` was created with +1 retain count by `IOSurfaceCreate`.
            unsafe { CFRelease(self.0.cast()) };
        }
    }

    #[test]
    fn gpu_iosurface_zero_copy_import_renders_exact_pixels() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

        // Solid BGRA = [200, 220, 40, 255] => expected RGBA readback [40, 220, 200, 255].
        let surf = OwnedIoSurface::new_solid_bgra(64, 64, [200, 220, 40, 255]);
        let id = surf.id();
        assert_ne!(id, 0, "global IOSurface must have non-zero ID");

        comp.import_gpu_surface(
            &gpu,
            601,
            GpuSurfaceHandle::IoSurface {
                iosurface_id: id,
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
        )
        .expect("Metal zero-copy IOSurface import");

        let slab = Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0));
        let bounds = Bounds3D::flat(200.0, 200.0);
        let windows = [WindowDraw {
            id: WindowId(601),
            transform: slab,
            bounds,
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: 601,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: true,
                src_rect: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let buf = comp.render_to_rgba(&gpu, W, H, &frame);
        let (gx, gy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
        let c = pixel(&buf, gx, gy);
        assert!(
            (c[0] as i32 - 40).abs() <= 4
                && (c[1] as i32 - 220).abs() <= 4
                && (c[2] as i32 - 200).abs() <= 4,
            "expected IOSurface BGRA [200,220,40,255] -> RGBA ~[40,220,200], got {c:?}"
        );

        // Zero or mismatched dimensions must fail cleanly.
        assert!(comp
            .import_gpu_surface(
                &gpu,
                602,
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: id,
                    width: 32,
                    height: 64,
                    format: PixelFormat::Bgra8,
                    premultiplied: true,
                },
            )
            .is_err());
    }
}
