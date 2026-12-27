//! Linux hardware video capability probe, shared primary CUDA context, live NVENC 12.2 encoder,
//! and decoder scaffold (`#[cfg(target_os = "linux")]`, `PLAN.md §4.3`, `I13`).
//!
//! - [`probe_linux_hw_video`] uses `libc::dlopen` / `libc::dlsym` (`+0` Cargo/C deps) to check
//!   runtime presence of `libnvidia-encode.so.1`, `libnvcuvid.so.1`, `libcuda.so.1`, and
//!   `libvulkan.so.1` (`VK_KHR_video_{decode,encode}_{h264,h265}`) with `0 MiB` VRAM allocated.
//! - [`SharedLinuxVideoContext`] enforces the single process-wide shared host context invariant
//!   via [`OnceLock`] and exposes [`SharedLinuxVideoContext::acquire_cuda_primary_ctx`] backed by
//!   [`crate::linux_cuda::CudaPrimaryCtx`] so NVENC and Phase 3 NVDEC never allocate per-window
//!   CUDA contexts (~150–350 MiB each).
//! - [`LinuxHwEncoder`] drives live `dlopen` NVENC 12.2 (`nvenc_ffi::NvencSession`) for H.264 and
//!   HEVC Annex-B encoding. [`LinuxHwDecoder`] remains a scaffold gated out of
//!   [`super::create_media_decoder`] until Phase 3 NVDEC / Vulkan Video decode lands.

use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::linux_cuda::{CudaCtxLease, CudaPrimaryCtx, DynLib};
use super::nvenc_ffi::NvencSession;
use super::{
    CodecId, DecodedSurface, EncodedUnit, MediaDecoder, MediaDecoderConfig, MediaEncoder,
    MediaEncoderConfig, MediaFrameInput,
};

/// Selected Linux hardware video runtime path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxHwBackendKind {
    /// Vulkan Video (`VK_KHR_video_*`) — zero CUDA context overhead.
    VulkanVideo,
    /// Shared host NVENC / NVDEC (`libnvidia-encode.so.1` + `libnvcuvid.so.1` on one primary CUDA context).
    SharedNvencNvdec,
    /// No compatible runtime library / extension available on this host.
    Unavailable,
}

/// Probed Linux hardware video runtime availability (0 VRAM allocated by probe).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinuxHwVideoCaps {
    /// `libnvidia-encode.so.1` loaded and exports `NvEncodeAPICreateInstance`.
    pub nvenc_lib_present: bool,
    /// `libnvcuvid.so.1` loaded and exports `cuvidCreateDecoder` + `cuvidCtxLockCreate`.
    pub nvcuvid_lib_present: bool,
    /// `libcuda.so.1` loaded and exports `cuDevicePrimaryCtxRetain` (shared primary context).
    pub cuda_primary_ctx_present: bool,
    /// `libvulkan.so.1` loaded and exports `vkGetInstanceProcAddr`.
    pub vulkan_loader_present: bool,
    /// Vulkan physical device advertises `VK_KHR_video_decode_h264`.
    pub vk_video_decode_h264: bool,
    /// Vulkan physical device advertises `VK_KHR_video_decode_h265`.
    pub vk_video_decode_h265: bool,
    /// Vulkan physical device advertises `VK_KHR_video_encode_h264`.
    pub vk_video_encode_h264: bool,
    /// Vulkan physical device advertises `VK_KHR_video_encode_h265`.
    pub vk_video_encode_h265: bool,
}

impl LinuxHwVideoCaps {
    /// Preferred zero-bloat backend kind given probed host capabilities.
    #[must_use]
    pub const fn preferred_backend(&self) -> LinuxHwBackendKind {
        if self.vk_video_decode_h265 || self.vk_video_decode_h264 {
            LinuxHwBackendKind::VulkanVideo
        } else if self.nvenc_lib_present
            && self.nvcuvid_lib_present
            && self.cuda_primary_ctx_present
        {
            LinuxHwBackendKind::SharedNvencNvdec
        } else {
            LinuxHwBackendKind::Unavailable
        }
    }

    /// Whether hardware decode is available for `codec`.
    #[must_use]
    pub const fn supports_decode(&self, codec: CodecId) -> bool {
        match codec {
            CodecId::H264AnnexB => {
                self.vk_video_decode_h264
                    || (self.nvcuvid_lib_present && self.cuda_primary_ctx_present)
            }
            CodecId::HevcAnnexB => {
                self.vk_video_decode_h265
                    || (self.nvcuvid_lib_present && self.cuda_primary_ctx_present)
            }
            _ => false,
        }
    }

    /// Whether hardware encode is available for `codec`.
    #[must_use]
    pub const fn supports_encode(&self, codec: CodecId) -> bool {
        match codec {
            CodecId::H264AnnexB => {
                self.vk_video_encode_h264
                    || (self.nvenc_lib_present && self.cuda_primary_ctx_present)
            }
            CodecId::HevcAnnexB => {
                self.vk_video_encode_h265
                    || (self.nvenc_lib_present && self.cuda_primary_ctx_present)
            }
            _ => false,
        }
    }
}

/// Probe Linux NVENC/NVDEC/CUDA and Vulkan Video shared libraries & extensions without creating
/// a CUDA context or allocating VRAM.
#[must_use]
pub fn probe_linux_hw_video() -> LinuxHwVideoCaps {
    let mut caps = LinuxHwVideoCaps::default();

    if let Some(lib) = DynLib::open_scoped(c"libnvidia-encode.so.1") {
        caps.nvenc_lib_present = lib.symbol_opt(c"NvEncodeAPICreateInstance").is_some();
    }
    if let Some(lib) = DynLib::open_scoped(c"libnvcuvid.so.1") {
        caps.nvcuvid_lib_present = lib.symbol_opt(c"cuvidCreateDecoder").is_some()
            && lib.symbol_opt(c"cuvidCtxLockCreate").is_some();
    }
    if let Some(lib) = DynLib::open_scoped(c"libcuda.so.1") {
        caps.cuda_primary_ctx_present = lib.symbol_opt(c"cuInit").is_some()
            && lib.symbol_opt(c"cuDevicePrimaryCtxRetain").is_some()
            && (lib.symbol_opt(c"cuDevicePrimaryCtxRelease_v2").is_some()
                || lib.symbol_opt(c"cuDevicePrimaryCtxRelease").is_some());
    }
    if let Some(lib) = DynLib::open_scoped(c"libvulkan.so.1") {
        if let Some(get_proc) = lib.symbol_opt(c"vkGetInstanceProcAddr") {
            caps.vulkan_loader_present = true;
            probe_vulkan_video_extensions(get_proc, &mut caps);
        }
    }
    caps
}

// Minimal Vulkan C ABI structs for zero-dependency extension enumeration (0 VRAM allocated).
#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
struct VkExtensionProperties {
    extension_name: [c_char; 256],
    spec_version: u32,
}

const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_API_VERSION_1_3: u32 = (1 << 22) | (3 << 12);

fn probe_vulkan_video_extensions(get_proc_raw: *mut c_void, caps: &mut LinuxHwVideoCaps) {
    type PfnGetInstanceProcAddr =
        unsafe extern "C" fn(instance: *mut c_void, p_name: *const c_char) -> *mut c_void;
    type PfnCreateInstance = unsafe extern "C" fn(
        p_create_info: *const VkInstanceCreateInfo,
        p_allocator: *const c_void,
        p_instance: *mut *mut c_void,
    ) -> i32;
    type PfnDestroyInstance =
        unsafe extern "C" fn(instance: *mut c_void, p_allocator: *const c_void);
    type PfnEnumeratePhysicalDevices = unsafe extern "C" fn(
        instance: *mut c_void,
        p_device_count: *mut u32,
        p_physical_devices: *mut *mut c_void,
    ) -> i32;
    type PfnEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
        physical_device: *mut c_void,
        p_layer_name: *const c_char,
        p_property_count: *mut u32,
        p_properties: *mut VkExtensionProperties,
    ) -> i32;

    // SAFETY: `get_proc_raw` was resolved from `libvulkan.so.1` as `vkGetInstanceProcAddr`.
    let get_proc: PfnGetInstanceProcAddr = unsafe { std::mem::transmute(get_proc_raw) };
    // SAFETY: querying global `vkCreateInstance` via `vkGetInstanceProcAddr(NULL, ...)`.
    let create_ptr = unsafe { get_proc(ptr::null_mut(), c"vkCreateInstance".as_ptr()) };
    if create_ptr.is_null() {
        return;
    }
    // SAFETY: `create_ptr` is `vkCreateInstance`.
    let create_instance: PfnCreateInstance = unsafe { std::mem::transmute(create_ptr) };

    let app_info = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: c"glyph-media-probe".as_ptr(),
        application_version: 1,
        p_engine_name: c"glyph".as_ptr(),
        engine_version: 1,
        api_version: VK_API_VERSION_1_3,
    };
    let create_info = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app_info,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };
    let mut instance: *mut c_void = ptr::null_mut();
    // SAFETY: creating temporary extension-free Vulkan instance for physical device query.
    let rc = unsafe { create_instance(&create_info, ptr::null(), &mut instance) };
    if rc != 0 || instance.is_null() {
        return;
    }

    // SAFETY: resolving instance-level functions and always destroying `instance` before return.
    unsafe {
        let destroy_ptr = get_proc(instance, c"vkDestroyInstance".as_ptr());
        let enum_devs_ptr = get_proc(instance, c"vkEnumeratePhysicalDevices".as_ptr());
        let enum_exts_ptr = get_proc(instance, c"vkEnumerateDeviceExtensionProperties".as_ptr());

        if !enum_devs_ptr.is_null() && !enum_exts_ptr.is_null() {
            let enum_devs: PfnEnumeratePhysicalDevices = std::mem::transmute(enum_devs_ptr);
            let enum_exts: PfnEnumerateDeviceExtensionProperties =
                std::mem::transmute(enum_exts_ptr);

            let mut dev_count: u32 = 0;
            if enum_devs(instance, &mut dev_count, ptr::null_mut()) == 0 && dev_count > 0 {
                let mut devs = vec![ptr::null_mut(); dev_count as usize];
                if enum_devs(instance, &mut dev_count, devs.as_mut_ptr()) == 0 {
                    for dev in devs.into_iter().take(dev_count as usize) {
                        let mut ext_count: u32 = 0;
                        if enum_exts(dev, ptr::null(), &mut ext_count, ptr::null_mut()) != 0
                            || ext_count == 0
                        {
                            continue;
                        }
                        let mut exts: Vec<VkExtensionProperties> = (0..ext_count as usize)
                            .map(|_| VkExtensionProperties {
                                extension_name: [0; 256],
                                spec_version: 0,
                            })
                            .collect();
                        if enum_exts(dev, ptr::null(), &mut ext_count, exts.as_mut_ptr()) == 0 {
                            for ext in exts.iter().take(ext_count as usize) {
                                let name = CStr::from_ptr(ext.extension_name.as_ptr());
                                match name.to_bytes() {
                                    b"VK_KHR_video_decode_h264" => caps.vk_video_decode_h264 = true,
                                    b"VK_KHR_video_decode_h265" => caps.vk_video_decode_h265 = true,
                                    b"VK_KHR_video_encode_h264" => caps.vk_video_encode_h264 = true,
                                    b"VK_KHR_video_encode_h265" => caps.vk_video_encode_h265 = true,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }

        if !destroy_ptr.is_null() {
            let destroy_instance: PfnDestroyInstance = std::mem::transmute(destroy_ptr);
            destroy_instance(instance, ptr::null());
        }
    }
}

/// Process-wide single shared Linux hardware video context.
///
/// Enforces the strict single-host-context invariant (`PLAN.md §4.3`): every `LinuxHwEncoder` and
/// `LinuxHwDecoder` holds an `Arc<SharedLinuxVideoContext>` pointing at the ONE global instance
/// (never allocating per-window CUDA contexts!).
pub struct SharedLinuxVideoContext {
    context_id: u64,
    caps: LinuxHwVideoCaps,
    backend: LinuxHwBackendKind,
    active_sessions: AtomicUsize,
}

static SHARED_LINUX_VIDEO_CTX: OnceLock<Arc<SharedLinuxVideoContext>> = OnceLock::new();

impl SharedLinuxVideoContext {
    /// Return the process-wide single shared Linux hardware video context (probing once).
    #[must_use]
    pub fn global() -> Arc<Self> {
        Arc::clone(SHARED_LINUX_VIDEO_CTX.get_or_init(|| {
            let caps = probe_linux_hw_video();
            let backend = caps.preferred_backend();
            Arc::new(Self {
                context_id: 1,
                caps,
                backend,
                active_sessions: AtomicUsize::new(0),
            })
        }))
    }

    /// Construct a test context with synthetic capabilities (never touches global state).
    #[cfg(test)]
    #[must_use]
    pub fn with_caps_for_test(caps: LinuxHwVideoCaps) -> Arc<Self> {
        let backend = caps.preferred_backend();
        Arc::new(Self {
            context_id: 1,
            caps,
            backend,
            active_sessions: AtomicUsize::new(0),
        })
    }

    /// Unique context identity (always `1` for the global singleton, proving single-context sharing).
    #[must_use]
    pub const fn context_id(&self) -> u64 {
        self.context_id
    }

    /// Probed hardware capabilities of this host.
    #[must_use]
    pub const fn caps(&self) -> LinuxHwVideoCaps {
        self.caps
    }

    /// Selected backend (`VulkanVideo`, `SharedNvencNvdec`, or `Unavailable`).
    #[must_use]
    pub const fn backend(&self) -> LinuxHwBackendKind {
        self.backend
    }

    /// Number of currently configured encoder/decoder sessions sharing this single host context.
    #[must_use]
    pub fn active_sessions(&self) -> usize {
        self.active_sessions.load(Ordering::Acquire)
    }

    /// Acquire a refcounted lease on the single shared process-wide CUDA primary context
    /// (`device 0`), shared cleanly across NVENC encoders and Phase 3 NVDEC decoders.
    ///
    /// # Errors
    /// Returns an error if `libcuda.so.1` cannot be loaded or primary context retention fails.
    pub fn acquire_cuda_primary_ctx(&self) -> Result<CudaCtxLease, String> {
        CudaPrimaryCtx::global()?.acquire()
    }
}

/// Linux shared-context hardware video encoder implementing [`MediaEncoder`] via `dlopen` NVENC
/// 12.2 (`libcuda.so.1` + `libnvidia-encode.so.1`) on one refcounted shared primary CUDA context.
pub struct LinuxHwEncoder {
    ctx: Arc<SharedLinuxVideoContext>,
    codec: CodecId,
    configured: bool,
    cfg: Option<MediaEncoderConfig>,
    force_idr: bool,
    nvenc: Option<NvencSession>,
}

impl LinuxHwEncoder {
    /// Create a Linux HW encoder attached to the single shared host context.
    #[must_use]
    pub fn new(codec: CodecId) -> Self {
        Self::with_context(SharedLinuxVideoContext::global(), codec)
    }

    /// Create a Linux HW encoder attached to an explicit shared context.
    #[must_use]
    pub fn with_context(ctx: Arc<SharedLinuxVideoContext>, codec: CodecId) -> Self {
        Self {
            ctx,
            codec,
            configured: false,
            cfg: None,
            force_idr: true,
            nvenc: None,
        }
    }

    /// Shared host context backing this encoder (identical `Arc` across all windows).
    #[must_use]
    pub fn shared_context(&self) -> &Arc<SharedLinuxVideoContext> {
        &self.ctx
    }
}

impl Drop for LinuxHwEncoder {
    fn drop(&mut self) {
        self.nvenc = None;
        if self.configured {
            self.ctx.active_sessions.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl MediaEncoder for LinuxHwEncoder {
    fn codec_id(&self) -> CodecId {
        self.codec
    }

    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String> {
        if !cfg.codec_id.is_hw_bitstream() {
            return Err(format!(
                "LinuxHwEncoder requires H264AnnexB or HevcAnnexB, got {:?}",
                cfg.codec_id
            ));
        }
        if !self.ctx.caps.supports_encode(cfg.codec_id) {
            return Err(format!(
                "Linux HW encode unavailable for {:?} (backend={:?}, vk_h265={}, nvenc={}, cuda_primary={}); fall back to DirtyTiles or CustomFleetCodec",
                cfg.codec_id,
                self.ctx.backend,
                self.ctx.caps.vk_video_encode_h265,
                self.ctx.caps.nvenc_lib_present,
                self.ctx.caps.cuda_primary_ctx_present,
            ));
        }
        // Only open a live NVENC CUDA session when NVENC libraries are actually present on this host
        // (keeps synthetic capability unit tests 100% GPU-free while opening real NVENC when live).
        let need_reopen = self.nvenc.as_ref().is_none_or(|s| {
            s.config().codec_id != cfg.codec_id
                || s.config().width != cfg.width
                || s.config().height != cfg.height
                || s.config().target_fps != cfg.target_fps
        });
        if self.ctx.caps.nvenc_lib_present && self.ctx.caps.cuda_primary_ctx_present {
            if need_reopen {
                // Acquire the new CUDA primary-ctx lease BEFORE dropping the previous NVENC
                // session so refcount stays >= 1 across resize instead of tearing down and
                // recreating the CUDA primary context.
                let lease = self.ctx.acquire_cuda_primary_ctx()?;
                self.nvenc = None;
                self.nvenc = Some(NvencSession::open(lease, cfg.clone())?);
            } else if let Some(sess) = self.nvenc.as_mut() {
                sess.reconfigure_bitrate(cfg.bitrate_kbps)?;
                sess.request_idr();
            }
        }
        if !self.configured {
            self.ctx.active_sessions.fetch_add(1, Ordering::AcqRel);
            self.configured = true;
        }
        self.codec = cfg.codec_id;
        self.cfg = Some(cfg);
        self.force_idr = true;
        Ok(())
    }

    fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        let Some(cfg) = self.cfg.as_mut() else {
            return Err("LinuxHwEncoder not configured".to_owned());
        };
        if bitrate_kbps == 0 {
            return Err("bitrate_kbps must be > 0".to_owned());
        }
        if let Some(sess) = self.nvenc.as_mut() {
            sess.reconfigure_bitrate(bitrate_kbps)?;
        }
        cfg.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.force_idr = true;
        if let Some(sess) = self.nvenc.as_mut() {
            sess.request_idr();
        }
    }

    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        if !self.configured {
            return Err("LinuxHwEncoder not configured".to_owned());
        }
        if let Some(sess) = self.nvenc.as_mut() {
            if self.force_idr {
                sess.request_idr();
                self.force_idr = false;
            }
            return sess.encode(frame);
        }
        Err(format!(
            "LinuxHwEncoder ({:?}, shared_ctx={}, sessions={}) requires NVENC (`libnvidia-encode.so.1` + `libcuda.so.1`) for live bitstream encoding; use DirtyTiles or CustomFleetCodec for software fallback",
            self.ctx.backend,
            self.ctx.context_id,
            self.ctx.active_sessions(),
        ))
    }
}

/// Linux shared-context hardware video decoder scaffold implementing [`MediaDecoder`].
pub struct LinuxHwDecoder {
    ctx: Arc<SharedLinuxVideoContext>,
    codec: CodecId,
    configured: bool,
    cfg: Option<MediaDecoderConfig>,
}

impl LinuxHwDecoder {
    /// Create a Linux HW decoder attached to the single shared host context.
    #[must_use]
    pub fn new(codec: CodecId) -> Self {
        Self::with_context(SharedLinuxVideoContext::global(), codec)
    }

    /// Create a Linux HW decoder attached to an explicit shared context.
    #[must_use]
    pub fn with_context(ctx: Arc<SharedLinuxVideoContext>, codec: CodecId) -> Self {
        Self {
            ctx,
            codec,
            configured: false,
            cfg: None,
        }
    }

    /// Shared host context backing this decoder (identical `Arc` across all windows).
    #[must_use]
    pub fn shared_context(&self) -> &Arc<SharedLinuxVideoContext> {
        &self.ctx
    }
}

impl Drop for LinuxHwDecoder {
    fn drop(&mut self) {
        if self.configured {
            self.ctx.active_sessions.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl MediaDecoder for LinuxHwDecoder {
    fn codec_id(&self) -> CodecId {
        self.codec
    }

    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String> {
        if !cfg.codec_id.is_hw_bitstream() {
            return Err(format!(
                "LinuxHwDecoder requires H264AnnexB or HevcAnnexB, got {:?}",
                cfg.codec_id
            ));
        }
        if !self.ctx.caps.supports_decode(cfg.codec_id) {
            return Err(format!(
                "Linux HW decode unavailable for {:?} (backend={:?}, vk_h265={}, nvcuvid={}, cuda_primary={}); fall back to DirtyTiles or CustomFleetCodec",
                cfg.codec_id,
                self.ctx.backend,
                self.ctx.caps.vk_video_decode_h265,
                self.ctx.caps.nvcuvid_lib_present,
                self.ctx.caps.cuda_primary_ctx_present,
            ));
        }
        if !self.configured {
            self.ctx.active_sessions.fetch_add(1, Ordering::AcqRel);
            self.configured = true;
        }
        self.codec = cfg.codec_id;
        self.cfg = Some(cfg);
        Ok(())
    }

    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
        if !self.configured {
            return Err("LinuxHwDecoder not configured".to_owned());
        }
        if unit.flags.is_config_only() {
            return Ok(None);
        }
        Err(format!(
            "LinuxHwDecoder ({:?}, shared_ctx={}, sessions={}) bitstream decode requires live Vulkan Video decode queue / NVDEC DPB binding; use DirtyTiles or CustomFleetCodec for software fallback",
            self.ctx.backend,
            self.ctx.context_id,
            self.ctx.active_sessions(),
        ))
    }

    fn flush_gop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MediaColorInfo, UnitFlags};

    #[test]
    fn linux_hw_scaffold_shares_context_counts_sessions_and_reports_unimplemented_decode() {
        // Synthetic unit test — does NOT dlopen or call vkCreateInstance in the default suite.
        let empty = SharedLinuxVideoContext::with_caps_for_test(LinuxHwVideoCaps::default());
        assert_eq!(empty.backend(), LinuxHwBackendKind::Unavailable);
        let mut dec = LinuxHwDecoder::with_context(Arc::clone(&empty), CodecId::HevcAnnexB);
        let err = dec
            .configure(MediaDecoderConfig {
                codec_id: CodecId::HevcAnnexB,
                width: 1920,
                height: 1080,
                color_info: MediaColorInfo::Bt709Limited,
            })
            .unwrap_err();
        assert!(
            err.contains("unavailable") && err.contains("fall back"),
            "{err}"
        );

        // Multiple sessions share one context and decrement cleanly on drop.
        let synthetic = SharedLinuxVideoContext::with_caps_for_test(LinuxHwVideoCaps {
            vulkan_loader_present: true,
            vk_video_decode_h265: true,
            vk_video_encode_h265: true,
            ..LinuxHwVideoCaps::default()
        });
        assert_eq!(synthetic.backend(), LinuxHwBackendKind::VulkanVideo);
        {
            let mut enc = LinuxHwEncoder::with_context(Arc::clone(&synthetic), CodecId::HevcAnnexB);
            let mut dec1 =
                LinuxHwDecoder::with_context(Arc::clone(&synthetic), CodecId::HevcAnnexB);
            let mut dec2 =
                LinuxHwDecoder::with_context(Arc::clone(&synthetic), CodecId::HevcAnnexB);
            enc.configure(MediaEncoderConfig {
                codec_id: CodecId::HevcAnnexB,
                ..MediaEncoderConfig::default()
            })
            .expect("enc cfg");
            dec1.configure(MediaDecoderConfig {
                codec_id: CodecId::HevcAnnexB,
                width: 1920,
                height: 1080,
                color_info: MediaColorInfo::Bt709Limited,
            })
            .expect("dec1 cfg");
            dec2.configure(MediaDecoderConfig {
                codec_id: CodecId::HevcAnnexB,
                width: 1280,
                height: 720,
                color_info: MediaColorInfo::Bt709Limited,
            })
            .expect("dec2 cfg");
            assert!(Arc::ptr_eq(dec1.shared_context(), dec2.shared_context()));
            assert_eq!(synthetic.active_sessions(), 3);

            // Scaffold decode returns structured fallback error rather than pretending to decode.
            let dec_err = dec1
                .decode(&EncodedUnit {
                    codec_id: CodecId::HevcAnnexB,
                    gop_id: 1,
                    frame_seq: 1,
                    pts_us: 0,
                    flags: UnitFlags::IDR,
                    payload: vec![0, 0, 0, 1, 0x26, 0x01],
                })
                .unwrap_err();
            assert!(dec_err.contains("software fallback"), "{dec_err}");
        }
        assert_eq!(synthetic.active_sessions(), 0);
    }

    #[test]
    #[ignore = "probes live Vulkan/CUDA dynamic libraries via dlopen/vkCreateInstance"]
    fn linux_hw_live_probe_shares_one_global_context() {
        let ctx_a = SharedLinuxVideoContext::global();
        let ctx_b = SharedLinuxVideoContext::global();
        assert!(
            Arc::ptr_eq(&ctx_a, &ctx_b),
            "all windows must share ONE single host context (never per-window CUDA contexts)"
        );
    }

    #[test]
    #[ignore = "exercises live NVIDIA NVENC 12.2 H.264 and HEVC hardware encoding"]
    fn linux_hw_live_nvenc_encodes_h264_and_hevc_annex_b_with_reconfigure() {
        for codec in [CodecId::H264AnnexB, CodecId::HevcAnnexB] {
            let mut enc = LinuxHwEncoder::new(codec);
            let cfg = MediaEncoderConfig {
                codec_id: codec,
                width: 1280,
                height: 720,
                color_info: MediaColorInfo::Bt709Limited,
                target_fps: 60,
                bitrate_kbps: 8_000,
                max_gop_frames: 120,
            };
            enc.configure(cfg).expect("NVENC configure");

            let mut bgra = vec![0u8; 1280 * 720 * 4];
            for i in 0..8u32 {
                for (px_idx, chunk) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    chunk[0] = ((px_idx + i as usize * 17) & 0xff) as u8;
                    chunk[1] = ((px_idx / 1280 + i as usize * 31) & 0xff) as u8;
                    chunk[2] = 0x40;
                    chunk[3] = 0xff;
                }
                if i == 4 {
                    enc.reconfigure_bitrate(12_000)
                        .expect("dynamic bitrate reconfigure");
                    enc.request_idr();
                }
                let frame = MediaFrameInput::BgraCpu {
                    width: 1280,
                    height: 720,
                    stride: 1280 * 4,
                    pts_us: u64::from(i) * 16_666,
                    data: bgra.clone(),
                };
                let units = enc.encode(&frame).expect("NVENC encode");
                assert_eq!(units.len(), 1);
                let u = &units[0];
                assert_eq!(u.codec_id, codec);
                assert!(u.payload.starts_with(&[0, 0, 0, 1]), "Annex-B start code");
                if i == 0 || i == 4 {
                    assert!(u.flags.is_idr(), "frame {i} must be IDR for {codec:?}");
                }
            }

            // Also verify NV12 input format switch works cleanly on the same session.
            let nv12 = MediaFrameInput::Nv12Cpu {
                width: 1280,
                height: 720,
                y_stride: 1280,
                uv_stride: 1280,
                color_info: MediaColorInfo::Bt709Limited,
                pts_us: 200_000,
                y_plane: vec![128u8; 1280 * 720],
                uv_plane: vec![128u8; 1280 * 360],
            };
            let units = enc.encode(&nv12).expect("NVENC NV12 encode");
            assert_eq!(units.len(), 1);
            assert!(units[0].payload.starts_with(&[0, 0, 0, 1]));
        }
    }

    #[test]
    #[ignore = "verifies live NVENC Spatial AQ + Intra-Refresh smooths periodic refreshes while preserving forced IDR"]
    fn linux_hw_live_nvenc_intra_refresh_preserves_forced_idr_and_avoids_periodic_idr_spikes() {
        let mut enc = LinuxHwEncoder::new(CodecId::HevcAnnexB);
        enc.configure(MediaEncoderConfig {
            codec_id: CodecId::HevcAnnexB,
            width: 1280,
            height: 720,
            color_info: MediaColorInfo::Bt709Limited,
            target_fps: 60,
            bitrate_kbps: 8_000,
            max_gop_frames: 60,
        })
        .expect("HEVC NVENC configure");

        let mut bgra = vec![0u8; 1280 * 720 * 4];
        let mut idr0_len = 0usize;
        let mut max_periodic_p_len = 0usize;
        let mut saw_periodic_idr = false;
        let mut forced_idr_ok = false;

        for i in 0..95u32 {
            for (px_idx, chunk) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = px_idx % 1280;
                let y = px_idx / 1280;
                chunk[0] = ((x + i as usize * 5) & 0xff) as u8;
                chunk[1] = ((y + i as usize * 3) & 0xff) as u8;
                chunk[2] = (((x ^ y) + i as usize * 7) & 0xff) as u8;
                chunk[3] = 0xff;
            }
            if i == 90 {
                enc.request_idr();
            }
            let frame = MediaFrameInput::BgraCpu {
                width: 1280,
                height: 720,
                stride: 1280 * 4,
                pts_us: u64::from(i) * 16_666,
                data: bgra.clone(),
            };
            let units = enc.encode(&frame).expect("NVENC encode");
            assert_eq!(units.len(), 1);
            let u = &units[0];
            assert!(u.payload.starts_with(&[0, 0, 0, 1]));
            if i == 0 {
                assert!(u.flags.is_idr(), "frame 0 must be IDR");
                idr0_len = u.payload.len();
            } else if i == 90 {
                assert!(
                    u.flags.is_idr(),
                    "explicit request_idr() must still emit a real IDR with intra-refresh enabled"
                );
                let params =
                    crate::vt_common::extract_parameter_sets(CodecId::HevcAnnexB, &u.payload);
                assert!(
                    params.len() >= 3,
                    "forced HEVC IDR must repeat VPS/SPS/PPS (got {} param sets)",
                    params.len()
                );
                forced_idr_ok = true;
            } else {
                if u.flags.is_idr() {
                    saw_periodic_idr = true;
                }
                max_periodic_p_len = max_periodic_p_len.max(u.payload.len());
            }
        }
        assert!(idr0_len > 0 && forced_idr_ok);
        assert!(
            !saw_periodic_idr,
            "periodic intra-refresh must not emit periodic IDR bursts during normal streaming"
        );
        assert!(
            max_periodic_p_len > 0,
            "expected non-empty intra-refresh P-frames"
        );
    }
}
