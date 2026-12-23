//! Linux runtime `dlopen` helper & shared refcounted CUDA primary context (`#[cfg(target_os = "linux")]`).
//!
//! Shared across `linux_hw` (probes + [`super::linux_hw::SharedLinuxVideoContext`]), `nvenc_ffi`
//! (NVENC 12.2 encoder), Phase 3 NVDEC (`libnvcuvid.so.1`), and `audio::opus_linux` (`libopus`).
//! Ensures NVENC and NVDEC share ONE process-wide refcounted CUDA primary context (`0 MiB` VRAM
//! when idle or once the last [`CudaCtxLease`] drops).

use std::ffi::{c_int, c_uint, c_void, CStr};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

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

                Ok(Arc::new(Self {
                    _cuda_lib: cuda_lib,
                    cu_init,
                    cu_device_get,
                    cu_primary_retain,
                    cu_primary_release,
                    cu_ctx_push,
                    cu_ctx_pop,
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
