//! Zero-SDK runtime `dlopen` NVIDIA NVENC 12.2 hardware video encoder (`#[cfg(target_os = "linux")]`).
//!
//! Loads `libcuda.so.1` and `libnvidia-encode.so.1` dynamically at runtime with `+0` Cargo or
//! CUDA/NVENC build-time dependencies. Struct sizes and field offsets are verified directly
//! against NVIDIA Video Codec SDK 12.2 (`nvEncodeAPI.h`) on x86_64 Linux:
//! - Ultra-low-latency tuning (`NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`), `frameIntervalP = 1`
//!   (zero B-frames), single-frame VBV CBR, single slice, infinite GOP, `repeatSPSPPS = 1`.
//! - Direct `NV_ENC_BUFFER_FORMAT_ARGB` (LE `[B, G, R, A]`) and `NV_ENC_BUFFER_FORMAT_NV12`
//!   input upload (zero CPU RGB->YUV conversion).
//! - Refcounted primary CUDA context (`cuDevicePrimaryCtxRetain` / `cuDevicePrimaryCtxRelease`)
//!   wrapped in per-call `cuCtxPushCurrent_v2` / `cuCtxPopCurrent_v2` so encoders are `Send`
//!   and release all VRAM (`0 MiB`) when the last active session closes.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use super::{CodecId, EncodedUnit, MediaEncoderConfig, MediaFrameInput, UnitFlags};

// ---------------------------------------------------------------------------
// NVENC 12.2 ABI version constants & GUIDs (x86_64 Linux verified against nvEncodeAPI.h)
// ---------------------------------------------------------------------------

const NVENCAPI_MAJOR_VERSION: u32 = 12;
const NVENCAPI_MINOR_VERSION: u32 = 2;
const NVENCAPI_VERSION_12_2: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
const fn nvenc_struct_ver(ver: u32, hi_bit: bool) -> u32 {
    NVENCAPI_VERSION_12_2 | (ver << 16) | (0x7 << 28) | if hi_bit { 1 << 31 } else { 0 }
}

const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvenc_struct_ver(2, false);
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvenc_struct_ver(1, false);
const NV_ENC_PRESET_CONFIG_VER: u32 = nvenc_struct_ver(5, true);
const NV_ENC_CONFIG_VER: u32 = nvenc_struct_ver(9, true);
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nvenc_struct_ver(7, true);
const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = nvenc_struct_ver(2, true);
const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = nvenc_struct_ver(2, false);
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvenc_struct_ver(1, false);
const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = nvenc_struct_ver(1, false);
const NV_ENC_PIC_PARAMS_VER: u32 = nvenc_struct_ver(7, true);
const NV_ENC_LOCK_BITSTREAM_VER: u32 = nvenc_struct_ver(2, true);

const NV_ENC_SUCCESS: i32 = 0;
const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
const NV_ENC_PARAMS_RC_CBR: u32 = 0x2;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
const NV_ENC_PIC_TYPE_I: u32 = 0x02;
const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
const NVENC_INFINITE_GOPLENGTH: u32 = 0xffff_ffff;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const NV_ENC_CODEC_H264_GUID: Guid = Guid {
    data1: 0x6bc8_2762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};

const NV_ENC_CODEC_HEVC_GUID: Guid = Guid {
    data1: 0x790c_dc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};

/// `NV_ENC_PRESET_P2_GUID`: ultra-low-latency speed with clean desktop text.
const NV_ENC_PRESET_P2_GUID: Guid = Guid {
    data1: 0xf581_cfb8,
    data2: 0x88d6,
    data3: 0x4381,
    data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};

// Exact byte sizes & offsets verified by C compiler probe against nvEncodeAPI.h 12.2 on x86_64.
const SZ_FN_LIST: usize = 2552;
const OFF_FN_INITIALIZE_ENCODER: usize = 96;
const OFF_FN_CREATE_INPUT_BUFFER: usize = 104;
const OFF_FN_DESTROY_INPUT_BUFFER: usize = 112;
const OFF_FN_CREATE_BITSTREAM_BUFFER: usize = 120;
const OFF_FN_DESTROY_BITSTREAM_BUFFER: usize = 128;
const OFF_FN_ENCODE_PICTURE: usize = 136;
const OFF_FN_LOCK_BITSTREAM: usize = 144;
const OFF_FN_UNLOCK_BITSTREAM: usize = 152;
const OFF_FN_LOCK_INPUT_BUFFER: usize = 160;
const OFF_FN_UNLOCK_INPUT_BUFFER: usize = 168;
const OFF_FN_DESTROY_ENCODER: usize = 224;
const OFF_FN_OPEN_ENCODE_SESSION_EX: usize = 240;
const OFF_FN_RECONFIGURE_ENCODER: usize = 264;
const OFF_FN_GET_LAST_ERROR_STRING: usize = 304;
const OFF_FN_GET_ENCODE_PRESET_CONFIG_EX: usize = 320;

const SZ_OPEN_SESSION_EX: usize = 1552;
const OFF_OPEN_DEVICE_TYPE: usize = 4;
const OFF_OPEN_DEVICE: usize = 8;
const OFF_OPEN_API_VERSION: usize = 24;

const SZ_PRESET_CONFIG: usize = 5128;
const OFF_PRESET_CFG: usize = 8;

const SZ_ENC_CONFIG: usize = 3584;
const OFF_CFG_GOP_LENGTH: usize = 20;
const OFF_CFG_FRAME_INTERVAL_P: usize = 24;
const OFF_CFG_RC_PARAMS: usize = 40;
const OFF_RC_MODE: usize = 4;
const OFF_RC_AVG_BITRATE: usize = 20;
const OFF_RC_MAX_BITRATE: usize = 24;
const OFF_RC_VBV_BUF_SIZE: usize = 28;
const OFF_RC_VBV_INIT_DELAY: usize = 32;
const OFF_CFG_CODEC_CONFIG: usize = 168;
const OFF_H264_FLAGS0: usize = 0;
const MASK_H264_REPEAT_SPSPPS: u32 = 0x0000_1000;
const OFF_H264_IDR_PERIOD: usize = 8;
const OFF_H264_SLICE_MODE: usize = 64;
const OFF_H264_SLICE_MODE_DATA: usize = 68;
const OFF_HEVC_FLAGS4: usize = 16;
const MASK_HEVC_REPEAT_SPSPPS: u32 = 0x0000_0080;
const OFF_HEVC_IDR_PERIOD: usize = 20;
const OFF_HEVC_SLICE_MODE: usize = 52;
const OFF_HEVC_SLICE_MODE_DATA: usize = 56;

const SZ_INIT_PARAMS: usize = 1800;
const OFF_INIT_ENCODE_GUID: usize = 4;
const OFF_INIT_PRESET_GUID: usize = 20;
const OFF_INIT_WIDTH: usize = 36;
const OFF_INIT_HEIGHT: usize = 40;
const OFF_INIT_DAR_WIDTH: usize = 44;
const OFF_INIT_DAR_HEIGHT: usize = 48;
const OFF_INIT_FPS_NUM: usize = 52;
const OFF_INIT_FPS_DEN: usize = 56;
const OFF_INIT_ENABLE_PTD: usize = 64;
const OFF_INIT_ENCODE_CONFIG: usize = 88;
const OFF_INIT_MAX_WIDTH: usize = 96;
const OFF_INIT_MAX_HEIGHT: usize = 100;
const OFF_INIT_TUNING_INFO: usize = 136;

const SZ_RECONF_PARAMS: usize = 1816;
const OFF_RECONF_INIT_PARAMS: usize = 8;
const OFF_RECONF_FLAGS: usize = 1808;
const MASK_RECONF_RESET_ENCODER: u32 = 0x0000_0001;
const MASK_RECONF_FORCE_IDR: u32 = 0x0000_0002;

const SZ_CREATE_INPUT_BUF: usize = 776;
const OFF_CIN_WIDTH: usize = 4;
const OFF_CIN_HEIGHT: usize = 8;
const OFF_CIN_FMT: usize = 16;
const OFF_CIN_HANDLE: usize = 24;

const SZ_CREATE_BS_BUF: usize = 776;
const OFF_CBS_HANDLE: usize = 16;

const SZ_LOCK_INPUT_BUF: usize = 1544;
const OFF_LIN_HANDLE: usize = 8;
const OFF_LIN_DATA_PTR: usize = 16;
const OFF_LIN_PITCH: usize = 24;

const SZ_PIC_PARAMS: usize = 3360;
const OFF_PIC_WIDTH: usize = 4;
const OFF_PIC_HEIGHT: usize = 8;
const OFF_PIC_PITCH: usize = 12;
const OFF_PIC_FLAGS: usize = 16;
const OFF_PIC_FRAME_IDX: usize = 20;
const OFF_PIC_TIMESTAMP: usize = 24;
const OFF_PIC_DURATION: usize = 32;
const OFF_PIC_INPUT_BUF: usize = 40;
const OFF_PIC_OUTPUT_BS: usize = 48;
const OFF_PIC_BUF_FMT: usize = 64;
const OFF_PIC_STRUCT: usize = 68;

const SZ_LOCK_BS: usize = 1544;
const OFF_LBS_HANDLE: usize = 8;
const OFF_LBS_SIZE: usize = 36;
const OFF_LBS_DATA_PTR: usize = 56;
const OFF_LBS_PIC_TYPE: usize = 64;

/// 8-byte-aligned raw ABI struct buffer with bounds-checked typed offset accessors.
#[repr(C, align(8))]
#[derive(Clone)]
struct AlignedBuf<const N: usize>([u8; N]);

impl<const N: usize> AlignedBuf<N> {
    fn zeroed() -> Self {
        Self([0u8; N])
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }

    fn write_u32(&mut self, off: usize, val: u32) {
        self.0[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn or_u32(&mut self, off: usize, mask: u32) {
        let cur = self.read_u32(off);
        self.write_u32(off, cur | mask);
    }

    fn write_u64(&mut self, off: usize, val: u64) {
        self.0[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn write_ptr(&mut self, off: usize, ptr_val: *mut c_void) {
        self.write_u64(off, ptr_val as usize as u64);
    }

    fn write_guid(&mut self, off: usize, g: Guid) {
        self.0[off..off + 4].copy_from_slice(&g.data1.to_le_bytes());
        self.0[off + 4..off + 6].copy_from_slice(&g.data2.to_le_bytes());
        self.0[off + 6..off + 8].copy_from_slice(&g.data3.to_le_bytes());
        self.0[off + 8..off + 16].copy_from_slice(&g.data4);
    }

    fn read_u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes"))
    }

    fn read_ptr(&self, off: usize) -> *mut c_void {
        let raw = u64::from_le_bytes(self.0[off..off + 8].try_into().expect("8 bytes"));
        raw as usize as *mut c_void
    }
}

// ---------------------------------------------------------------------------
// Dynamic libraries & shared refcounted CUDA primary context
// ---------------------------------------------------------------------------

struct RawDynLib(*mut c_void);

// SAFETY: `dlopen` handles are process-global and only passed to `dlsym`/`dlclose`.
unsafe impl Send for RawDynLib {}
// SAFETY: `dlsym` is thread-safe on Linux glibc/musl.
unsafe impl Sync for RawDynLib {}

impl RawDynLib {
    fn open(soname: &CStr) -> Result<Self, String> {
        // SAFETY: `soname` is a valid NUL-terminated C string.
        let handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!("dlopen({}) failed", soname.to_string_lossy()));
        }
        Ok(Self(handle))
    }

    fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        // SAFETY: `self.0` is a live `dlopen` handle and `name` is NUL-terminated.
        let p = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        if p.is_null() {
            return Err(format!("dlsym({}) failed", name.to_string_lossy()));
        }
        Ok(p)
    }
}

type PfnCuInit = unsafe extern "C" fn(c_uint) -> c_int;
type PfnCuDeviceGet = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type PfnCuPrimaryRetain = unsafe extern "C" fn(*mut *mut c_void, c_int) -> c_int;
type PfnCuPrimaryRelease = unsafe extern "C" fn(c_int) -> c_int;
type PfnCuCtxPush = unsafe extern "C" fn(*mut c_void) -> c_int;
type PfnCuCtxPop = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type PfnCreateInstance = unsafe extern "C" fn(*mut c_void) -> i32;

type PfnOpenSessionEx = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type PfnGetPresetCfgEx = unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> i32;
type PfnInitEncoder = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnReconfEncoder = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnCreateInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnLockInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnlockInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnCreateBsBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyBsBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnEncodePicture = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnLockBs = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnlockBs = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyEncoder = unsafe extern "C" fn(*mut c_void) -> i32;
type PfnGetLastErrorStr = unsafe extern "C" fn(*mut c_void) -> *const c_char;

struct NvencRuntime {
    _cuda_lib: RawDynLib,
    _nvenc_lib: RawDynLib,
    cu_init: PfnCuInit,
    cu_device_get: PfnCuDeviceGet,
    cu_primary_retain: PfnCuPrimaryRetain,
    cu_primary_release: PfnCuPrimaryRelease,
    cu_ctx_push: PfnCuCtxPush,
    cu_ctx_pop: PfnCuCtxPop,
    open_session_ex: PfnOpenSessionEx,
    get_preset_cfg_ex: PfnGetPresetCfgEx,
    init_encoder: PfnInitEncoder,
    reconf_encoder: PfnReconfEncoder,
    create_input_buf: PfnCreateInputBuf,
    destroy_input_buf: PfnDestroyInputBuf,
    lock_input_buf: PfnLockInputBuf,
    unlock_input_buf: PfnUnlockInputBuf,
    create_bs_buf: PfnCreateBsBuf,
    destroy_bs_buf: PfnDestroyBsBuf,
    encode_picture: PfnEncodePicture,
    lock_bs: PfnLockBs,
    unlock_bs: PfnUnlockBs,
    destroy_encoder: PfnDestroyEncoder,
    get_last_error_str: PfnGetLastErrorStr,
    primary_ctx: Mutex<PrimaryCtxState>,
}

struct PrimaryCtxState {
    dev: c_int,
    ctx: *mut c_void,
    refcount: usize,
}

// SAFETY: CUDA primary context pointer is only accessed under `Mutex` and bound per-call via
// `cuCtxPushCurrent_v2` / `cuCtxPopCurrent_v2`.
unsafe impl Send for PrimaryCtxState {}

static NVENC_RUNTIME: OnceLock<Result<Arc<NvencRuntime>, String>> = OnceLock::new();

fn load_runtime() -> Result<Arc<NvencRuntime>, String> {
    NVENC_RUNTIME
        .get_or_init(|| {
            let cuda_lib = RawDynLib::open(c"libcuda.so.1")?;
            let nvenc_lib = RawDynLib::open(c"libnvidia-encode.so.1")?;

            // SAFETY: resolved symbols match NVIDIA CUDA driver API signatures.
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

            let create_inst_raw = nvenc_lib.symbol(c"NvEncodeAPICreateInstance")?;
            // SAFETY: `NvEncodeAPICreateInstance` writes function pointers into an aligned
            // `NV_ENCODE_API_FUNCTION_LIST` buffer initialized with `NV_ENCODE_API_FUNCTION_LIST_VER`.
            let create_inst: PfnCreateInstance = unsafe { std::mem::transmute(create_inst_raw) };
            let mut fn_list = AlignedBuf::<SZ_FN_LIST>::zeroed();
            fn_list.write_u32(0, NV_ENCODE_API_FUNCTION_LIST_VER);
            // SAFETY: `fn_list` is 8-byte aligned and sized identically to NVENC 12.2 C struct.
            let st = unsafe { create_inst(fn_list.as_mut_ptr()) };
            if st != NV_ENC_SUCCESS {
                return Err(format!("NvEncodeAPICreateInstance failed with status {st}"));
            }

            let read_fn = |off: usize, name: &str| -> Result<*mut c_void, String> {
                let p = fn_list.read_ptr(off);
                if p.is_null() {
                    return Err(format!("NVENC function list missing {name}"));
                }
                Ok(p)
            };

            // SAFETY: function pointers read at C-verified offsets of `NV_ENCODE_API_FUNCTION_LIST`.
            let rt =
                unsafe {
                    NvencRuntime {
                        _cuda_lib: cuda_lib,
                        _nvenc_lib: nvenc_lib,
                        cu_init,
                        cu_device_get,
                        cu_primary_retain,
                        cu_primary_release,
                        cu_ctx_push,
                        cu_ctx_pop,
                        open_session_ex: std::mem::transmute::<*mut c_void, PfnOpenSessionEx>(
                            read_fn(OFF_FN_OPEN_ENCODE_SESSION_EX, "nvEncOpenEncodeSessionEx")?,
                        ),
                        get_preset_cfg_ex: std::mem::transmute::<*mut c_void, PfnGetPresetCfgEx>(
                            read_fn(
                                OFF_FN_GET_ENCODE_PRESET_CONFIG_EX,
                                "nvEncGetEncodePresetConfigEx",
                            )?,
                        ),
                        init_encoder: std::mem::transmute::<*mut c_void, PfnInitEncoder>(read_fn(
                            OFF_FN_INITIALIZE_ENCODER,
                            "nvEncInitializeEncoder",
                        )?),
                        reconf_encoder: std::mem::transmute::<*mut c_void, PfnReconfEncoder>(
                            read_fn(OFF_FN_RECONFIGURE_ENCODER, "nvEncReconfigureEncoder")?,
                        ),
                        create_input_buf: std::mem::transmute::<*mut c_void, PfnCreateInputBuf>(
                            read_fn(OFF_FN_CREATE_INPUT_BUFFER, "nvEncCreateInputBuffer")?,
                        ),
                        destroy_input_buf: std::mem::transmute::<*mut c_void, PfnDestroyInputBuf>(
                            read_fn(OFF_FN_DESTROY_INPUT_BUFFER, "nvEncDestroyInputBuffer")?,
                        ),
                        lock_input_buf: std::mem::transmute::<*mut c_void, PfnLockInputBuf>(
                            read_fn(OFF_FN_LOCK_INPUT_BUFFER, "nvEncLockInputBuffer")?,
                        ),
                        unlock_input_buf: std::mem::transmute::<*mut c_void, PfnUnlockInputBuf>(
                            read_fn(OFF_FN_UNLOCK_INPUT_BUFFER, "nvEncUnlockInputBuffer")?,
                        ),
                        create_bs_buf: std::mem::transmute::<*mut c_void, PfnCreateBsBuf>(read_fn(
                            OFF_FN_CREATE_BITSTREAM_BUFFER,
                            "nvEncCreateBitstreamBuffer",
                        )?),
                        destroy_bs_buf: std::mem::transmute::<*mut c_void, PfnDestroyBsBuf>(
                            read_fn(
                                OFF_FN_DESTROY_BITSTREAM_BUFFER,
                                "nvEncDestroyBitstreamBuffer",
                            )?,
                        ),
                        encode_picture: std::mem::transmute::<*mut c_void, PfnEncodePicture>(
                            read_fn(OFF_FN_ENCODE_PICTURE, "nvEncEncodePicture")?,
                        ),
                        lock_bs: std::mem::transmute::<*mut c_void, PfnLockBs>(read_fn(
                            OFF_FN_LOCK_BITSTREAM,
                            "nvEncLockBitstream",
                        )?),
                        unlock_bs: std::mem::transmute::<*mut c_void, PfnUnlockBs>(read_fn(
                            OFF_FN_UNLOCK_BITSTREAM,
                            "nvEncUnlockBitstream",
                        )?),
                        destroy_encoder: std::mem::transmute::<*mut c_void, PfnDestroyEncoder>(
                            read_fn(OFF_FN_DESTROY_ENCODER, "nvEncDestroyEncoder")?,
                        ),
                        get_last_error_str: std::mem::transmute::<*mut c_void, PfnGetLastErrorStr>(
                            read_fn(OFF_FN_GET_LAST_ERROR_STRING, "nvEncGetLastErrorString")?,
                        ),
                        primary_ctx: Mutex::new(PrimaryCtxState {
                            dev: 0,
                            ctx: ptr::null_mut(),
                            refcount: 0,
                        }),
                    }
                };
            Ok(Arc::new(rt))
        })
        .clone()
}

struct CudaCtxLease {
    rt: Arc<NvencRuntime>,
    ctx: *mut c_void,
}

// SAFETY: `ctx` is a process-wide CUDA primary context pushed/popped around each call.
unsafe impl Send for CudaCtxLease {}

impl CudaCtxLease {
    fn acquire(rt: Arc<NvencRuntime>) -> Result<Self, String> {
        let mut st = rt.primary_ctx.lock().unwrap_or_else(|e| e.into_inner());
        if st.refcount == 0 {
            // SAFETY: initializing CUDA driver and retaining device 0's shared primary context.
            unsafe {
                let rc = (rt.cu_init)(0);
                if rc != 0 {
                    return Err(format!("cuInit(0) failed with CUDA error {rc}"));
                }
                let mut dev: c_int = 0;
                let rc = (rt.cu_device_get)(&mut dev, 0);
                if rc != 0 {
                    return Err(format!("cuDeviceGet(0) failed with CUDA error {rc}"));
                }
                let mut ctx: *mut c_void = ptr::null_mut();
                let rc = (rt.cu_primary_retain)(&mut ctx, dev);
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
        Ok(Self { rt, ctx })
    }

    fn push(&self) -> Result<CudaPushGuard, String> {
        // SAFETY: `self.ctx` is retained for the lifetime of `self`.
        let rc = unsafe { (self.rt.cu_ctx_push)(self.ctx) };
        if rc != 0 {
            return Err(format!("cuCtxPushCurrent_v2 failed with CUDA error {rc}"));
        }
        Ok(CudaPushGuard {
            rt: Arc::clone(&self.rt),
        })
    }
}

impl Drop for CudaCtxLease {
    fn drop(&mut self) {
        let mut st = self
            .rt
            .primary_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.refcount = st.refcount.saturating_sub(1);
        if st.refcount == 0 && !st.ctx.is_null() {
            let dev = st.dev;
            st.ctx = ptr::null_mut();
            // SAFETY: matching release for our retain; drops CUDA VRAM back to 0 MiB when last
            // active encoder/decoder session ends.
            unsafe {
                let _ = (self.rt.cu_primary_release)(dev);
            }
        }
    }
}

struct CudaPushGuard {
    rt: Arc<NvencRuntime>,
}

impl Drop for CudaPushGuard {
    fn drop(&mut self) {
        let mut popped: *mut c_void = ptr::null_mut();
        // SAFETY: pops the context pushed by `CudaCtxLease::push`.
        unsafe {
            let _ = (self.rt.cu_ctx_pop)(&mut popped);
        }
    }
}

// ---------------------------------------------------------------------------
// Live NVENC Encoder Session
// ---------------------------------------------------------------------------

/// Active Linux NVENC 12.2 hardware encoder session (H.264 / HEVC Annex-B).
pub(crate) struct NvencSession {
    lease: CudaCtxLease,
    encoder: *mut c_void,
    input_buf: *mut c_void,
    input_fmt: u32,
    bs_buf: *mut c_void,
    cfg: MediaEncoderConfig,
    enc_cfg_buf: AlignedBuf<SZ_ENC_CONFIG>,
    init_params_buf: AlignedBuf<SZ_INIT_PARAMS>,
    frame_idx: u32,
    gop_id: u32,
    force_idr: bool,
}

// SAFETY: every NVENC call pushes/pops the retained CUDA primary context on the calling thread,
// and `&mut self` guarantees exclusive access to the NVENC session handle.
unsafe impl Send for NvencSession {}

impl NvencSession {
    pub(crate) fn open(cfg: MediaEncoderConfig) -> Result<Self, String> {
        let codec_guid = match cfg.codec_id {
            CodecId::H264AnnexB => NV_ENC_CODEC_H264_GUID,
            CodecId::HevcAnnexB => NV_ENC_CODEC_HEVC_GUID,
            other => {
                return Err(format!(
                    "NvencSession requires H264AnnexB or HevcAnnexB, got {other:?}"
                ))
            }
        };
        if cfg.width == 0 || cfg.height == 0 {
            return Err("NvencSession requires non-zero width and height".to_owned());
        }

        let rt = load_runtime()?;
        let lease = CudaCtxLease::acquire(rt)?;
        let _guard = lease.push()?;

        let mut open_params = AlignedBuf::<SZ_OPEN_SESSION_EX>::zeroed();
        open_params.write_u32(0, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        open_params.write_u32(OFF_OPEN_DEVICE_TYPE, NV_ENC_DEVICE_TYPE_CUDA);
        open_params.write_ptr(OFF_OPEN_DEVICE, lease.ctx);
        open_params.write_u32(OFF_OPEN_API_VERSION, NVENCAPI_VERSION_12_2);

        let mut encoder: *mut c_void = ptr::null_mut();
        // SAFETY: `open_params` is a valid NVENC 12.2 open-session struct referencing our live
        // primary CUDA context.
        let st = unsafe { (lease.rt.open_session_ex)(open_params.as_mut_ptr(), &mut encoder) };
        if st != NV_ENC_SUCCESS || encoder.is_null() {
            return Err(format!("nvEncOpenEncodeSessionEx failed with status {st}"));
        }

        let mut sess = Self {
            lease,
            encoder,
            input_buf: ptr::null_mut(),
            input_fmt: 0,
            bs_buf: ptr::null_mut(),
            cfg: cfg.clone(),
            enc_cfg_buf: AlignedBuf::zeroed(),
            init_params_buf: AlignedBuf::zeroed(),
            frame_idx: 0,
            gop_id: 0,
            force_idr: true,
        };

        // Query NVIDIA's preset defaults for ULTRA_LOW_LATENCY so internal tuning fields stay valid.
        let mut preset_cfg = AlignedBuf::<SZ_PRESET_CONFIG>::zeroed();
        preset_cfg.write_u32(0, NV_ENC_PRESET_CONFIG_VER);
        preset_cfg.write_u32(OFF_PRESET_CFG, NV_ENC_CONFIG_VER);
        // SAFETY: `sess.encoder` is open and `preset_cfg` matches `NV_ENC_PRESET_CONFIG`.
        let st = unsafe {
            (sess.lease.rt.get_preset_cfg_ex)(
                sess.encoder,
                codec_guid,
                NV_ENC_PRESET_P2_GUID,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                preset_cfg.as_mut_ptr(),
            )
        };
        if st != NV_ENC_SUCCESS {
            return Err(sess.format_err("nvEncGetEncodePresetConfigEx", st));
        }

        sess.enc_cfg_buf
            .0
            .copy_from_slice(&preset_cfg.0[OFF_PRESET_CFG..OFF_PRESET_CFG + SZ_ENC_CONFIG]);
        sess.apply_enc_cfg(&cfg);
        sess.fill_init_params(codec_guid, &cfg);

        // SAFETY: `init_params_buf` points into `sess.enc_cfg_buf` (valid for the call).
        let enc_cfg_ptr = sess.enc_cfg_buf.as_mut_ptr();
        sess.init_params_buf
            .write_ptr(OFF_INIT_ENCODE_CONFIG, enc_cfg_ptr);
        // SAFETY: initializing open NVENC session with valid 12.2 parameters.
        let st = unsafe {
            (sess.lease.rt.init_encoder)(sess.encoder, sess.init_params_buf.as_mut_ptr())
        };
        if st != NV_ENC_SUCCESS {
            return Err(sess.format_err("nvEncInitializeEncoder", st));
        }

        // Create output bitstream buffer once.
        let mut create_bs = AlignedBuf::<SZ_CREATE_BS_BUF>::zeroed();
        create_bs.write_u32(0, NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        // SAFETY: `sess.encoder` is initialized.
        let st = unsafe { (sess.lease.rt.create_bs_buf)(sess.encoder, create_bs.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(sess.format_err("nvEncCreateBitstreamBuffer", st));
        }
        sess.bs_buf = create_bs.read_ptr(OFF_CBS_HANDLE);
        if sess.bs_buf.is_null() {
            return Err("nvEncCreateBitstreamBuffer returned NULL handle".to_owned());
        }

        Ok(sess)
    }

    fn apply_enc_cfg(&mut self, cfg: &MediaEncoderConfig) {
        let fps = u32::from(cfg.target_fps.max(1));
        let bps = cfg.bitrate_kbps.max(250).saturating_mul(1000);
        let vbv = (bps / fps).max(32_000);

        self.enc_cfg_buf.write_u32(0, NV_ENC_CONFIG_VER);
        self.enc_cfg_buf
            .write_u32(OFF_CFG_GOP_LENGTH, NVENC_INFINITE_GOPLENGTH);
        self.enc_cfg_buf.write_u32(OFF_CFG_FRAME_INTERVAL_P, 1); // 0 B-frames (IPPP)

        self.enc_cfg_buf
            .write_u32(OFF_CFG_RC_PARAMS + OFF_RC_MODE, NV_ENC_PARAMS_RC_CBR);
        self.enc_cfg_buf
            .write_u32(OFF_CFG_RC_PARAMS + OFF_RC_AVG_BITRATE, bps);
        self.enc_cfg_buf
            .write_u32(OFF_CFG_RC_PARAMS + OFF_RC_MAX_BITRATE, bps);
        self.enc_cfg_buf
            .write_u32(OFF_CFG_RC_PARAMS + OFF_RC_VBV_BUF_SIZE, vbv);
        self.enc_cfg_buf
            .write_u32(OFF_CFG_RC_PARAMS + OFF_RC_VBV_INIT_DELAY, vbv);

        match cfg.codec_id {
            CodecId::H264AnnexB => {
                self.enc_cfg_buf.or_u32(
                    OFF_CFG_CODEC_CONFIG + OFF_H264_FLAGS0,
                    MASK_H264_REPEAT_SPSPPS,
                );
                self.enc_cfg_buf.write_u32(
                    OFF_CFG_CODEC_CONFIG + OFF_H264_IDR_PERIOD,
                    NVENC_INFINITE_GOPLENGTH,
                );
                self.enc_cfg_buf
                    .write_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_SLICE_MODE, 0);
                self.enc_cfg_buf
                    .write_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_SLICE_MODE_DATA, 0);
            }
            CodecId::HevcAnnexB => {
                self.enc_cfg_buf.or_u32(
                    OFF_CFG_CODEC_CONFIG + OFF_HEVC_FLAGS4,
                    MASK_HEVC_REPEAT_SPSPPS,
                );
                self.enc_cfg_buf.write_u32(
                    OFF_CFG_CODEC_CONFIG + OFF_HEVC_IDR_PERIOD,
                    NVENC_INFINITE_GOPLENGTH,
                );
                self.enc_cfg_buf
                    .write_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_SLICE_MODE, 0);
                self.enc_cfg_buf
                    .write_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_SLICE_MODE_DATA, 0);
            }
            _ => {}
        }
    }

    fn fill_init_params(&mut self, codec_guid: Guid, cfg: &MediaEncoderConfig) {
        let w = u32::from(cfg.width);
        let h = u32::from(cfg.height);
        let fps = u32::from(cfg.target_fps.max(1));

        self.init_params_buf = AlignedBuf::zeroed();
        self.init_params_buf
            .write_u32(0, NV_ENC_INITIALIZE_PARAMS_VER);
        self.init_params_buf
            .write_guid(OFF_INIT_ENCODE_GUID, codec_guid);
        self.init_params_buf
            .write_guid(OFF_INIT_PRESET_GUID, NV_ENC_PRESET_P2_GUID);
        self.init_params_buf.write_u32(OFF_INIT_WIDTH, w);
        self.init_params_buf.write_u32(OFF_INIT_HEIGHT, h);
        self.init_params_buf.write_u32(OFF_INIT_DAR_WIDTH, w);
        self.init_params_buf.write_u32(OFF_INIT_DAR_HEIGHT, h);
        self.init_params_buf.write_u32(OFF_INIT_FPS_NUM, fps);
        self.init_params_buf.write_u32(OFF_INIT_FPS_DEN, 1);
        self.init_params_buf.write_u32(OFF_INIT_ENABLE_PTD, 1);
        self.init_params_buf.write_u32(OFF_INIT_MAX_WIDTH, w);
        self.init_params_buf.write_u32(OFF_INIT_MAX_HEIGHT, h);
        self.init_params_buf
            .write_u32(OFF_INIT_TUNING_INFO, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
    }

    pub(crate) fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        if bitrate_kbps == 0 {
            return Err("bitrate_kbps must be > 0".to_owned());
        }
        let _guard = self.lease.push()?;
        self.cfg.bitrate_kbps = bitrate_kbps;
        let cfg_clone = self.cfg.clone();
        self.apply_enc_cfg(&cfg_clone);

        let enc_cfg_ptr = self.enc_cfg_buf.as_mut_ptr();
        self.init_params_buf
            .write_ptr(OFF_INIT_ENCODE_CONFIG, enc_cfg_ptr);

        let mut reconf = AlignedBuf::<SZ_RECONF_PARAMS>::zeroed();
        reconf.write_u32(0, NV_ENC_RECONFIGURE_PARAMS_VER);
        reconf.0[OFF_RECONF_INIT_PARAMS..OFF_RECONF_INIT_PARAMS + SZ_INIT_PARAMS]
            .copy_from_slice(&self.init_params_buf.0);
        // Do NOT force resetEncoder/forceIDR on routine bitrate adjustment; update CBR smoothly.
        let _ = (
            MASK_RECONF_RESET_ENCODER,
            MASK_RECONF_FORCE_IDR,
            OFF_RECONF_FLAGS,
        );

        // SAFETY: `self.encoder` is initialized and `reconf` points to live `enc_cfg_buf`.
        let st = unsafe { (self.lease.rt.reconf_encoder)(self.encoder, reconf.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncReconfigureEncoder", st));
        }
        Ok(())
    }

    pub(crate) fn request_idr(&mut self) {
        self.force_idr = true;
    }

    pub(crate) fn config(&self) -> &MediaEncoderConfig {
        &self.cfg
    }

    fn ensure_input_buffer(&mut self, fmt: u32) -> Result<(), String> {
        if !self.input_buf.is_null() && self.input_fmt == fmt {
            return Ok(());
        }
        if !self.input_buf.is_null() {
            // SAFETY: destroying our owned NVENC input buffer before recreating with a new format.
            unsafe {
                let _ = (self.lease.rt.destroy_input_buf)(self.encoder, self.input_buf);
            }
            self.input_buf = ptr::null_mut();
            self.input_fmt = 0;
        }
        let mut create_in = AlignedBuf::<SZ_CREATE_INPUT_BUF>::zeroed();
        create_in.write_u32(0, NV_ENC_CREATE_INPUT_BUFFER_VER);
        create_in.write_u32(OFF_CIN_WIDTH, u32::from(self.cfg.width));
        create_in.write_u32(OFF_CIN_HEIGHT, u32::from(self.cfg.height));
        create_in.write_u32(OFF_CIN_FMT, fmt);
        // SAFETY: `self.encoder` is initialized and CUDA context is pushed by caller.
        let st = unsafe { (self.lease.rt.create_input_buf)(self.encoder, create_in.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncCreateInputBuffer", st));
        }
        let handle = create_in.read_ptr(OFF_CIN_HANDLE);
        if handle.is_null() {
            return Err("nvEncCreateInputBuffer returned NULL handle".to_owned());
        }
        self.input_buf = handle;
        self.input_fmt = fmt;
        Ok(())
    }

    pub(crate) fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        let (fw, fh) = frame.size();
        if fw != self.cfg.width || fh != self.cfg.height {
            return Err(format!(
                "NVENC input size {fw}x{fh} != configured {}x{}",
                self.cfg.width, self.cfg.height
            ));
        }
        let want_fmt = match frame {
            MediaFrameInput::BgraCpu { .. } => NV_ENC_BUFFER_FORMAT_ARGB,
            MediaFrameInput::Nv12Cpu { .. } => NV_ENC_BUFFER_FORMAT_NV12,
        };

        let _guard = self.lease.push()?;
        self.ensure_input_buffer(want_fmt)?;

        // Lock NVENC input buffer and copy frame planes cleanly row-by-row.
        let mut lock_in = AlignedBuf::<SZ_LOCK_INPUT_BUF>::zeroed();
        lock_in.write_u32(0, NV_ENC_LOCK_INPUT_BUFFER_VER);
        lock_in.write_ptr(OFF_LIN_HANDLE, self.input_buf);
        // SAFETY: `self.input_buf` is owned by `self.encoder`.
        let st = unsafe { (self.lease.rt.lock_input_buf)(self.encoder, lock_in.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncLockInputBuffer", st));
        }
        let dst_ptr = lock_in.read_ptr(OFF_LIN_DATA_PTR).cast::<u8>();
        let dst_pitch = lock_in.read_u32(OFF_LIN_PITCH) as usize;

        let copy_res = copy_frame_into_nvenc(frame, dst_ptr, dst_pitch);
        // SAFETY: always unlock input buffer paired with the lock above, even on copy error.
        let unlock_st = unsafe { (self.lease.rt.unlock_input_buf)(self.encoder, self.input_buf) };
        copy_res?;
        if unlock_st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncUnlockInputBuffer", unlock_st));
        }

        let is_forced_idr = self.force_idr || self.frame_idx == 0;
        let mut pic = AlignedBuf::<SZ_PIC_PARAMS>::zeroed();
        pic.write_u32(0, NV_ENC_PIC_PARAMS_VER);
        pic.write_u32(OFF_PIC_WIDTH, u32::from(fw));
        pic.write_u32(OFF_PIC_HEIGHT, u32::from(fh));
        pic.write_u32(OFF_PIC_PITCH, u32::from(fw));
        if is_forced_idr {
            pic.write_u32(
                OFF_PIC_FLAGS,
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS,
            );
        }
        pic.write_u32(OFF_PIC_FRAME_IDX, self.frame_idx);
        pic.write_u64(OFF_PIC_TIMESTAMP, frame.pts_us());
        pic.write_u64(
            OFF_PIC_DURATION,
            1_000_000u64 / u64::from(self.cfg.target_fps.max(1)),
        );
        pic.write_ptr(OFF_PIC_INPUT_BUF, self.input_buf);
        pic.write_ptr(OFF_PIC_OUTPUT_BS, self.bs_buf);
        pic.write_u32(OFF_PIC_BUF_FMT, want_fmt);
        pic.write_u32(OFF_PIC_STRUCT, NV_ENC_PIC_STRUCT_FRAME);

        // SAFETY: `pic` references our valid input and bitstream buffers.
        let st = unsafe { (self.lease.rt.encode_picture)(self.encoder, pic.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncEncodePicture", st));
        }

        // Lock output bitstream and copy Annex-B NAL payload.
        let mut lock_bs = AlignedBuf::<SZ_LOCK_BS>::zeroed();
        lock_bs.write_u32(0, NV_ENC_LOCK_BITSTREAM_VER);
        lock_bs.write_ptr(OFF_LBS_HANDLE, self.bs_buf);
        // SAFETY: `self.bs_buf` holds the synchronously encoded picture from `nvEncEncodePicture`.
        let st = unsafe { (self.lease.rt.lock_bs)(self.encoder, lock_bs.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncLockBitstream", st));
        }

        let bs_len = lock_bs.read_u32(OFF_LBS_SIZE) as usize;
        let bs_ptr = lock_bs.read_ptr(OFF_LBS_DATA_PTR).cast::<u8>();
        let pic_type = lock_bs.read_u32(OFF_LBS_PIC_TYPE);
        let payload = if bs_len > 0 && !bs_ptr.is_null() {
            // SAFETY: NVENC guarantees `bs_ptr` points to `bs_len` valid bytes while locked.
            unsafe { std::slice::from_raw_parts(bs_ptr, bs_len).to_vec() }
        } else {
            Vec::new()
        };

        // SAFETY: always unlock bitstream paired with `nvEncLockBitstream`.
        let _ = unsafe { (self.lease.rt.unlock_bs)(self.encoder, self.bs_buf) };

        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let is_idr =
            is_forced_idr || pic_type == NV_ENC_PIC_TYPE_IDR || pic_type == NV_ENC_PIC_TYPE_I;
        if is_idr {
            self.gop_id = self.gop_id.wrapping_add(1).max(1);
            self.force_idr = false;
        }
        let seq = self.frame_idx;
        self.frame_idx = self.frame_idx.wrapping_add(1);

        Ok(vec![EncodedUnit {
            codec_id: self.cfg.codec_id,
            gop_id: self.gop_id,
            frame_seq: seq,
            pts_us: frame.pts_us(),
            flags: if is_idr {
                UnitFlags::IDR
            } else {
                UnitFlags::EMPTY
            },
            payload,
        }])
    }

    fn format_err(&self, op: &str, status: i32) -> String {
        // SAFETY: `nvEncGetLastErrorString` returns a NUL-terminated static or session string.
        let detail = unsafe {
            let p = (self.lease.rt.get_last_error_str)(self.encoder);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        if detail.is_empty() {
            format!("{op} failed with NVENC status {status}")
        } else {
            format!("{op} failed with NVENC status {status}: {detail}")
        }
    }
}

impl Drop for NvencSession {
    fn drop(&mut self) {
        let _guard = self.lease.push();
        // SAFETY: tearing down NVENC resources in reverse creation order before releasing CUDA ctx.
        unsafe {
            if !self.bs_buf.is_null() {
                let _ = (self.lease.rt.destroy_bs_buf)(self.encoder, self.bs_buf);
                self.bs_buf = ptr::null_mut();
            }
            if !self.input_buf.is_null() {
                let _ = (self.lease.rt.destroy_input_buf)(self.encoder, self.input_buf);
                self.input_buf = ptr::null_mut();
            }
            if !self.encoder.is_null() {
                let _ = (self.lease.rt.destroy_encoder)(self.encoder);
                self.encoder = ptr::null_mut();
            }
        }
    }
}

fn copy_frame_into_nvenc(
    frame: &MediaFrameInput,
    dst_ptr: *mut u8,
    dst_pitch: usize,
) -> Result<(), String> {
    if dst_ptr.is_null() {
        return Err("nvEncLockInputBuffer returned NULL bufferDataPtr".to_owned());
    }
    match frame {
        MediaFrameInput::BgraCpu {
            width,
            height,
            stride,
            data,
            ..
        } => {
            let row_bytes = usize::from(*width) * 4;
            let src_stride = *stride as usize;
            let h = usize::from(*height);
            if src_stride < row_bytes || dst_pitch < row_bytes {
                return Err(format!(
                    "BGRA stride invalid: src={src_stride}, dst_pitch={dst_pitch}, row={row_bytes}"
                ));
            }
            let required = src_stride
                .checked_mul(h.saturating_sub(1))
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or_else(|| "BGRA frame dimensions overflow".to_owned())?;
            if data.len() < required {
                return Err(format!("BGRA input truncated: {} < {required}", data.len()));
            }
            for y in 0..h {
                let src = &data[y * src_stride..y * src_stride + row_bytes];
                // SAFETY: `dst_ptr` points to `h * dst_pitch` bytes mapped by NVENC and
                // `dst_pitch >= row_bytes`.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr.add(y * dst_pitch), row_bytes);
                }
            }
            Ok(())
        }
        MediaFrameInput::Nv12Cpu {
            width,
            height,
            y_stride,
            uv_stride,
            y_plane,
            uv_plane,
            ..
        } => {
            let w = usize::from(*width);
            let h = usize::from(*height);
            let uv_h = h.div_ceil(2);
            let sy = *y_stride as usize;
            let suv = *uv_stride as usize;
            if sy < w || suv < w || dst_pitch < w {
                return Err(format!(
                    "NV12 stride invalid: y={sy}, uv={suv}, dst_pitch={dst_pitch}, w={w}"
                ));
            }
            if y_plane.len() < sy.saturating_mul(h.saturating_sub(1)) + w
                || uv_plane.len() < suv.saturating_mul(uv_h.saturating_sub(1)) + w
            {
                return Err("NV12 plane truncated".to_owned());
            }
            for y in 0..h {
                let src = &y_plane[y * sy..y * sy + w];
                // SAFETY: Y plane occupies `h * dst_pitch` bytes at `dst_ptr`.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr.add(y * dst_pitch), w);
                }
            }
            // SAFETY: NV12 UV plane immediately follows `h * dst_pitch` bytes of Y plane.
            let uv_dst = unsafe { dst_ptr.add(h * dst_pitch) };
            for y in 0..uv_h {
                let src = &uv_plane[y * suv..y * suv + w];
                // SAFETY: UV plane occupies `uv_h * dst_pitch` bytes at `uv_dst`.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), uv_dst.add(y * dst_pitch), w);
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvenc_12_2_struct_version_constants_match_sdk() {
        assert_eq!(NVENCAPI_VERSION_12_2, 0x0200_000c);
        assert_eq!(NV_ENCODE_API_FUNCTION_LIST_VER, 0x7202_000c);
        assert_eq!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, 0x7201_000c);
        assert_eq!(NV_ENC_PRESET_CONFIG_VER, 0xf205_000c);
        assert_eq!(NV_ENC_CONFIG_VER, 0xf209_000c);
        assert_eq!(NV_ENC_INITIALIZE_PARAMS_VER, 0xf207_000c);
        assert_eq!(NV_ENC_RECONFIGURE_PARAMS_VER, 0xf202_000c);
        assert_eq!(NV_ENC_CREATE_INPUT_BUFFER_VER, 0x7202_000c);
        assert_eq!(NV_ENC_CREATE_BITSTREAM_BUFFER_VER, 0x7201_000c);
        assert_eq!(NV_ENC_LOCK_INPUT_BUFFER_VER, 0x7201_000c);
        assert_eq!(NV_ENC_PIC_PARAMS_VER, 0xf207_000c);
        assert_eq!(NV_ENC_LOCK_BITSTREAM_VER, 0xf202_000c);
    }

    #[test]
    fn aligned_buf_layout_and_copy_validation() {
        let mut buf = AlignedBuf::<64>::zeroed();
        buf.write_u32(4, 0x1234_5678);
        assert_eq!(buf.read_u32(4), 0x1234_5678);
        buf.or_u32(4, 0x8000_0000);
        assert_eq!(buf.read_u32(4), 0x9234_5678);
        buf.write_guid(16, NV_ENC_CODEC_H264_GUID);
        assert_eq!(buf.read_u32(16), NV_ENC_CODEC_H264_GUID.data1);

        // Truncated BGRA input must error cleanly before touching destination memory.
        let mut dst = vec![0u8; 64];
        let bad = MediaFrameInput::BgraCpu {
            width: 4,
            height: 4,
            stride: 16,
            pts_us: 0,
            data: vec![0u8; 8],
        };
        assert!(copy_frame_into_nvenc(&bad, dst.as_mut_ptr(), 16).is_err());
    }
}
