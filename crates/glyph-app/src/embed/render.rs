//! Offscreen GPU renderer for embedded SurfacePort `glyph-app` panes:
//! - On macOS Metal: zero-copy triple-buffered global `IOSurface` pool (`kIOSurfaceIsGlobal=true`)
//!   wrapped directly as `wgpu::Texture` (`Bgra8UnormSrgb` `RENDER_ATTACHMENT`), retired strictly
//!   on compositor [`glyph_port::SurfacePortResponse::GpuFrameReleased`].
//! - On Linux (and as an automatic fallback on macOS if Metal or `IOSurface` import is
//!   unavailable): cross-platform RGBA8 offscreen render for the 3-slot SHM `FrameRing`.

use std::path::Path;

use anyhow::{anyhow, bail, Result};
#[cfg(target_os = "macos")]
use glyph_compose::STAGE_DEPTH_FORMAT;
use glyph_compose::{ComposeFrame, StageCompositor, OFFSCREEN_FORMAT};
use glyph_gpu::gpu::GpuContext;
use glyph_port::MAX_RING_DIM;
use glyph_ui::{FontMetricsSnapshot, SurfaceFrame, ThemeTokens};
use glyph_wm::OutputId;

use crate::renderer::{build_hud_layers, font_metrics_snapshot, load_ui_font, ortho_camera};

/// Maximum concurrent `IOSurface` slots kept in the active triple-buffered pool.
pub const IOSURFACE_POOL_SIZE: usize = 3;

/// Active embedded pixel transport mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderBackend {
    /// Zero-copy macOS Metal `IOSurface` pool (`GpuFrameReady`).
    IoSurface,
    /// Cross-platform 3-slot SHM `FrameRing` (`FrameReady`).
    Shm,
}

/// Result of rendering one damaged [`SurfaceFrame`] for SurfacePort submission.
#[derive(Debug)]
pub enum EmbeddedFrameOutput {
    /// Rendered zero-copy into a global macOS `IOSurface` (`PixelFormat::Bgra8`, premultiplied).
    IoSurface {
        iosurface_id: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
    },
    /// Rendered into tightly packed RGBA8 sRGB bytes (`PixelFormat::Rgba8`, premultiplied) for
    /// the cross-platform 3-slot SHM `FrameRing`.
    ShmPixels {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
        scale_factor: f32,
    },
    /// Every slot in the `IOSurface` pool is currently leased by the compositor; wait for the
    /// next `GpuFrameReleased` response before rendering again (zero overwrite, zero busy spin).
    PoolBusy,
}

/// Compute bounded physical pixel dimensions `(phys_w, phys_h)` and the exact effective scale
/// factor so `round(round(logical) * eff_scale) == phys` (matching Stage's `configure_px` +
/// `ExternalRingProvider::external_texture` `expect_px` rounding) while staying within `1..=max_dim`.
#[must_use]
pub fn effective_render_size(
    logical_size: (f32, f32),
    scale_factor: f32,
    max_dim: u32,
) -> (u32, u32, f32) {
    let cap = max_dim.clamp(1, MAX_RING_DIM) as f32;
    let lw = if logical_size.0.is_finite() && logical_size.0 > 0.0 {
        logical_size.0.round().max(1.0)
    } else {
        1.0
    };
    let lh = if logical_size.1.is_finite() && logical_size.1 > 0.0 {
        logical_size.1.round().max(1.0)
    } else {
        1.0
    };
    let req_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(0.25, 16.0)
    } else {
        1.0
    };
    let eff_scale = req_scale.min(cap / lw).min(cap / lh).max(1.0 / lw.max(lh));
    let phys_w = (lw * eff_scale).round().clamp(1.0, cap) as u32;
    let phys_h = (lh * eff_scale).round().clamp(1.0, cap) as u32;
    (phys_w, phys_h, eff_scale)
}

/// Offscreen `StageCompositor` renderer supporting zero-copy macOS `IOSurface` and cross-platform
/// SHM `FrameRing` frames.
pub struct EmbeddedRenderer {
    gpu: GpuContext,
    compositor: StageCompositor,
    backend: RenderBackend,
    #[cfg(target_os = "macos")]
    iosurface_pool: macos_iosurface::IoSurfacePool,
    #[cfg(target_os = "macos")]
    depth: Option<((u32, u32), wgpu::TextureView)>,
}

impl EmbeddedRenderer {
    /// Initialize GPU context, `StageCompositor`, UI font, and select the best available backend
    /// (`IoSurface` on macOS Metal unless `force_shm` is set, otherwise `Shm`).
    ///
    /// Returns `(EmbeddedRenderer, char_aspect)`.
    ///
    /// # Errors
    /// Returns an error if `wgpu` initialization or font loading fails.
    pub fn new(
        font_dir: Option<&Path>,
        font_family: Option<&str>,
        font_weight: Option<f32>,
        initial_theme: ThemeTokens,
        force_shm: bool,
    ) -> Result<(Self, Option<f32>)> {
        let gpu = std::panic::catch_unwind(|| pollster::block_on(glyph_gpu::gpu::init(None)))
            .map_err(|_| anyhow!("failed to initialize wgpu adapter/device for embedded app"))?;
        Self::with_gpu(
            gpu,
            font_dir,
            font_family,
            font_weight,
            initial_theme,
            force_shm,
        )
    }

    /// Initialize an [`EmbeddedRenderer`] over an existing [`GpuContext`].
    ///
    /// # Errors
    /// Returns an error if no UI font can be loaded.
    pub fn with_gpu(
        gpu: GpuContext,
        font_dir: Option<&Path>,
        font_family: Option<&str>,
        font_weight: Option<f32>,
        initial_theme: ThemeTokens,
        force_shm: bool,
    ) -> Result<(Self, Option<f32>)> {
        let backend = Self::pick_backend(&gpu, force_shm);
        let target_format = match backend {
            RenderBackend::IoSurface => wgpu::TextureFormat::Bgra8UnormSrgb,
            RenderBackend::Shm => OFFSCREEN_FORMAT,
        };
        let font = load_ui_font(font_dir, font_family, font_weight);
        let mut compositor = StageCompositor::with_font(&gpu, target_format, font);
        if !compositor.has_font() {
            bail!("no font could be loaded for embedded glyph-compose surface");
        }
        let font_aspect = compositor.font().map(|m| m.aspect);
        compositor.set_theme(initial_theme);

        Ok((
            Self {
                gpu,
                compositor,
                backend,
                #[cfg(target_os = "macos")]
                iosurface_pool: macos_iosurface::IoSurfacePool::new(),
                #[cfg(target_os = "macos")]
                depth: None,
            },
            font_aspect,
        ))
    }

    fn pick_backend(gpu: &GpuContext, force_shm: bool) -> RenderBackend {
        if force_shm {
            return RenderBackend::Shm;
        }
        #[cfg(target_os = "macos")]
        {
            if macos_iosurface::has_metal_backend(gpu) {
                return RenderBackend::IoSurface;
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = gpu;
        RenderBackend::Shm
    }

    #[must_use]
    pub const fn backend(&self) -> RenderBackend {
        self.backend
    }

    /// Permanently switch this renderer from zero-copy `IOSurface` to cross-platform SHM
    /// fallback (e.g. if the compositor reports an `IOSurface` import error).
    pub fn fallback_to_shm(&mut self) {
        if self.backend == RenderBackend::Shm {
            return;
        }
        self.backend = RenderBackend::Shm;
        #[cfg(target_os = "macos")]
        {
            self.iosurface_pool.clear();
            self.depth = None;
        }
    }

    /// Build a [`FontMetricsSnapshot`] from the currently loaded compositor font.
    #[must_use]
    pub fn font_metrics(&self, metrics_gen: u32, base_font_px: f32) -> FontMetricsSnapshot {
        font_metrics_snapshot(&self.compositor, metrics_gen, base_font_px)
    }

    /// Live-reload the compositor font with updated `family`, `weight`, and/or `font_dir`.
    pub fn reload_font(
        &mut self,
        family: Option<&str>,
        weight: Option<f32>,
        font_dir: Option<&Path>,
    ) -> Option<f32> {
        let Some(fresh) = load_ui_font(font_dir, family, weight) else {
            log::warn!(
                "glyph-app: embedded live font reload failed (family={family:?}, weight={weight:?}); \
                 keeping active font"
            );
            return None;
        };
        let fmt = self.compositor.target_format();
        let next_comp = StageCompositor::with_font(&self.gpu, fmt, Some(fresh));
        if !next_comp.has_font() {
            return None;
        }
        self.compositor = next_comp;
        self.compositor.font().map(|m| m.aspect)
    }

    /// Record that `iosurface_id` was successfully submitted to Stage with `serial`, marking its
    /// pool slot leased until [`Self::on_gpu_frame_released`] arrives.
    pub fn mark_iosurface_submitted(&mut self, iosurface_id: u32, serial: u64) {
        #[cfg(target_os = "macos")]
        self.iosurface_pool.mark_submitted(iosurface_id, serial);
        #[cfg(not(target_os = "macos"))]
        let _ = (iosurface_id, serial);
    }

    /// True when the active `IOSurface` pool for `(logical_size, scale_factor)` has every slot
    /// currently leased by Stage so rendering would return [`EmbeddedFrameOutput::PoolBusy`].
    #[must_use]
    pub fn is_pool_busy(&self, logical_size: (f32, f32), scale_factor: f32) -> bool {
        #[cfg(target_os = "macos")]
        {
            if self.backend != RenderBackend::IoSurface {
                return false;
            }
            let max_dim = self
                .gpu
                .device
                .limits()
                .max_texture_dimension_2d
                .clamp(1, MAX_RING_DIM);
            let (phys_w, phys_h, _) = effective_render_size(logical_size, scale_factor, max_dim);
            self.iosurface_pool.is_busy_for(phys_w, phys_h)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (logical_size, scale_factor);
            false
        }
    }

    /// Return a compositor-released `IOSurface` slot to the active pool (or drop a retired
    /// pre-resize surface once Stage's Metal GPU has finished sampling it).
    pub fn on_gpu_frame_released(&mut self, iosurface_id: u32, serial: u64) {
        #[cfg(target_os = "macos")]
        self.iosurface_pool.mark_released(iosurface_id, serial);
        #[cfg(not(target_os = "macos"))]
        let _ = (iosurface_id, serial);
    }

    /// Render one [`SurfaceFrame`] at `logical_size` and `scale_factor`.
    ///
    /// On macOS Metal, renders directly into an available global `IOSurface` from the 3-slot pool
    /// and waits for producer GPU completion so Stage can import zero-copy without racing writes.
    /// Automatically falls back to SHM if `IOSurface` creation fails.
    ///
    /// # Errors
    /// Returns an error if offscreen rendering fails on the SHM path.
    pub fn render(
        &mut self,
        logical_size: (f32, f32),
        scale_factor: f32,
        theme: &ThemeTokens,
        fallback_clear_color: [f32; 4],
        frame: &SurfaceFrame,
    ) -> Result<EmbeddedFrameOutput> {
        let max_dim = self
            .gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .clamp(1, MAX_RING_DIM);
        let (phys_w, phys_h, eff_scale) =
            effective_render_size(logical_size, scale_factor, max_dim);
        let render_logical = (phys_w as f32 / eff_scale, phys_h as f32 / eff_scale);

        self.compositor.set_theme(theme.clone());
        let clear_color = frame.clear_color.unwrap_or(fallback_clear_color);
        let hud_layers = build_hud_layers(frame, render_logical);
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(render_logical),
            clear_color,
            windows: &[],
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: None,
        };

        #[cfg(target_os = "macos")]
        if self.backend == RenderBackend::IoSurface {
            match self.render_iosurface(phys_w, phys_h, eff_scale, &compose) {
                Ok(out) => return Ok(out),
                Err(err) => {
                    log::warn!(
                        "glyph-app: zero-copy IOSurface render unavailable ({err}); \
                         falling back to SHM FrameRing"
                    );
                    self.fallback_to_shm();
                }
            }
        }

        let rgba = self
            .compositor
            .try_render_to_rgba_scaled(&self.gpu, phys_w, phys_h, eff_scale, &compose)
            .map_err(|e| anyhow!("embedded SHM offscreen render failed: {e}"))?;
        Ok(EmbeddedFrameOutput::ShmPixels {
            pixels: rgba,
            width: phys_w,
            height: phys_h,
            scale_factor: eff_scale,
        })
    }

    #[cfg(target_os = "macos")]
    fn render_iosurface(
        &mut self,
        phys_w: u32,
        phys_h: u32,
        scale_factor: f32,
        compose: &ComposeFrame<'_>,
    ) -> Result<EmbeddedFrameOutput, String> {
        let Some(slot_idx) = self.iosurface_pool.acquire(&self.gpu, phys_w, phys_h)? else {
            return Ok(EmbeddedFrameOutput::PoolBusy);
        };
        let depth_stale = self
            .depth
            .as_ref()
            .is_none_or(|((dw, dh), _)| *dw != phys_w || *dh != phys_h);
        if depth_stale {
            let depth_view =
                glyph_gpu::create_depth(&self.gpu.device, STAGE_DEPTH_FORMAT, phys_w, phys_h);
            self.depth = Some(((phys_w, phys_h), depth_view));
        }
        let (_, depth_view) = self
            .depth
            .as_ref()
            .ok_or_else(|| "missing embedded depth view".to_owned())?;
        let slot = self.iosurface_pool.slot(slot_idx);
        let target = glyph_compose::StageTarget {
            color_view: &slot.view,
            depth_view,
            color_format: wgpu::TextureFormat::Bgra8UnormSrgb,
            width: phys_w,
            height: phys_h,
            scale_factor,
        };
        let iosurface_id = slot.iosurface_id;
        self.compositor.render(&self.gpu, target, compose);
        // Ensure Metal GPU writes to this IOSurface are flushed before publishing its ID to Stage
        // across separate process command queues.
        let _ = self.gpu.device.poll(wgpu::PollType::wait_indefinitely());
        Ok(EmbeddedFrameOutput::IoSurface {
            iosurface_id,
            width: phys_w,
            height: phys_h,
            scale_factor,
        })
    }
}

#[cfg(target_os = "macos")]
mod macos_iosurface {
    use std::ffi::c_void;

    use glyph_gpu::gpu::GpuContext;
    use objc2_io_surface::IOSurfaceRef;
    use objc2_metal::{
        MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
    };

    use super::IOSURFACE_POOL_SIZE;

    /// Upper bound on pre-resize retired surfaces held awaiting `GpuFrameReleased`.
    const MAX_RETIRED_IOSURFACES: usize = 16;
    /// `kCVPixelFormatType_32BGRA`.
    const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type IOSurfaceRefRaw = *mut c_void;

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
        static kIOSurfaceAllocSize: CFStringRef;
        static kIOSurfacePixelFormat: CFStringRef;
        static kIOSurfaceIsGlobal: CFStringRef;
        fn IOSurfaceCreate(properties: CFMutableDictionaryRef) -> IOSurfaceRefRaw;
        fn IOSurfaceGetID(buffer: IOSurfaceRefRaw) -> u32;
    }

    pub(super) fn has_metal_backend(gpu: &GpuContext) -> bool {
        // SAFETY: read-only check whether `gpu.device` is backed by the Metal HAL.
        unsafe { gpu.device.as_hal::<wgpu::hal::api::Metal>().is_some() }
    }

    /// Compute Metal-aligned `bytes_per_row` for 32-bit BGRA linear IOSurface textures.
    pub(super) fn aligned_bgra_bpr(width: u32, min_align: usize) -> Result<usize, String> {
        let align = min_align.max(16);
        let raw_bpr = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| "IOSurface bytes_per_row overflow".to_owned())?;
        let aligned = raw_bpr
            .checked_add(align - 1)
            .map(|n| (n / align) * align)
            .ok_or_else(|| "IOSurface aligned bytes_per_row overflow".to_owned())?;
        Ok(aligned)
    }

    struct OwnedIoSurface(IOSurfaceRefRaw);

    impl Drop for OwnedIoSurface {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was created with +1 retain by `IOSurfaceCreate` and is released once.
                unsafe { CFRelease(self.0.cast_const()) };
            }
        }
    }

    /// One global BGRA `IOSurface` wrapped as a Metal `Bgra8UnormSrgb` render target texture.
    ///
    /// Field drop order matters: `view` and `texture` drop before `_raw` so Metal finishes with
    /// the texture wrapper before our owned `CFRelease` runs.
    pub(super) struct IoSurfaceSlot {
        pub(super) view: wgpu::TextureView,
        _texture: wgpu::Texture,
        _raw: OwnedIoSurface,
        pub(super) iosurface_id: u32,
        pub(super) in_use: bool,
        pub(super) last_serial: u64,
    }

    impl IoSurfaceSlot {
        fn create(gpu: &GpuContext, width: u32, height: u32) -> Result<Self, String> {
            let min_align = {
                // SAFETY: borrows the live Metal device only to query immutable linear alignment.
                unsafe {
                    let Some(hal_device) = gpu.device.as_hal::<wgpu::hal::api::Metal>() else {
                        return Err("IOSurface pool requires the Metal backend".to_owned());
                    };
                    let raw_dev = hal_device.raw_device();
                    raw_dev
                        .minimumLinearTextureAlignmentForPixelFormat(
                            MTLPixelFormat::BGRA8Unorm_sRGB,
                        )
                        .max(raw_dev.minimumLinearTextureAlignmentForPixelFormat(
                            MTLPixelFormat::BGRA8Unorm,
                        ))
                        .max(16)
                }
            };
            let bpr = aligned_bgra_bpr(width, min_align)?;
            let alloc_size = bpr
                .checked_mul(height as usize)
                .ok_or_else(|| "IOSurface alloc_size overflow".to_owned())?;
            let w_i32 = i32::try_from(width).map_err(|_| "IOSurface width overflow".to_owned())?;
            let h_i32 =
                i32::try_from(height).map_err(|_| "IOSurface height overflow".to_owned())?;
            let bpr_i32 = i32::try_from(bpr).map_err(|_| "IOSurface bpr overflow".to_owned())?;
            let alloc_i32 =
                i32::try_from(alloc_size).map_err(|_| "IOSurface alloc overflow".to_owned())?;

            let number = |v: i32| {
                // SAFETY: `v` lives across `CFNumberCreate`, which copies the 32-bit integer.
                unsafe {
                    CFNumberCreate(
                        std::ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw const v).cast(),
                    )
                }
            };

            // SAFETY: CoreFoundation/IOSurface creation with validated non-null dictionary and
            // integer properties; every temporary CF object is released before returning.
            let (raw_surface, iosurface_id) = unsafe {
                let dict = CFDictionaryCreateMutable(
                    std::ptr::null(),
                    0,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                );
                if dict.is_null() {
                    return Err("CFDictionaryCreateMutable failed".to_owned());
                }
                let entries = [
                    (kIOSurfaceWidth, w_i32),
                    (kIOSurfaceHeight, h_i32),
                    (kIOSurfaceBytesPerElement, 4),
                    (kIOSurfaceBytesPerRow, bpr_i32),
                    (kIOSurfaceAllocSize, alloc_i32),
                    (kIOSurfacePixelFormat, PIXEL_FORMAT_BGRA),
                ];
                for (key, raw_val) in entries {
                    let value = number(raw_val);
                    if value.is_null() {
                        CFRelease(dict.cast_const());
                        return Err("CFNumberCreate failed".to_owned());
                    }
                    CFDictionarySetValue(dict, key, value);
                    CFRelease(value);
                }
                CFDictionarySetValue(dict, kIOSurfaceIsGlobal, kCFBooleanTrue);
                let surface = IOSurfaceCreate(dict);
                CFRelease(dict.cast_const());
                if surface.is_null() {
                    return Err(format!(
                        "IOSurfaceCreate({width}x{height}, bpr={bpr}) returned null"
                    ));
                }
                let id = IOSurfaceGetID(surface);
                (OwnedIoSurface(surface), id)
            };

            if iosurface_id == 0 {
                return Err("IOSurfaceGetID returned 0 for global IOSurface".to_owned());
            }

            // Look up via `IOSurfaceRef::lookup` to obtain a typed `&IOSurfaceRef` for
            // `objc2-metal` without raw pointer casting.
            let cf_surface = IOSurfaceRef::lookup(iosurface_id).ok_or_else(|| {
                format!("IOSurfaceRef::lookup({iosurface_id}) failed for newly created surface")
            })?;

            // SAFETY: `gpu.device.as_hal::<Metal>()` borrows the live Metal device; `cf_surface`
            // is a live single-planar BGRA IOSurface whose dimensions and Metal-aligned
            // `bytes_per_row` match `BGRA8Unorm_sRGB`; `texture_from_raw` takes ownership of the
            // retained 2D Metal render-target texture.
            let hal_texture = unsafe {
                let Some(hal_device) = gpu.device.as_hal::<wgpu::hal::api::Metal>() else {
                    return Err("IOSurface pool requires the Metal backend".to_owned());
                };
                let desc =
                    MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                        MTLPixelFormat::BGRA8Unorm_sRGB,
                        width as usize,
                        height as usize,
                        false,
                    );
                desc.setUsage(MTLTextureUsage::RenderTarget);
                let raw = hal_device
                    .raw_device()
                    .newTextureWithDescriptor_iosurface_plane(&desc, &cf_surface, 0)
                    .ok_or_else(|| {
                        format!(
                            "Metal refused RenderTarget texture over IOSurface {iosurface_id} ({width}x{height})"
                        )
                    })?;
                wgpu::hal::metal::Device::texture_from_raw(
                    raw,
                    wgpu::TextureFormat::Bgra8UnormSrgb,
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

            let wgpu_desc = wgpu::TextureDescriptor {
                label: Some("glyph-app IOSurface render target"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8UnormSrgb,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            };
            // SAFETY: `hal_texture` wraps a freshly created 2D render-target Metal texture on this
            // device matching `wgpu_desc`.
            let texture = unsafe {
                gpu.device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                    hal_texture,
                    &wgpu_desc,
                    wgpu::TextureUses::COLOR_TARGET,
                )
            };
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

            Ok(Self {
                view,
                _texture: texture,
                _raw: raw_surface,
                iosurface_id,
                in_use: false,
                last_serial: 0,
            })
        }
    }

    /// Lazy triple-buffered global `IOSurface` pool with resize retirement so Stage never loses a
    /// live `IOSurface` while its Metal GPU is still sampling it.
    pub(super) struct IoSurfacePool {
        active: Vec<IoSurfaceSlot>,
        retired: Vec<IoSurfaceSlot>,
        size: Option<(u32, u32)>,
        next_cursor: usize,
    }

    impl IoSurfacePool {
        pub(super) const fn new() -> Self {
            Self {
                active: Vec::new(),
                retired: Vec::new(),
                size: None,
                next_cursor: 0,
            }
        }

        pub(super) fn clear(&mut self) {
            self.active.clear();
            self.retired.clear();
            self.size = None;
            self.next_cursor = 0;
        }

        pub(super) fn is_busy_for(&self, width: u32, height: u32) -> bool {
            self.size == Some((width, height))
                && self.active.len() >= IOSURFACE_POOL_SIZE
                && self.active.iter().all(|s| s.in_use)
        }

        pub(super) fn slot(&self, idx: usize) -> &IoSurfaceSlot {
            &self.active[idx]
        }

        fn retire_on_resize(&mut self, width: u32, height: u32) {
            if self.size == Some((width, height)) {
                return;
            }
            for slot in self.active.drain(..) {
                if slot.in_use {
                    self.retired.push(slot);
                }
            }
            while self.retired.len() > MAX_RETIRED_IOSURFACES {
                self.retired.remove(0);
            }
            self.size = Some((width, height));
            self.next_cursor = 0;
        }

        /// Acquire a free slot at `(width, height)` (lazily allocating up to
        /// [`IOSURFACE_POOL_SIZE`]). Returns `Ok(None)` when all 3 slots are leased by Stage.
        pub(super) fn acquire(
            &mut self,
            gpu: &GpuContext,
            width: u32,
            height: u32,
        ) -> Result<Option<usize>, String> {
            self.retire_on_resize(width, height);
            let len = self.active.len();
            for offset in 0..len {
                let idx = (self.next_cursor + offset) % len;
                if !self.active[idx].in_use {
                    self.next_cursor = (idx + 1) % len.max(1);
                    return Ok(Some(idx));
                }
            }
            if len < IOSURFACE_POOL_SIZE {
                let slot = IoSurfaceSlot::create(gpu, width, height)?;
                let idx = self.active.len();
                self.active.push(slot);
                self.next_cursor = (idx + 1) % self.active.len();
                return Ok(Some(idx));
            }
            Ok(None)
        }

        pub(super) fn mark_submitted(&mut self, iosurface_id: u32, serial: u64) {
            if let Some(slot) = self
                .active
                .iter_mut()
                .find(|s| s.iosurface_id == iosurface_id)
            {
                slot.in_use = true;
                slot.last_serial = serial;
            }
        }

        pub(super) fn mark_released(&mut self, iosurface_id: u32, serial: u64) {
            for slot in &mut self.active {
                if slot.iosurface_id == iosurface_id && slot.last_serial <= serial {
                    slot.in_use = false;
                }
            }
            self.retired
                .retain(|s| !(s.iosurface_id == iosurface_id && s.last_serial <= serial));
        }

        #[cfg(test)]
        pub(super) fn active_count(&self) -> usize {
            self.active.len()
        }

        #[cfg(test)]
        pub(super) fn retired_count(&self) -> usize {
            self.retired.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_render_size_clamps_within_max_dim_preserving_exact_scale() {
        assert_eq!(
            effective_render_size((800.0, 600.0), 1.0, 4096),
            (800, 600, 1.0)
        );
        assert_eq!(
            effective_render_size((800.0, 600.0), 2.0, 4096),
            (1600, 1200, 2.0)
        );

        // Fractional WM tile bounds round logical dims first to match Stage's `configure_px` +
        // `ExternalRingProvider::external_texture` `expect_px` (no 1-texel HiDPI drift).
        assert_eq!(
            effective_render_size((1053.3334, 960.0), 2.0, 4096),
            (2106, 1920, 2.0)
        );
        assert_eq!(
            effective_render_size((731.5, 400.25), 2.0, 4096),
            (1464, 800, 2.0)
        );

        // Oversized 5K @ 2x clamps to 4096 while adjusting effective scale symmetrically.
        let (pw, ph, eff) = effective_render_size((3000.0, 2000.0), 2.0, 4096);
        assert_eq!(pw, 4096);
        assert!(ph <= 4096 && ph > 2700);
        assert!((3000.0 * eff - 4096.0).abs() < 1.0);
        assert!((2000.0 * eff - ph as f32).abs() < 1.0);

        // Non-finite / zero inputs sanitize safely.
        assert_eq!(
            effective_render_size((f32::NAN, -5.0), 0.0, 4096),
            (1, 1, 1.0)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_iosurface_render_and_stage_compositor_zero_copy_import_roundtrip() {
        use glyph_compose::{
            ComposeFrame, StageCompositor, WindowContent, WindowDraw, OFFSCREEN_FORMAT,
        };
        use glyph_port::{GpuSurfaceHandle, PixelFormat};
        use glyph_ui::{Color, ResolvedTheme, UiDrawList, UiRect};
        use glyph_wm::{Bounds3D, OutputId, Transform3D, WindowId};

        let gpu = glyph_gpu::gpu::test_device::context();
        let theme = ResolvedTheme::builtin_dark();
        let (mut renderer, _) =
            EmbeddedRenderer::new(None, None, None, theme.tokens.clone(), false)
                .expect("init embedded renderer");
        assert_eq!(renderer.backend(), RenderBackend::IoSurface);

        // Build a non-aligned odd width (333x211 @ 2x = 666x422) to prove Metal BPR alignment works.
        let mut dl = UiDrawList::new(333.0, 211.0);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, 333.0, 211.0],
            fill: Color::rgb_hex(0x22c55e, 1.0).0,
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        let frame = SurfaceFrame {
            main: dl,
            overlay: None,
            clear_color: Some(Color::rgb_hex(0x22c55e, 1.0).0),
            wake: glyph_ui::WakeRequest::Idle,
        };

        // Acquire all 3 slots without releasing -> 4th render returns PoolBusy (zero overwrite!).
        let mut ids = Vec::new();
        for serial in 1..=3u64 {
            match renderer
                .render(
                    (333.0, 211.0),
                    2.0,
                    &theme.tokens,
                    theme.clear_color,
                    &frame,
                )
                .expect("render iosurface")
            {
                EmbeddedFrameOutput::IoSurface {
                    iosurface_id,
                    width,
                    height,
                    scale_factor,
                } => {
                    assert_eq!((width, height), (666, 422));
                    assert!((scale_factor - 2.0).abs() < 1e-4);
                    renderer.mark_iosurface_submitted(iosurface_id, serial);
                    ids.push((iosurface_id, serial));
                }
                other => panic!("expected IoSurface output, got {other:?}"),
            }
        }
        assert_eq!(renderer.iosurface_pool.active_count(), 3);
        assert!(matches!(
            renderer
                .render(
                    (333.0, 211.0),
                    2.0,
                    &theme.tokens,
                    theme.clear_color,
                    &frame
                )
                .expect("4th render"),
            EmbeddedFrameOutput::PoolBusy
        ));

        // Prove StageCompositor imports the rendered IOSurface zero-copy and reads back bright green!
        let mut stage_comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        stage_comp
            .import_gpu_surface(
                &gpu,
                1,
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: ids[0].0,
                    width: 666,
                    height: 422,
                    format: PixelFormat::Bgra8,
                    premultiplied: true,
                },
            )
            .expect("StageCompositor zero-copy IOSurface import must succeed");
        let win = WindowDraw {
            id: WindowId(1),
            transform: Transform3D::from_translation(glam::Vec3::ZERO),
            bounds: Bounds3D::flat(333.0, 211.0),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: 1,
                size_px: (666, 422),
                expect_px: (666, 422),
                premultiplied: true,
                src_rect: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera((333.0, 211.0)),
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = stage_comp
            .try_render_to_rgba_scaled(&gpu, 333, 211, 1.0, &compose)
            .expect("StageCompositor readback");
        let center = ((105 * 333 + 166) * 4) as usize;
        let px = &rgba[center..center + 4];
        assert!(
            px[1] > 180 && px[0] < 60 && px[2] < 120 && px[3] > 250,
            "expected green (#22c55e) pixel imported from IOSurface, got RGBA {px:?}"
        );

        // Releasing slot 0 frees it immediately for reuse; resizing moves still-leased slots to retired.
        renderer.on_gpu_frame_released(ids[0].0, ids[0].1);
        assert!(matches!(
            renderer
                .render((333.0, 211.0), 2.0, &theme.tokens, theme.clear_color, &frame)
                .expect("render after release"),
            EmbeddedFrameOutput::IoSurface { iosurface_id, .. } if iosurface_id == ids[0].0
        ));
        // Resize while slots 1 & 2 are still leased -> moved to retired until released.
        assert!(matches!(
            renderer
                .render(
                    (400.0, 250.0),
                    2.0,
                    &theme.tokens,
                    theme.clear_color,
                    &frame
                )
                .expect("render resized"),
            EmbeddedFrameOutput::IoSurface {
                width: 800,
                height: 500,
                ..
            }
        ));
        assert_eq!(renderer.iosurface_pool.retired_count(), 2);
        renderer.on_gpu_frame_released(ids[1].0, ids[1].1);
        renderer.on_gpu_frame_released(ids[2].0, ids[2].1);
        assert_eq!(renderer.iosurface_pool.retired_count(), 0);
    }
}
