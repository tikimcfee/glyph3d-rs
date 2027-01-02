//! Linux runtime `dlopen` helper, shared refcounted CUDA primary context, and headless NVIDIA
//! EGL + CUDA DMA-BUF interop (`#[cfg(target_os = "linux")]`).
//!
//! Shared across `linux_hw` (probes + [`super::linux_hw::SharedLinuxVideoContext`]), `nvenc_ffi`
//! (NVENC 12.2 encoder + zero-copy DMA-BUF import), Phase 3 NVDEC (`libnvcuvid.so.1`), and
//! `audio::opus_linux` (`libopus`).
//! Ensures NVENC and NVDEC share ONE process-wide refcounted CUDA primary context (`0 MiB` VRAM
//! when idle or once the last [`CudaCtxLease`] drops) and ONE refcounted headless NVIDIA
//! `EGL_PLATFORM_DEVICE_EXT` display (`0 MiB` VRAM on modifier queries).

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use super::nvenc_abi::{NV_ENC_BUFFER_FORMAT_ABGR, NV_ENC_BUFFER_FORMAT_ARGB};

/// DRM fourcc `ARGB8888` (`[B, G, R, A]` on little-endian; PipeWire `VideoFormat::BGRA`).
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// DRM fourcc `XRGB8888` (`[B, G, R, x]` on little-endian; PipeWire `VideoFormat::BGRx`).
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
/// DRM fourcc `ABGR8888` (`[R, G, B, A]` on little-endian; PipeWire `VideoFormat::RGBA`).
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
/// DRM fourcc `XBGR8888` (`[R, G, B, x]` on little-endian; PipeWire `VideoFormat::RGBx`).
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// Invalid/unspecified DRM format modifier (`DRM_FORMAT_MOD_INVALID`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Clamped pixel damage rectangle extracted from PipeWire `SPA_META_VideoDamage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Zero-copy Linux DMA-BUF video frame passed from PipeWire capture straight to NVENC.
///
/// Holds a dup'd `FD_CLOEXEC` [`OwnedFd`] inside an [`Arc`] so the underlying kernel `dma_buf`
/// stays alive across PipeWire buffer recycling and `session.rs`'s `last_frame` PLI cache, and
/// closes cleanly on drop with zero descriptor leaks.
#[derive(Clone, Debug)]
pub struct LinuxDmaBufFrame {
    pub width: u16,
    pub height: u16,
    /// DRM fourcc (`DRM_FORMAT_ARGB8888`, `XRGB8888`, `ABGR8888`, or `XBGR8888`).
    pub drm_fourcc: u32,
    /// DRM format modifier (`0` = linear, `0x03...` = NVIDIA block-linear tiled,
    /// `DRM_FORMAT_MOD_INVALID` = implicit/unspecified).
    pub drm_modifier: u64,
    pub offset: u32,
    pub stride: u32,
    pub pts_us: u64,
    /// Kernel `fstat(fd).st_dev` identifying the DMA-BUF mount for cache keying.
    pub dev_id: u64,
    /// Kernel `fstat(fd).st_ino` uniquely identifying the underlying `dma_buf` across `dup()`.
    pub inode: u64,
    /// Refcounted `FD_CLOEXEC` DMA-BUF descriptor.
    pub fd: Arc<OwnedFd>,
    /// Clamped damage rectangles from `SPA_META_VideoDamage` (empty when absent or full-frame).
    pub damage_rects: Vec<DamageRect>,
    /// Optional buffer-release token dropped once the last frame carrying it is discarded or
    /// replaced (e.g. to emit Wayland `BufferDone`). Never cloned into NVENC's fd LRU cache.
    pub on_release: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl PartialEq for LinuxDmaBufFrame {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.drm_fourcc == other.drm_fourcc
            && self.drm_modifier == other.drm_modifier
            && self.offset == other.offset
            && self.stride == other.stride
            && self.pts_us == other.pts_us
            && self.dev_id == other.dev_id
            && self.inode == other.inode
            && self.damage_rects == other.damage_rects
    }
}

impl Eq for LinuxDmaBufFrame {}

/// Map a PipeWire/DRM fourcc to the `(egl_import_fourcc, nvenc_buffer_format)` pair accepted by
/// NVIDIA's CUDA-EGL interop and NVENC 12.2.
///
/// NVIDIA `cuGraphicsEGLRegisterImage` rejects opaque `XRGB8888`/`XBGR8888` EGLImages directly
/// while accepting `ARGB8888`/`ABGR8888` with identical 32-bit in-memory byte layout (`[B,G,R,x]`
/// / `[R,G,B,x]`), and NVENC ignores the alpha channel when encoding 4:2:0 YUV.
#[must_use]
pub const fn map_dmabuf_fourcc_for_nvenc(drm_fourcc: u32) -> Option<(u32, u32)> {
    match drm_fourcc {
        DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => {
            Some((DRM_FORMAT_ARGB8888, NV_ENC_BUFFER_FORMAT_ARGB))
        }
        DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => {
            Some((DRM_FORMAT_ABGR8888, NV_ENC_BUFFER_FORMAT_ABGR))
        }
        _ => None,
    }
}

/// Wrapper around a Linux `dlopen` shared library handle.
///
/// Supports both RAII handles (closed via `dlclose` on drop for capability probes) and
/// process-lifetime leaked handles (for `OnceLock` runtimes like CUDA, NVENC, and `libopus`).
pub(crate) struct DynLib {
    handle: *mut c_void,
    close_on_drop: bool,
}

// SAFETY: `dlopen` handles are process-global and only passed to `dlsym` / `dlclose`.
unsafe impl Send for DynLib {}
// SAFETY: `dlsym` is thread-safe on Linux glibc/musl.
unsafe impl Sync for DynLib {}

impl DynLib {
    /// Open `soname` (`RTLD_LAZY | RTLD_LOCAL`), closing the handle on drop (ideal for probes).
    pub(crate) fn open_scoped(soname: &CStr) -> Option<Self> {
        // SAFETY: `soname` is a valid NUL-terminated C string.
        let handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        (!handle.is_null()).then_some(Self {
            handle,
            close_on_drop: true,
        })
    }

    /// Open `soname` for the lifetime of the process (never calls `dlclose`).
    pub(crate) fn open_persistent(soname: &CStr, flags: c_int) -> Result<Self, String> {
        // SAFETY: `soname` is a valid NUL-terminated C string.
        let handle = unsafe { libc::dlopen(soname.as_ptr(), flags) };
        if handle.is_null() {
            return Err(format!("dlopen({}) failed", soname.to_string_lossy()));
        }
        Ok(Self {
            handle,
            close_on_drop: false,
        })
    }

    /// Open the first available library from `candidates` for the lifetime of the process.
    pub(crate) fn open_first_persistent(
        candidates: &[&CStr],
        flags: c_int,
    ) -> Result<Self, String> {
        for cand in candidates {
            if let Ok(lib) = Self::open_persistent(cand, flags) {
                return Ok(lib);
            }
        }
        let names: Vec<_> = candidates
            .iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect();
        Err(format!("failed to dlopen any of [{}]", names.join(", ")))
    }

    /// Resolve an optional symbol pointer from this library.
    pub(crate) fn symbol_opt(&self, name: &CStr) -> Option<*mut c_void> {
        // SAFETY: `self.handle` is a live `dlopen` handle and `name` is NUL-terminated.
        let sym = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        (!sym.is_null()).then_some(sym)
    }

    /// Resolve a required symbol pointer from this library.
    pub(crate) fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        self.symbol_opt(name)
            .ok_or_else(|| format!("dlsym({}) failed", name.to_string_lossy()))
    }
}

impl Drop for DynLib {
    fn drop(&mut self) {
        if self.close_on_drop && !self.handle.is_null() {
            // SAFETY: closing our owned scoped `dlopen` handle once.
            unsafe { libc::dlclose(self.handle) };
        }
    }
}

type PfnCuInit = unsafe extern "C" fn(c_uint) -> c_int;
type PfnCuDeviceGet = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type PfnCuPrimaryRetain = unsafe extern "C" fn(*mut *mut c_void, c_int) -> c_int;
type PfnCuPrimaryRelease = unsafe extern "C" fn(c_int) -> c_int;
type PfnCuCtxPush = unsafe extern "C" fn(*mut c_void) -> c_int;
type PfnCuCtxPop = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type PfnCuGraphicsEglRegisterImage =
    unsafe extern "C" fn(*mut *mut c_void, *mut c_void, c_uint) -> c_int;
type PfnCuGraphicsGetMappedEglFrame =
    unsafe extern "C" fn(*mut CuEglFrame, *mut c_void, c_uint, c_uint) -> c_int;
type PfnCuGraphicsUnregisterResource = unsafe extern "C" fn(*mut c_void) -> c_int;
type PfnCuMemcpy2D = unsafe extern "C" fn(*const CudaMemcpy2D) -> c_int;

/// `CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY` from `cuda.h`.
const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: c_uint = 1;
/// `CU_EGL_FRAME_TYPE_ARRAY` from `cudaEGL.h`.
pub(crate) const CU_EGL_FRAME_TYPE_ARRAY: u32 = 0;
/// `CU_EGL_FRAME_TYPE_PITCH` from `cudaEGL.h`.
pub(crate) const CU_EGL_FRAME_TYPE_PITCH: u32 = 1;
/// `CU_MEMORYTYPE_HOST`, `DEVICE`, `ARRAY` from `cuda.h`.
const CU_MEMORYTYPE_HOST: u32 = 1;
const CU_MEMORYTYPE_DEVICE: u32 = 2;
const CU_MEMORYTYPE_ARRAY: u32 = 3;

/// Exact C ABI layout of `CUeglFrame` (`sizeof = 64` bytes, verified against CUDA 13.5 `cudaEGL.h`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CuEglFrame {
    pub(crate) planes: [*mut c_void; 3],
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) pitch: u32,
    pub(crate) plane_count: u32,
    pub(crate) num_channels: u32,
    pub(crate) frame_type: u32,
    pub(crate) egl_color_format: u32,
    pub(crate) cu_format: u32,
}

/// Exact C ABI layout of `CUDA_MEMCPY2D` (`sizeof = 128` bytes, verified against CUDA 13.5 `cuda.h`).
#[repr(C)]
struct CudaMemcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    _pad0: u32,
    src_host: *const c_void,
    src_device: usize,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    _pad1: u32,
    dst_host: *mut c_void,
    dst_device: usize,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

struct CudaEglFns {
    register_image: PfnCuGraphicsEglRegisterImage,
    get_mapped_frame: PfnCuGraphicsGetMappedEglFrame,
    unregister: PfnCuGraphicsUnregisterResource,
    memcpy_2d: PfnCuMemcpy2D,
}

struct PrimaryCtxState {
    dev: c_int,
    ctx: *mut c_void,
    refcount: usize,
}

// SAFETY: CUDA primary context pointer is accessed strictly under `Mutex` and bound per-call via
// `cuCtxPushCurrent_v2` / `cuCtxPopCurrent_v2`.
unsafe impl Send for PrimaryCtxState {}

/// Process-wide refcounted CUDA primary context (`libcuda.so.1`, device 0) shared by Linux
/// hardware video encoders (NVENC) and decoders (NVDEC).
pub struct CudaPrimaryCtx {
    _cuda_lib: DynLib,
    cu_init: PfnCuInit,
    cu_device_get: PfnCuDeviceGet,
    cu_primary_retain: PfnCuPrimaryRetain,
    cu_primary_release: PfnCuPrimaryRelease,
    cu_ctx_push: PfnCuCtxPush,
    cu_ctx_pop: PfnCuCtxPop,
    egl_fns: Option<CudaEglFns>,
    state: Mutex<PrimaryCtxState>,
}

static GLOBAL_CUDA_PRIMARY_CTX: OnceLock<Result<Arc<CudaPrimaryCtx>, String>> = OnceLock::new();

impl CudaPrimaryCtx {
    /// Load `libcuda.so.1` once and return the single process-wide shared [`CudaPrimaryCtx`].
    ///
    /// Does NOT initialize CUDA or allocate VRAM until [`Self::acquire`] is called.
    ///
    /// # Errors
    /// Returns an error if `libcuda.so.1` or required primary-context symbols are missing.
    pub fn global() -> Result<Arc<Self>, String> {
        GLOBAL_CUDA_PRIMARY_CTX
            .get_or_init(|| {
                let cuda_lib =
                    DynLib::open_persistent(c"libcuda.so.1", libc::RTLD_LAZY | libc::RTLD_LOCAL)?;

                // SAFETY: resolved symbols match the NVIDIA CUDA driver API C signatures.
                let (
                    cu_init,
                    cu_device_get,
                    cu_primary_retain,
                    cu_primary_release,
                    cu_ctx_push,
                    cu_ctx_pop,
                ) = unsafe {
                    (
                        std::mem::transmute::<*mut c_void, PfnCuInit>(cuda_lib.symbol(c"cuInit")?),
                        std::mem::transmute::<*mut c_void, PfnCuDeviceGet>(
                            cuda_lib.symbol(c"cuDeviceGet")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnCuPrimaryRetain>(
                            cuda_lib.symbol(c"cuDevicePrimaryCtxRetain")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnCuPrimaryRelease>(
                            cuda_lib
                                .symbol(c"cuDevicePrimaryCtxRelease_v2")
                                .or_else(|_| cuda_lib.symbol(c"cuDevicePrimaryCtxRelease"))?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnCuCtxPush>(
                            cuda_lib.symbol(c"cuCtxPushCurrent_v2")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnCuCtxPop>(
                            cuda_lib.symbol(c"cuCtxPopCurrent_v2")?,
                        ),
                    )
                };

                let egl_fns = (|| {
                    let reg = cuda_lib.symbol_opt(c"cuGraphicsEGLRegisterImage")?;
                    let get = cuda_lib.symbol_opt(c"cuGraphicsResourceGetMappedEglFrame")?;
                    let unreg = cuda_lib.symbol_opt(c"cuGraphicsUnregisterResource")?;
                    let cp2d = cuda_lib
                        .symbol_opt(c"cuMemcpy2D_v2")
                        .or_else(|| cuda_lib.symbol_opt(c"cuMemcpy2D"))?;
                    // SAFETY: symbols match NVIDIA CUDA Driver API signatures from `cudaEGL.h`/`cuda.h`.
                    Some(unsafe {
                        CudaEglFns {
                            register_image: std::mem::transmute::<
                                *mut c_void,
                                PfnCuGraphicsEglRegisterImage,
                            >(reg),
                            get_mapped_frame: std::mem::transmute::<
                                *mut c_void,
                                PfnCuGraphicsGetMappedEglFrame,
                            >(get),
                            unregister: std::mem::transmute::<
                                *mut c_void,
                                PfnCuGraphicsUnregisterResource,
                            >(unreg),
                            memcpy_2d: std::mem::transmute::<*mut c_void, PfnCuMemcpy2D>(cp2d),
                        }
                    })
                })();

                Ok(Arc::new(Self {
                    _cuda_lib: cuda_lib,
                    cu_init,
                    cu_device_get,
                    cu_primary_retain,
                    cu_primary_release,
                    cu_ctx_push,
                    cu_ctx_pop,
                    egl_fns,
                    state: Mutex::new(PrimaryCtxState {
                        dev: 0,
                        ctx: ptr::null_mut(),
                        refcount: 0,
                    }),
                }))
            })
            .clone()
    }

    /// Acquire a refcounted lease on device 0's shared CUDA primary context.
    ///
    /// Retains the CUDA primary context on the `0 -> 1` transition and releases it when the last
    /// [`CudaCtxLease`] drops (`1 -> 0`).
    ///
    /// # Errors
    /// Returns an error if `cuInit`, `cuDeviceGet`, or `cuDevicePrimaryCtxRetain` fails.
    pub fn acquire(self: &Arc<Self>) -> Result<CudaCtxLease, String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.refcount == 0 {
            // SAFETY: initializing CUDA driver and retaining device 0's shared primary context.
            unsafe {
                let rc = (self.cu_init)(0);
                if rc != 0 {
                    return Err(format!("cuInit(0) failed with CUDA error {rc}"));
                }
                let mut dev: c_int = 0;
                let rc = (self.cu_device_get)(&mut dev, 0);
                if rc != 0 {
                    return Err(format!("cuDeviceGet(0) failed with CUDA error {rc}"));
                }
                let mut ctx: *mut c_void = ptr::null_mut();
                let rc = (self.cu_primary_retain)(&mut ctx, dev);
                if rc != 0 || ctx.is_null() {
                    return Err(format!(
                        "cuDevicePrimaryCtxRetain failed with CUDA error {rc}"
                    ));
                }
                st.dev = dev;
                st.ctx = ctx;
            }
        }
        st.refcount += 1;
        let ctx = st.ctx;
        drop(st);
        Ok(CudaCtxLease {
            primary: Arc::clone(self),
            ctx,
        })
    }

    /// Number of currently active [`CudaCtxLease`] holders.
    #[must_use]
    pub fn refcount(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refcount
    }
}

/// Refcounted lease keeping device 0's shared CUDA primary context alive.
pub struct CudaCtxLease {
    primary: Arc<CudaPrimaryCtx>,
    ctx: *mut c_void,
}

// SAFETY: `ctx` is the shared CUDA primary context pushed/popped around each thread call.
unsafe impl Send for CudaCtxLease {}

impl CudaCtxLease {
    /// Raw `CUcontext` pointer valid for the lifetime of this lease.
    #[must_use]
    pub const fn raw_ctx(&self) -> *mut c_void {
        self.ctx
    }

    /// Shared parent [`CudaPrimaryCtx`] backing this lease.
    #[must_use]
    pub(crate) fn primary(&self) -> &Arc<CudaPrimaryCtx> {
        &self.primary
    }

    /// Push this CUDA primary context onto the calling thread until the returned [`CudaPushGuard`]
    /// drops.
    ///
    /// # Errors
    /// Returns an error if `cuCtxPushCurrent_v2` fails.
    pub fn push(&self) -> Result<CudaPushGuard, String> {
        // SAFETY: `self.ctx` is retained for the lifetime of `self`.
        let rc = unsafe { (self.primary.cu_ctx_push)(self.ctx) };
        if rc != 0 {
            return Err(format!("cuCtxPushCurrent_v2 failed with CUDA error {rc}"));
        }
        Ok(CudaPushGuard {
            primary: Arc::clone(&self.primary),
            _not_send: std::marker::PhantomData,
        })
    }
}

impl Drop for CudaCtxLease {
    fn drop(&mut self) {
        let mut st = self.primary.state.lock().unwrap_or_else(|e| e.into_inner());
        st.refcount = st.refcount.saturating_sub(1);
        if st.refcount == 0 && !st.ctx.is_null() {
            let dev = st.dev;
            st.ctx = ptr::null_mut();
            // SAFETY: matches our `cuDevicePrimaryCtxRetain` call on `0 -> 1`.
            unsafe {
                let _ = (self.primary.cu_primary_release)(dev);
            }
        }
    }
}

/// RAII guard popping the CUDA context pushed by [`CudaCtxLease::push`] on drop.
///
/// Deliberately `!Send` because `cuCtxPopCurrent_v2` pops from the calling thread's CUDA stack.
pub struct CudaPushGuard {
    primary: Arc<CudaPrimaryCtx>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for CudaPushGuard {
    fn drop(&mut self) {
        let mut popped: *mut c_void = ptr::null_mut();
        // SAFETY: matches `cuCtxPushCurrent_v2` on the same thread.
        unsafe {
            let _ = (self.primary.cu_ctx_pop)(&mut popped);
        }
    }
}

// ============================================================================
// Headless NVIDIA EGL (`EGL_PLATFORM_DEVICE_EXT`) + CUDA-EGL DMA-BUF interop
// ============================================================================

const EGL_NONE: i32 = 0x3038;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_PLATFORM_DEVICE_EXT: u32 = 0x313F;
const EGL_CUDA_DEVICE_NV: i32 = 0x323A;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;

type PfnEglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type PfnEglInitialize = unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> u32;
type PfnEglTerminate = unsafe extern "C" fn(*mut c_void) -> u32;
type PfnEglGetError = unsafe extern "C" fn() -> i32;
type PfnEglQueryDevicesExt = unsafe extern "C" fn(i32, *mut *mut c_void, *mut i32) -> u32;
type PfnEglQueryDeviceAttribExt = unsafe extern "C" fn(*mut c_void, i32, *mut isize) -> u32;
type PfnEglGetPlatformDisplayExt =
    unsafe extern "C" fn(u32, *mut c_void, *const isize) -> *mut c_void;
type PfnEglCreateImageKhr =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type PfnEglDestroyImageKhr = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type PfnEglQueryDmaBufModifiersExt =
    unsafe extern "C" fn(*mut c_void, i32, i32, *mut u64, *mut u32, *mut i32) -> u32;

struct EglDisplayState {
    display: *mut c_void,
    refcount: usize,
}

// SAFETY: `EGLDisplay` is guarded by `Mutex` for init/terminate refcounting and thread-safe for
// `eglCreateImageKHR` / `eglDestroyImageKHR` / `eglQueryDmaBufModifiersEXT` per EGL 1.5 spec.
unsafe impl Send for EglDisplayState {}

/// Process-wide refcounted headless NVIDIA `EGL_PLATFORM_DEVICE_EXT` display bound strictly to
/// CUDA device `0` (`EGL_CUDA_DEVICE_NV == 0`), avoiding AMD/Intel/Mesa iGPUs on hybrid hosts.
pub(crate) struct EglDeviceCtx {
    _egl_lib: DynLib,
    egl_initialize: PfnEglInitialize,
    egl_terminate: PfnEglTerminate,
    egl_get_error: PfnEglGetError,
    egl_query_devices: PfnEglQueryDevicesExt,
    egl_query_device_attrib: PfnEglQueryDeviceAttribExt,
    egl_get_platform_display: PfnEglGetPlatformDisplayExt,
    egl_create_image: PfnEglCreateImageKhr,
    egl_destroy_image: PfnEglDestroyImageKhr,
    egl_query_dmabuf_modifiers: Option<PfnEglQueryDmaBufModifiersExt>,
    state: Mutex<EglDisplayState>,
}

static GLOBAL_EGL_DEVICE_CTX: OnceLock<Result<Arc<EglDeviceCtx>, String>> = OnceLock::new();

impl EglDeviceCtx {
    pub(crate) fn global() -> Result<Arc<Self>, String> {
        GLOBAL_EGL_DEVICE_CTX
            .get_or_init(|| {
                let egl_lib =
                    DynLib::open_persistent(c"libEGL.so.1", libc::RTLD_LAZY | libc::RTLD_LOCAL)?;
                // SAFETY: resolved symbols match EGL 1.5 + EXT/KHR C signatures.
                let (egl_get_proc, egl_initialize, egl_terminate, egl_get_error) = unsafe {
                    (
                        std::mem::transmute::<*mut c_void, PfnEglGetProcAddress>(
                            egl_lib.symbol(c"eglGetProcAddress")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnEglInitialize>(
                            egl_lib.symbol(c"eglInitialize")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnEglTerminate>(
                            egl_lib.symbol(c"eglTerminate")?,
                        ),
                        std::mem::transmute::<*mut c_void, PfnEglGetError>(
                            egl_lib.symbol(c"eglGetError")?,
                        ),
                    )
                };
                let get_ext = |name: &CStr| -> Result<*mut c_void, String> {
                    // SAFETY: `name` is a valid NUL-terminated C string.
                    let p = unsafe { egl_get_proc(name.as_ptr()) };
                    if p.is_null() {
                        Err(format!(
                            "eglGetProcAddress({}) returned NULL",
                            name.to_string_lossy()
                        ))
                    } else {
                        Ok(p)
                    }
                };
                // SAFETY: extension pointers match `eglext.h` signatures.
                let (
                    egl_query_devices,
                    egl_query_device_attrib,
                    egl_get_platform_display,
                    egl_create_image,
                    egl_destroy_image,
                    egl_query_dmabuf_modifiers,
                ) = unsafe {
                    (
                        std::mem::transmute::<*mut c_void, PfnEglQueryDevicesExt>(get_ext(
                            c"eglQueryDevicesEXT",
                        )?),
                        std::mem::transmute::<*mut c_void, PfnEglQueryDeviceAttribExt>(get_ext(
                            c"eglQueryDeviceAttribEXT",
                        )?),
                        std::mem::transmute::<*mut c_void, PfnEglGetPlatformDisplayExt>(get_ext(
                            c"eglGetPlatformDisplayEXT",
                        )?),
                        std::mem::transmute::<*mut c_void, PfnEglCreateImageKhr>(get_ext(
                            c"eglCreateImageKHR",
                        )?),
                        std::mem::transmute::<*mut c_void, PfnEglDestroyImageKhr>(get_ext(
                            c"eglDestroyImageKHR",
                        )?),
                        get_ext(c"eglQueryDmaBufModifiersEXT").ok().map(|p| {
                            std::mem::transmute::<*mut c_void, PfnEglQueryDmaBufModifiersExt>(p)
                        }),
                    )
                };

                Ok(Arc::new(Self {
                    _egl_lib: egl_lib,
                    egl_initialize,
                    egl_terminate,
                    egl_get_error,
                    egl_query_devices,
                    egl_query_device_attrib,
                    egl_get_platform_display,
                    egl_create_image,
                    egl_destroy_image,
                    egl_query_dmabuf_modifiers,
                    state: Mutex::new(EglDisplayState {
                        display: ptr::null_mut(),
                        refcount: 0,
                    }),
                }))
            })
            .clone()
    }

    pub(crate) fn acquire(self: &Arc<Self>) -> Result<EglDisplayLease, String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.refcount == 0 {
            let mut devs = [ptr::null_mut::<c_void>(); 16];
            let mut num_devs: i32 = 0;
            // SAFETY: querying up to 16 EGL devices into stack array.
            let ok = unsafe { (self.egl_query_devices)(16, devs.as_mut_ptr(), &mut num_devs) };
            if ok == 0 || num_devs <= 0 {
                return Err("eglQueryDevicesEXT returned no EGL devices".to_owned());
            }
            let mut nv_dev = ptr::null_mut();
            for &dev in devs.iter().take((num_devs as usize).min(devs.len())) {
                let mut cuda_idx: isize = -1;
                // SAFETY: querying `EGL_CUDA_DEVICE_NV` attribute on valid `EGLDeviceEXT`.
                let has_cuda = unsafe {
                    (self.egl_query_device_attrib)(dev, EGL_CUDA_DEVICE_NV, &mut cuda_idx)
                };
                if has_cuda != 0 && cuda_idx == 0 {
                    nv_dev = dev;
                    break;
                }
            }
            if nv_dev.is_null() {
                return Err("no NVIDIA EGL device matching EGL_CUDA_DEVICE_NV == 0".to_owned());
            }
            // SAFETY: obtaining headless platform display for NVIDIA EGL device 0.
            let dpy = unsafe {
                (self.egl_get_platform_display)(EGL_PLATFORM_DEVICE_EXT, nv_dev, ptr::null())
            };
            if dpy.is_null() {
                return Err(
                    "eglGetPlatformDisplayEXT(EGL_PLATFORM_DEVICE_EXT) returned NULL".to_owned(),
                );
            }
            let (mut maj, mut min) = (0i32, 0i32);
            // SAFETY: initializing headless EGL display once on `0 -> 1` refcount transition.
            if unsafe { (self.egl_initialize)(dpy, &mut maj, &mut min) } == 0 {
                // SAFETY: querying thread-local EGL error code after failed `eglInitialize`.
                let err = unsafe { (self.egl_get_error)() };
                return Err(format!("eglInitialize failed with EGL error 0x{err:x}"));
            }
            st.display = dpy;
        }
        st.refcount += 1;
        let display = st.display;
        drop(st);
        Ok(EglDisplayLease {
            ctx: Arc::clone(self),
            display,
        })
    }
}

/// Refcounted lease keeping the headless NVIDIA `EGLDisplay` initialized across multi-monitor
/// sessions and terminating it cleanly when the last lease drops (`1 -> 0`).
pub(crate) struct EglDisplayLease {
    ctx: Arc<EglDeviceCtx>,
    display: *mut c_void,
}

// SAFETY: `EGLDisplay` is thread-safe for image creation/destruction; refcount drop is mutex-locked.
unsafe impl Send for EglDisplayLease {}

impl EglDisplayLease {
    /// Query all supported DRM format modifiers for `drm_fourcc` on NVIDIA CUDA device 0.
    pub(crate) fn query_modifiers(&self, drm_fourcc: u32) -> Vec<u64> {
        let Some(query_fn) = self.ctx.egl_query_dmabuf_modifiers else {
            return Vec::new();
        };
        let mut count: i32 = 0;
        // SAFETY: querying modifier count with NULL output buffers.
        let ok = unsafe {
            query_fn(
                self.display,
                drm_fourcc as i32,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
            )
        };
        if ok == 0 || count <= 0 {
            return Vec::new();
        }
        let n = (count as usize).min(128);
        let mut mods = vec![0u64; n];
        let mut ext_only = vec![0u32; n];
        let mut out_count: i32 = 0;
        // SAFETY: `mods` and `ext_only` have capacity `n`.
        let ok = unsafe {
            query_fn(
                self.display,
                drm_fourcc as i32,
                n as i32,
                mods.as_mut_ptr(),
                ext_only.as_mut_ptr(),
                &mut out_count,
            )
        };
        if ok == 0 || out_count <= 0 {
            return Vec::new();
        }
        mods.truncate((out_count as usize).min(n));
        mods.retain(|&m| m != DRM_FORMAT_MOD_INVALID);
        mods
    }
}

impl Drop for EglDisplayLease {
    fn drop(&mut self) {
        let mut st = self.ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        st.refcount = st.refcount.saturating_sub(1);
        if st.refcount == 0 && !st.display.is_null() {
            let dpy = st.display;
            st.display = ptr::null_mut();
            // SAFETY: matches `eglInitialize` on `0 -> 1` transition.
            unsafe {
                let _ = (self.ctx.egl_terminate)(dpy);
            }
        }
    }
}

/// Query all DMA-BUF DRM modifiers supported by NVIDIA's headless EGL device (`0 MiB` VRAM).
///
/// Returns an empty `Vec` if `libEGL.so.1`, `EGL_NV_device_cuda`, or
/// `EGL_EXT_image_dma_buf_import_modifiers` is unavailable (so PipeWire falls back cleanly to
/// `MemFd`/`MemPtr`).
#[must_use]
pub fn query_dmabuf_egl_modifiers(drm_fourcc: u32) -> Vec<u64> {
    let Ok(ctx) = EglDeviceCtx::global() else {
        return Vec::new();
    };
    let Ok(lease) = ctx.acquire() else {
        return Vec::new();
    };
    lease.query_modifiers(drm_fourcc)
}

/// Active lease count on the process-wide headless NVIDIA `EGLDisplay` (must drop back to `0`
/// once all encoders/importers are dropped).
#[must_use]
pub fn egl_display_refcount() -> usize {
    let Some(Ok(ctx)) = GLOBAL_EGL_DEVICE_CTX.get() else {
        return 0;
    };
    ctx.state.lock().unwrap_or_else(|e| e.into_inner()).refcount
}

/// Build the `EGL_LINUX_DMA_BUF_EXT` attribute list for a single-plane 32-bit RGB/BGRA DMA-BUF.
#[must_use]
pub(crate) fn build_egl_dmabuf_attrs(
    width: u16,
    height: u16,
    egl_fourcc: u32,
    fd: i32,
    offset: u32,
    stride: u32,
    modifier: u64,
) -> ([i32; 19], usize) {
    let mut attrs = [EGL_NONE; 19];
    let mut k = 0usize;
    let mut push = |key: i32, val: i32| {
        attrs[k] = key;
        attrs[k + 1] = val;
        k += 2;
    };
    push(EGL_WIDTH, i32::from(width));
    push(EGL_HEIGHT, i32::from(height));
    push(EGL_LINUX_DRM_FOURCC_EXT, egl_fourcc as i32);
    push(EGL_DMA_BUF_PLANE0_FD_EXT, fd);
    push(EGL_DMA_BUF_PLANE0_OFFSET_EXT, offset as i32);
    push(EGL_DMA_BUF_PLANE0_PITCH_EXT, stride as i32);
    if modifier != DRM_FORMAT_MOD_INVALID {
        push(
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            (modifier & 0xffff_ffff) as i32,
        );
        push(EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (modifier >> 32) as i32);
    }
    attrs[k] = EGL_NONE;
    (attrs, k + 1)
}

/// RAII zero-copy GPU import of a single-plane Linux DMA-BUF into headless NVIDIA EGL + CUDA.
///
/// Teardown strictly unregisters the CUDA graphics resource BEFORE destroying the `EGLImageKHR`
/// BEFORE releasing `EglDisplayLease`, guaranteeing zero GPU/EGL handle leaks on eviction or drop.
pub(crate) struct CudaEglDmabufImport {
    egl_lease: EglDisplayLease,
    cuda_primary: Arc<CudaPrimaryCtx>,
    egl_image: *mut c_void,
    cu_resource: *mut c_void,
    pub(crate) frame: CuEglFrame,
    pub(crate) nvenc_fmt: u32,
}

// SAFETY: `egl_image` and `cu_resource` are owned exclusively by `CudaEglDmabufImport` and only
// accessed/dropped with the CUDA primary context pushed on the owning thread.
unsafe impl Send for CudaEglDmabufImport {}

impl CudaEglDmabufImport {
    /// Import `dmabuf` into the currently pushed CUDA primary context (`cuda_lease` MUST be pushed
    /// on the calling thread!).
    pub(crate) fn import_in_pushed_ctx(
        cuda_lease: &CudaCtxLease,
        dmabuf: &LinuxDmaBufFrame,
    ) -> Result<Self, String> {
        if dmabuf.offset > i32::MAX as u32 || dmabuf.stride > i32::MAX as u32 {
            return Err(format!(
                "DMA-BUF offset/stride exceeds EGLint range: offset={}, stride={}",
                dmabuf.offset, dmabuf.stride
            ));
        }
        let Some((egl_fourcc, nvenc_fmt)) = map_dmabuf_fourcc_for_nvenc(dmabuf.drm_fourcc) else {
            return Err(format!(
                "unsupported DMA-BUF DRM fourcc 0x{:08x} for CUDA-EGL/NVENC",
                dmabuf.drm_fourcc
            ));
        };
        let cuda_primary = Arc::clone(cuda_lease.primary());
        let Some(ref egl_fns) = cuda_primary.egl_fns else {
            return Err("libcuda.so.1 missing CUDA-EGL interop symbols".to_owned());
        };
        let egl_lease = EglDeviceCtx::global()?.acquire()?;

        let (attrs, _) = build_egl_dmabuf_attrs(
            dmabuf.width,
            dmabuf.height,
            egl_fourcc,
            dmabuf.fd.as_raw_fd(),
            dmabuf.offset,
            dmabuf.stride,
            dmabuf.drm_modifier,
        );
        // SAFETY: `egl_lease.display` is initialized and `attrs` is `EGL_NONE`-terminated.
        let egl_image = unsafe {
            (egl_lease.ctx.egl_create_image)(
                egl_lease.display,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        if egl_image.is_null() {
            // SAFETY: querying thread-local EGL error code after failed `eglCreateImageKHR`.
            let err = unsafe { (egl_lease.ctx.egl_get_error)() };
            return Err(format!(
                "eglCreateImageKHR(DMA_BUF {}x{} fourcc=0x{:08x} mod=0x{:016x}) failed: EGL 0x{err:x}",
                dmabuf.width, dmabuf.height, egl_fourcc, dmabuf.drm_modifier
            ));
        }

        let mut cu_resource: *mut c_void = ptr::null_mut();
        // SAFETY: caller holds pushed CUDA primary context; registering `egl_image` read-only.
        let rc = unsafe {
            (egl_fns.register_image)(
                &mut cu_resource,
                egl_image,
                CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
            )
        };
        if rc != 0 || cu_resource.is_null() {
            // SAFETY: destroy `egl_image` immediately on registration error so nothing leaks.
            unsafe {
                let _ = (egl_lease.ctx.egl_destroy_image)(egl_lease.display, egl_image);
            }
            return Err(format!(
                "cuGraphicsEGLRegisterImage failed with CUDA error {rc}"
            ));
        }

        let mut frame = CuEglFrame {
            planes: [ptr::null_mut(); 3],
            width: 0,
            height: 0,
            depth: 0,
            pitch: 0,
            plane_count: 0,
            num_channels: 0,
            frame_type: 0,
            egl_color_format: 0,
            cu_format: 0,
        };
        // SAFETY: querying mapped `CUeglFrame` descriptor for our registered resource.
        let rc = unsafe { (egl_fns.get_mapped_frame)(&mut frame, cu_resource, 0, 0) };
        if rc != 0 || frame.planes[0].is_null() {
            // SAFETY: clean up both CUDA registration and EGLImage on error.
            unsafe {
                let _ = (egl_fns.unregister)(cu_resource);
                let _ = (egl_lease.ctx.egl_destroy_image)(egl_lease.display, egl_image);
            }
            return Err(format!(
                "cuGraphicsResourceGetMappedEglFrame failed with CUDA error {rc}"
            ));
        }

        Ok(Self {
            egl_lease,
            cuda_primary,
            egl_image,
            cu_resource,
            frame,
            nvenc_fmt,
        })
    }

    /// Tear down CUDA registration and `EGLImageKHR` while caller holds the pushed CUDA context.
    pub(crate) fn destroy_in_pushed_ctx(&mut self) {
        if !self.cu_resource.is_null() {
            if let Some(ref egl_fns) = self.cuda_primary.egl_fns {
                // SAFETY: caller holds pushed CUDA primary context; matches `cuGraphicsEGLRegisterImage`.
                unsafe {
                    let _ = (egl_fns.unregister)(self.cu_resource);
                }
            }
            self.cu_resource = ptr::null_mut();
        }
        if !self.egl_image.is_null() {
            // SAFETY: matches `eglCreateImageKHR` on our live `egl_lease.display`.
            unsafe {
                let _ =
                    (self.egl_lease.ctx.egl_destroy_image)(self.egl_lease.display, self.egl_image);
            }
            self.egl_image = ptr::null_mut();
        }
    }
}

impl Drop for CudaEglDmabufImport {
    fn drop(&mut self) {
        if !self.cu_resource.is_null() || !self.egl_image.is_null() {
            // Fallback guard if dropped outside an already-pushed CUDA context.
            if let Ok(lease) = self.cuda_primary.acquire() {
                let _push = lease.push();
                self.destroy_in_pushed_ctx();
            } else if !self.egl_image.is_null() {
                // SAFETY: best-effort EGLImage destroy even if CUDA context acquisition fails.
                unsafe {
                    let _ = (self.egl_lease.ctx.egl_destroy_image)(
                        self.egl_lease.display,
                        self.egl_image,
                    );
                }
                self.egl_image = ptr::null_mut();
            }
        }
    }
}

/// Copy a Linux DMA-BUF frame from GPU memory to tightly packed CPU 32-bit pixels (preserving the
/// DMA-BUF's native BGRA/RGBA channel order) via headless EGL + CUDA `cuMemcpy2D_v2`.
///
/// Used ONLY by software fallbacks (`RawBgraCodec` / `CustomFleetCodec`) and one-shot snapshots
/// (`g3d-desk shot`); hardware NVENC never calls this function.
///
/// # Errors
/// Returns an error if EGL/CUDA import or `cuMemcpy2D_v2` fails.
pub fn readback_dmabuf_to_packed_32bpp(dmabuf: &LinuxDmaBufFrame) -> Result<Vec<u8>, String> {
    let w = usize::from(dmabuf.width);
    let h = usize::from(dmabuf.height);
    if w == 0 || h == 0 {
        return Err(format!("empty DMA-BUF frame {w}x{h}"));
    }
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| "DMA-BUF width overflow".to_owned())?;
    let total = row_bytes
        .checked_mul(h)
        .ok_or_else(|| "DMA-BUF size overflow".to_owned())?;

    let cuda_lease = CudaPrimaryCtx::global()?.acquire()?;
    let _push = cuda_lease.push()?;
    let mut imported = CudaEglDmabufImport::import_in_pushed_ctx(&cuda_lease, dmabuf)?;
    let Some(ref egl_fns) = cuda_lease.primary().egl_fns else {
        imported.destroy_in_pushed_ctx();
        return Err("libcuda.so.1 missing cuMemcpy2D_v2".to_owned());
    };

    let mut out = vec![0u8; total];
    let mut cp = CudaMemcpy2D {
        src_x_in_bytes: 0,
        src_y: 0,
        src_memory_type: if imported.frame.frame_type == CU_EGL_FRAME_TYPE_ARRAY {
            CU_MEMORYTYPE_ARRAY
        } else {
            CU_MEMORYTYPE_DEVICE
        },
        _pad0: 0,
        src_host: ptr::null(),
        src_device: if imported.frame.frame_type == CU_EGL_FRAME_TYPE_PITCH {
            imported.frame.planes[0] as usize
        } else {
            0
        },
        src_array: if imported.frame.frame_type == CU_EGL_FRAME_TYPE_ARRAY {
            imported.frame.planes[0]
        } else {
            ptr::null_mut()
        },
        src_pitch: if imported.frame.frame_type == CU_EGL_FRAME_TYPE_PITCH {
            imported.frame.pitch as usize
        } else {
            0
        },
        dst_x_in_bytes: 0,
        dst_y: 0,
        dst_memory_type: CU_MEMORYTYPE_HOST,
        _pad1: 0,
        dst_host: out.as_mut_ptr().cast(),
        dst_device: 0,
        dst_array: ptr::null_mut(),
        dst_pitch: row_bytes,
        width_in_bytes: row_bytes,
        height: h,
    };
    // SAFETY: `out` has `row_bytes * h` writable bytes and `imported` holds the live GPU surface.
    let rc = unsafe { (egl_fns.memcpy_2d)(&raw mut cp) };
    imported.destroy_in_pushed_ctx();
    if rc != 0 {
        return Err(format!("cuMemcpy2D_v2 DMA-BUF readback failed: CUDA {rc}"));
    }
    Ok(out)
}

/// Read back a Linux DMA-BUF frame into tightly packed opaque BGRA (`[B, G, R, A]`) bytes.
///
/// # Errors
/// Returns an error if DMA-BUF import or GPU->CPU copy fails.
pub fn readback_dmabuf_to_bgra(dmabuf: &LinuxDmaBufFrame) -> Result<Vec<u8>, String> {
    let mut pixels = readback_dmabuf_to_packed_32bpp(dmabuf)?;
    if matches!(dmabuf.drm_fourcc, DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888) {
        crate::swap_rb_in_place(&mut pixels);
    }
    if matches!(dmabuf.drm_fourcc, DRM_FORMAT_XRGB8888 | DRM_FORMAT_XBGR8888) {
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    Ok(pixels)
}

/// Read back a Linux DMA-BUF frame into tightly packed opaque RGBA (`[R, G, B, 255]`) bytes for
/// one-shot snapshots (`g3d-desk shot`).
///
/// # Errors
/// Returns an error if DMA-BUF import or GPU->CPU copy fails.
pub fn readback_dmabuf_to_rgba(dmabuf: &LinuxDmaBufFrame) -> Result<(u32, u32, Vec<u8>), String> {
    let mut pixels = readback_dmabuf_to_packed_32bpp(dmabuf)?;
    if matches!(dmabuf.drm_fourcc, DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888) {
        crate::swap_rb_in_place(&mut pixels);
    }
    for px in pixels.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Ok((u32::from(dmabuf.width), u32::from(dmabuf.height), pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cu_egl_frame_and_memcpy2d_sizes_match_cuda_abi() {
        assert_eq!(std::mem::size_of::<CuEglFrame>(), 64);
        assert_eq!(std::mem::size_of::<CudaMemcpy2D>(), 128);
    }

    #[test]
    fn dmabuf_fourcc_mapping_rewrites_opaque_xrgb_and_xbgr_for_cuda_egl() {
        assert_eq!(
            map_dmabuf_fourcc_for_nvenc(DRM_FORMAT_ARGB8888),
            Some((DRM_FORMAT_ARGB8888, NV_ENC_BUFFER_FORMAT_ARGB))
        );
        assert_eq!(
            map_dmabuf_fourcc_for_nvenc(DRM_FORMAT_XRGB8888),
            Some((DRM_FORMAT_ARGB8888, NV_ENC_BUFFER_FORMAT_ARGB))
        );
        assert_eq!(
            map_dmabuf_fourcc_for_nvenc(DRM_FORMAT_ABGR8888),
            Some((DRM_FORMAT_ABGR8888, NV_ENC_BUFFER_FORMAT_ABGR))
        );
        assert_eq!(
            map_dmabuf_fourcc_for_nvenc(DRM_FORMAT_XBGR8888),
            Some((DRM_FORMAT_ABGR8888, NV_ENC_BUFFER_FORMAT_ABGR))
        );
        assert_eq!(map_dmabuf_fourcc_for_nvenc(0x1234_5678), None);
    }

    #[test]
    fn egl_dmabuf_attrs_include_or_omit_modifier_cleanly() {
        let (with_mod, len_with) = build_egl_dmabuf_attrs(
            1920,
            1080,
            DRM_FORMAT_ARGB8888,
            42,
            0,
            7680,
            0x0300_0000_00e0_8014,
        );
        assert_eq!(len_with, 17);
        assert_eq!(with_mod[12], EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT);
        assert_eq!(with_mod[13], 0x00e0_8014_u32 as i32);
        assert_eq!(with_mod[14], EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT);
        assert_eq!(with_mod[15], 0x0300_0000_u32 as i32);
        assert_eq!(with_mod[16], EGL_NONE);

        let (no_mod, len_no) = build_egl_dmabuf_attrs(
            1920,
            1080,
            DRM_FORMAT_ARGB8888,
            42,
            0,
            7680,
            DRM_FORMAT_MOD_INVALID,
        );
        assert_eq!(len_no, 13);
        assert_eq!(no_mod[12], EGL_NONE);
    }
}
