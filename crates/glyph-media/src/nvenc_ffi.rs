//! Zero-SDK runtime `dlopen` NVIDIA NVENC 12.2 hardware video encoder (`#[cfg(target_os = "linux")]`).
//!
//! Uses [`crate::linux_cuda::CudaCtxLease`] (shared with Phase 3 NVDEC) and
//! [`crate::nvenc_abi`] struct offsets verified against NVIDIA Video Codec SDK 12.2 (`nvEncodeAPI.h`)
//! on x86_64 Linux:
//! - Ultra-low-latency tuning (`NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`), `frameIntervalP = 1`
//!   (zero B-frames), single-frame VBV CBR, Spatial AQ (`enableAQ = 1`, `aqStrength = 8`),
//!   periodic rolling Intra-Refresh (eliminating giant periodic IDR bitrate spikes while preserving
//!   immediate on-demand `NV_ENC_PIC_FLAG_FORCEIDR` on `StreamNew`/PLI/stall-shed), single slice,
//!   infinite GOP, `repeatSPSPPS = 1`.
//! - Direct `NV_ENC_BUFFER_FORMAT_ARGB` (LE `[B, G, R, A]`), `NV_ENC_BUFFER_FORMAT_ABGR`, and
//!   `NV_ENC_BUFFER_FORMAT_NV12` input upload (zero CPU RGB->YUV conversion), PLUS zero-copy
//!   Linux DMA-BUF import (`EGL_LINUX_DMA_BUF_EXT` -> `cuGraphicsEGLRegisterImage` ->
//!   `nvEncRegisterResource`) with bounded LRU caching and `SPA_META_VideoDamage` `qpDeltaMap` ROI.

use std::ffi::{c_char, c_int, c_void, CStr};
use std::os::fd::OwnedFd;
use std::ptr;
use std::sync::{Arc, OnceLock};

use super::linux_cuda::{
    CudaCtxLease, CudaEglDmabufImport, DamageRect, DynLib, LinuxDmaBufFrame,
    CU_EGL_FRAME_TYPE_ARRAY,
};
use super::nvenc_abi::{
    AlignedBuf, Guid, MASK_H264_ENABLE_INTRA_REFRESH, MASK_H264_REPEAT_SPSPPS,
    MASK_H264_SINGLE_SLICE_INTRA_REFRESH, MASK_HEVC_ENABLE_INTRA_REFRESH, MASK_HEVC_REPEAT_SPSPPS,
    MASK_HEVC_SINGLE_SLICE_INTRA_REFRESH, MASK_RC_AQ_STRENGTH, MASK_RC_ENABLE_AQ,
    MASK_RC_ZERO_REORDER_DELAY, NVENCAPI_VERSION_12_2, NVENC_INFINITE_GOPLENGTH,
    NV_ENCODE_API_FUNCTION_LIST_VER, NV_ENC_BUFFER_FORMAT_ARGB, NV_ENC_BUFFER_FORMAT_NV12,
    NV_ENC_CAPS_PARAM_VER, NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH,
    NV_ENC_CAPS_SUPPORT_INTRA_REFRESH, NV_ENC_CODEC_H264_GUID, NV_ENC_CODEC_HEVC_GUID,
    NV_ENC_CONFIG_VER, NV_ENC_CREATE_BITSTREAM_BUFFER_VER, NV_ENC_CREATE_INPUT_BUFFER_VER,
    NV_ENC_DEVICE_TYPE_CUDA, NV_ENC_INITIALIZE_PARAMS_VER, NV_ENC_INPUT_IMAGE,
    NV_ENC_INPUT_RESOURCE_TYPE_CUDAARRAY, NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
    NV_ENC_LOCK_BITSTREAM_VER, NV_ENC_LOCK_INPUT_BUFFER_VER, NV_ENC_MAP_INPUT_RESOURCE_VER,
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER, NV_ENC_PARAMS_RC_CBR, NV_ENC_PIC_FLAG_FORCEIDR,
    NV_ENC_PIC_FLAG_OUTPUT_SPSPPS, NV_ENC_PIC_PARAMS_VER, NV_ENC_PIC_STRUCT_FRAME,
    NV_ENC_PIC_TYPE_I, NV_ENC_PIC_TYPE_IDR, NV_ENC_PRESET_CONFIG_VER, NV_ENC_PRESET_P2_GUID,
    NV_ENC_QP_MAP_DELTA, NV_ENC_RECONFIGURE_PARAMS_VER, NV_ENC_REGISTER_RESOURCE_VER,
    NV_ENC_SUCCESS, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, OFF_CAPS_TO_QUERY, OFF_CBS_HANDLE,
    OFF_CFG_CODEC_CONFIG, OFF_CFG_FRAME_INTERVAL_P, OFF_CFG_GOP_LENGTH, OFF_CFG_RC_PARAMS,
    OFF_CIN_FMT, OFF_CIN_HANDLE, OFF_CIN_HEIGHT, OFF_CIN_WIDTH, OFF_FN_CREATE_BITSTREAM_BUFFER,
    OFF_FN_CREATE_INPUT_BUFFER, OFF_FN_DESTROY_BITSTREAM_BUFFER, OFF_FN_DESTROY_ENCODER,
    OFF_FN_DESTROY_INPUT_BUFFER, OFF_FN_ENCODE_PICTURE, OFF_FN_GET_ENCODE_CAPS,
    OFF_FN_GET_ENCODE_PRESET_CONFIG_EX, OFF_FN_GET_LAST_ERROR_STRING, OFF_FN_INITIALIZE_ENCODER,
    OFF_FN_LOCK_BITSTREAM, OFF_FN_LOCK_INPUT_BUFFER, OFF_FN_MAP_INPUT_RESOURCE,
    OFF_FN_OPEN_ENCODE_SESSION_EX, OFF_FN_RECONFIGURE_ENCODER, OFF_FN_REGISTER_RESOURCE,
    OFF_FN_UNLOCK_BITSTREAM, OFF_FN_UNLOCK_INPUT_BUFFER, OFF_FN_UNMAP_INPUT_RESOURCE,
    OFF_FN_UNREGISTER_RESOURCE, OFF_H264_FLAGS0, OFF_H264_IDR_PERIOD, OFF_H264_INTRA_REFRESH_CNT,
    OFF_H264_INTRA_REFRESH_PERIOD, OFF_H264_SLICE_MODE, OFF_H264_SLICE_MODE_DATA,
    OFF_H264_VUI_BS_RESTRICTION, OFF_HEVC_FLAGS4, OFF_HEVC_IDR_PERIOD, OFF_HEVC_INTRA_REFRESH_CNT,
    OFF_HEVC_INTRA_REFRESH_PERIOD, OFF_HEVC_SLICE_MODE, OFF_HEVC_SLICE_MODE_DATA,
    OFF_HEVC_VUI_BS_RESTRICTION, OFF_INIT_DAR_HEIGHT, OFF_INIT_DAR_WIDTH, OFF_INIT_ENABLE_PTD,
    OFF_INIT_ENCODE_CONFIG, OFF_INIT_ENCODE_GUID, OFF_INIT_FPS_DEN, OFF_INIT_FPS_NUM,
    OFF_INIT_HEIGHT, OFF_INIT_MAX_HEIGHT, OFF_INIT_MAX_WIDTH, OFF_INIT_PRESET_GUID,
    OFF_INIT_TUNING_INFO, OFF_INIT_WIDTH, OFF_LBS_DATA_PTR, OFF_LBS_HANDLE, OFF_LBS_PIC_TYPE,
    OFF_LBS_SIZE, OFF_LIN_DATA_PTR, OFF_LIN_HANDLE, OFF_LIN_PITCH, OFF_MAP_MAPPED_FMT,
    OFF_MAP_MAPPED_HANDLE, OFF_MAP_REGISTERED_HANDLE, OFF_OPEN_API_VERSION, OFF_OPEN_DEVICE,
    OFF_OPEN_DEVICE_TYPE, OFF_PIC_BUF_FMT, OFF_PIC_DURATION, OFF_PIC_FLAGS, OFF_PIC_FRAME_IDX,
    OFF_PIC_HEIGHT, OFF_PIC_INPUT_BUF, OFF_PIC_OUTPUT_BS, OFF_PIC_PITCH, OFF_PIC_QP_DELTA_MAP,
    OFF_PIC_QP_DELTA_MAP_SIZE, OFF_PIC_STRUCT, OFF_PIC_TIMESTAMP, OFF_PIC_WIDTH, OFF_PRESET_CFG,
    OFF_RC_AVG_BITRATE, OFF_RC_FLAGS, OFF_RC_MAX_BITRATE, OFF_RC_MODE, OFF_RC_QP_MAP_MODE,
    OFF_RC_VBV_BUF_SIZE, OFF_RC_VBV_INIT_DELAY, OFF_RECONF_INIT_PARAMS, OFF_REG_BUFFER_FORMAT,
    OFF_REG_BUFFER_USAGE, OFF_REG_HEIGHT, OFF_REG_PITCH, OFF_REG_REGISTERED_HANDLE,
    OFF_REG_RESOURCE_PTR, OFF_REG_RESOURCE_TYPE, OFF_REG_WIDTH, SHIFT_RC_AQ_STRENGTH,
    SZ_CAPS_PARAM, SZ_CREATE_BS_BUF, SZ_CREATE_INPUT_BUF, SZ_ENC_CONFIG, SZ_FN_LIST,
    SZ_INIT_PARAMS, SZ_LOCK_BS, SZ_LOCK_INPUT_BUF, SZ_MAP_INPUT_RESOURCE, SZ_OPEN_SESSION_EX,
    SZ_PIC_PARAMS, SZ_PRESET_CONFIG, SZ_RECONF_PARAMS, SZ_REGISTER_RESOURCE,
};
use super::{CodecId, EncodedUnit, MediaEncoderConfig, MediaFrameInput, UnitFlags};

/// Default NVENC Spatial AQ strength (`1..=15`; `8` = balanced text-edge / flat-region clarity).
const NVENC_SPATIAL_AQ_STRENGTH: u32 = 8;
/// Bounded LRU cache capacity for imported PipeWire DMA-BUF surfaces per NVENC session.
///
/// KWin ScreenCast typically cycles through 3 persistent DMA-BUF buffers; 8 entries avoids
/// thrashing larger compositor rings while strictly bounding live EGL/CUDA/NVENC handles.
const DMABUF_CACHE_MAX_ENTRIES: usize = 8;
/// QP delta for blocks inside active `SPA_META_VideoDamage` rectangles.
const ROI_QP_DELTA_ACTIVE: i8 = -3;
/// QP delta for recently settled blocks (1..=4 frames after damage) for crisp text convergence.
const ROI_QP_DELTA_SETTLED: i8 = -4;
/// QP delta for long-static background blocks (> 4 frames without damage) so intra-refresh waves
/// preserve bitrate headroom for active damaged regions.
const ROI_QP_DELTA_STATIC: i8 = 2;
/// Frames after damage during which blocks remain in the "just settled" crisp-refinement window.
const ROI_SETTLED_FRAMES: u8 = 4;

type PfnCreateInstance = unsafe extern "C" fn(*mut c_void) -> i32;
type PfnOpenSessionEx = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type PfnGetEncodeCaps = unsafe extern "C" fn(*mut c_void, Guid, *mut c_void, *mut c_int) -> i32;
type PfnGetPresetCfgEx = unsafe extern "C" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> i32;
type PfnInitEncoder = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnReconfEncoder = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnCreateInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnLockInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnlockInputBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnRegisterResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnregisterResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnMapInputResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnmapInputResource = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnCreateBsBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyBsBuf = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnEncodePicture = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnLockBs = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnUnlockBs = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type PfnDestroyEncoder = unsafe extern "C" fn(*mut c_void) -> i32;
type PfnGetLastErrorStr = unsafe extern "C" fn(*mut c_void) -> *const c_char;

struct NvencApi {
    _nvenc_lib: DynLib,
    open_session_ex: PfnOpenSessionEx,
    get_encode_caps: PfnGetEncodeCaps,
    get_preset_cfg_ex: PfnGetPresetCfgEx,
    init_encoder: PfnInitEncoder,
    reconf_encoder: PfnReconfEncoder,
    create_input_buf: PfnCreateInputBuf,
    destroy_input_buf: PfnDestroyInputBuf,
    lock_input_buf: PfnLockInputBuf,
    unlock_input_buf: PfnUnlockInputBuf,
    register_resource: PfnRegisterResource,
    unregister_resource: PfnUnregisterResource,
    map_input_resource: PfnMapInputResource,
    unmap_input_resource: PfnUnmapInputResource,
    create_bs_buf: PfnCreateBsBuf,
    destroy_bs_buf: PfnDestroyBsBuf,
    encode_picture: PfnEncodePicture,
    lock_bs: PfnLockBs,
    unlock_bs: PfnUnlockBs,
    destroy_encoder: PfnDestroyEncoder,
    get_last_error_str: PfnGetLastErrorStr,
}

static NVENC_API: OnceLock<Result<Arc<NvencApi>, String>> = OnceLock::new();

fn load_nvenc_api() -> Result<Arc<NvencApi>, String> {
    NVENC_API
        .get_or_init(|| {
            let nvenc_lib = DynLib::open_persistent(
                c"libnvidia-encode.so.1",
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )?;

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
            let api = unsafe {
                NvencApi {
                    _nvenc_lib: nvenc_lib,
                    open_session_ex: std::mem::transmute::<*mut c_void, PfnOpenSessionEx>(read_fn(
                        OFF_FN_OPEN_ENCODE_SESSION_EX,
                        "nvEncOpenEncodeSessionEx",
                    )?),
                    get_encode_caps: std::mem::transmute::<*mut c_void, PfnGetEncodeCaps>(read_fn(
                        OFF_FN_GET_ENCODE_CAPS,
                        "nvEncGetEncodeCaps",
                    )?),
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
                    reconf_encoder: std::mem::transmute::<*mut c_void, PfnReconfEncoder>(read_fn(
                        OFF_FN_RECONFIGURE_ENCODER,
                        "nvEncReconfigureEncoder",
                    )?),
                    create_input_buf: std::mem::transmute::<*mut c_void, PfnCreateInputBuf>(
                        read_fn(OFF_FN_CREATE_INPUT_BUFFER, "nvEncCreateInputBuffer")?,
                    ),
                    destroy_input_buf: std::mem::transmute::<*mut c_void, PfnDestroyInputBuf>(
                        read_fn(OFF_FN_DESTROY_INPUT_BUFFER, "nvEncDestroyInputBuffer")?,
                    ),
                    lock_input_buf: std::mem::transmute::<*mut c_void, PfnLockInputBuf>(read_fn(
                        OFF_FN_LOCK_INPUT_BUFFER,
                        "nvEncLockInputBuffer",
                    )?),
                    unlock_input_buf: std::mem::transmute::<*mut c_void, PfnUnlockInputBuf>(
                        read_fn(OFF_FN_UNLOCK_INPUT_BUFFER, "nvEncUnlockInputBuffer")?,
                    ),
                    register_resource: std::mem::transmute::<*mut c_void, PfnRegisterResource>(
                        read_fn(OFF_FN_REGISTER_RESOURCE, "nvEncRegisterResource")?,
                    ),
                    unregister_resource: std::mem::transmute::<*mut c_void, PfnUnregisterResource>(
                        read_fn(OFF_FN_UNREGISTER_RESOURCE, "nvEncUnregisterResource")?,
                    ),
                    map_input_resource: std::mem::transmute::<*mut c_void, PfnMapInputResource>(
                        read_fn(OFF_FN_MAP_INPUT_RESOURCE, "nvEncMapInputResource")?,
                    ),
                    unmap_input_resource: std::mem::transmute::<*mut c_void, PfnUnmapInputResource>(
                        read_fn(OFF_FN_UNMAP_INPUT_RESOURCE, "nvEncUnmapInputResource")?,
                    ),
                    create_bs_buf: std::mem::transmute::<*mut c_void, PfnCreateBsBuf>(read_fn(
                        OFF_FN_CREATE_BITSTREAM_BUFFER,
                        "nvEncCreateBitstreamBuffer",
                    )?),
                    destroy_bs_buf: std::mem::transmute::<*mut c_void, PfnDestroyBsBuf>(read_fn(
                        OFF_FN_DESTROY_BITSTREAM_BUFFER,
                        "nvEncDestroyBitstreamBuffer",
                    )?),
                    encode_picture: std::mem::transmute::<*mut c_void, PfnEncodePicture>(read_fn(
                        OFF_FN_ENCODE_PICTURE,
                        "nvEncEncodePicture",
                    )?),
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
                }
            };
            Ok(Arc::new(api))
        })
        .clone()
}

/// Runtime-probed NVENC codec capabilities used to gate optional encoder features safely.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NvencCodecCaps {
    pub(crate) intra_refresh: bool,
    pub(crate) single_slice_intra_refresh: bool,
}

/// Unique key identifying a cached zero-copy DMA-BUF registration inside one NVENC session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DmabufCacheKey {
    dev_id: u64,
    inode: u64,
    width: u16,
    height: u16,
    drm_fourcc: u32,
    drm_modifier: u64,
    offset: u32,
    stride: u32,
}

impl DmabufCacheKey {
    const fn from_frame(f: &LinuxDmaBufFrame) -> Self {
        Self {
            dev_id: f.dev_id,
            inode: f.inode,
            width: f.width,
            height: f.height,
            drm_fourcc: f.drm_fourcc,
            drm_modifier: f.drm_modifier,
            offset: f.offset,
            stride: f.stride,
        }
    }
}

struct CachedDmabufResource {
    key: DmabufCacheKey,
    /// Keeps the underlying kernel `dma_buf` alive so `(dev_id, inode)` cannot be recycled while
    /// this EGL/CUDA/NVENC registration remains cached.
    _fd_keepalive: Arc<OwnedFd>,
    egl_import: CudaEglDmabufImport,
    registered_ptr: *mut c_void,
    is_array: bool,
    pitch: u32,
    last_used_seq: u64,
}

/// Select the index of the least-recently-used cache entry for eviction.
#[must_use]
fn select_lru_evict_idx(used_seqs: &[u64]) -> Option<usize> {
    used_seqs
        .iter()
        .enumerate()
        .min_by_key(|&(_, &seq)| seq)
        .map(|(idx, _)| idx)
}

/// Reusable per-session `SPA_META_VideoDamage` ROI state producing `NV_ENC_QP_MAP_DELTA` maps
/// with zero per-frame heap allocations.
struct DamageRoiState {
    block_size: u16,
    cols: usize,
    rows: usize,
    staleness: Vec<u8>,
    qp_deltas: Vec<i8>,
}

impl DamageRoiState {
    fn new(codec_id: CodecId, width: u16, height: u16) -> Self {
        let block_size: u16 = match codec_id {
            CodecId::HevcAnnexB => 32,
            _ => 16,
        };
        let cols = usize::from(width).div_ceil(usize::from(block_size));
        let rows = usize::from(height).div_ceil(usize::from(block_size));
        let total = cols * rows;
        Self {
            block_size,
            cols,
            rows,
            staleness: vec![u8::MAX; total],
            qp_deltas: vec![0; total],
        }
    }

    fn reset(&mut self) {
        self.staleness.fill(u8::MAX);
        self.qp_deltas.fill(0);
    }

    /// Update the per-block staleness grid from `damage_rects` and populate `self.qp_deltas`.
    ///
    /// Returns `Some(&[i8])` when a partial-damage ROI map should be passed to NVENC, or `None`
    /// when `is_forced_idr` is set, no damage rectangles were provided, or damage covers `>= 75%`
    /// of the frame (full-screen game/video motion where pure Spatial AQ is optimal).
    fn update(&mut self, damage_rects: &[DamageRect], is_forced_idr: bool) -> Option<&[i8]> {
        if is_forced_idr {
            self.reset();
            return None;
        }
        let total = self.cols * self.rows;
        if total == 0 || damage_rects.is_empty() {
            return None;
        }

        // Advance staleness on every block before marking newly damaged blocks back to 0.
        for s in &mut self.staleness {
            *s = s.saturating_add(1);
        }

        let blk = usize::from(self.block_size);
        let mut damaged_blocks = 0usize;
        for rect in damage_rects {
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            let x0 = usize::from(rect.x) / blk;
            let y0 = usize::from(rect.y) / blk;
            let x1 = (usize::from(rect.x).saturating_add(usize::from(rect.width)))
                .div_ceil(blk)
                .min(self.cols);
            let y1 = (usize::from(rect.y).saturating_add(usize::from(rect.height)))
                .div_ceil(blk)
                .min(self.rows);
            for by in y0..y1 {
                let row_off = by * self.cols;
                for bx in x0..x1 {
                    let idx = row_off + bx;
                    if self.staleness[idx] != 0 {
                        self.staleness[idx] = 0;
                        damaged_blocks += 1;
                    }
                }
            }
        }

        // Skip explicit QP delta map on empty or full-screen (>= 75% damaged) frames so NVENC's
        // hardware Spatial AQ manages full-frame motion/games without static-region bias.
        if damaged_blocks == 0 || damaged_blocks.saturating_mul(4) >= total.saturating_mul(3) {
            return None;
        }

        for (s, qp) in self.staleness.iter().zip(self.qp_deltas.iter_mut()) {
            *qp = if *s == 0 {
                ROI_QP_DELTA_ACTIVE
            } else if *s <= ROI_SETTLED_FRAMES {
                ROI_QP_DELTA_SETTLED
            } else {
                ROI_QP_DELTA_STATIC
            };
        }
        Some(&self.qp_deltas)
    }
}

/// RAII guard guaranteeing `nvEncUnmapInputResource` runs even on encode/bitstream failure.
struct MappedResourceGuard {
    api: Arc<NvencApi>,
    encoder: *mut c_void,
    mapped_ptr: *mut c_void,
}

impl Drop for MappedResourceGuard {
    fn drop(&mut self) {
        if !self.mapped_ptr.is_null() {
            // SAFETY: unmapping the live NVENC input resource paired with `nvEncMapInputResource`.
            unsafe {
                let _ = (self.api.unmap_input_resource)(self.encoder, self.mapped_ptr);
            }
        }
    }
}

/// Active Linux NVENC 12.2 hardware encoder session (H.264 / HEVC Annex-B).
pub(crate) struct NvencSession {
    api: Arc<NvencApi>,
    lease: CudaCtxLease,
    encoder: *mut c_void,
    input_buf: *mut c_void,
    input_fmt: u32,
    bs_buf: *mut c_void,
    cfg: MediaEncoderConfig,
    caps: NvencCodecCaps,
    enc_cfg_buf: AlignedBuf<SZ_ENC_CONFIG>,
    init_params_buf: AlignedBuf<SZ_INIT_PARAMS>,
    dmabuf_cache: Vec<CachedDmabufResource>,
    dmabuf_lru_seq: u64,
    roi: DamageRoiState,
    frame_idx: u32,
    gop_id: u32,
    force_idr: bool,
}

// SAFETY: every NVENC call pushes/pops the retained CUDA primary context on the calling thread,
// and `&mut self` guarantees exclusive access to the NVENC session handle.
unsafe impl Send for NvencSession {}

impl NvencSession {
    pub(crate) fn open(lease: CudaCtxLease, cfg: MediaEncoderConfig) -> Result<Self, String> {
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

        let api = load_nvenc_api()?;
        let _guard = lease.push()?;

        let mut open_params = AlignedBuf::<SZ_OPEN_SESSION_EX>::zeroed();
        open_params.write_u32(0, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
        open_params.write_u32(OFF_OPEN_DEVICE_TYPE, NV_ENC_DEVICE_TYPE_CUDA);
        open_params.write_ptr(OFF_OPEN_DEVICE, lease.raw_ctx());
        open_params.write_u32(OFF_OPEN_API_VERSION, NVENCAPI_VERSION_12_2);

        let mut encoder: *mut c_void = ptr::null_mut();
        // SAFETY: `open_params` is a valid NVENC 12.2 open-session struct referencing our live
        // primary CUDA context.
        let st = unsafe { (api.open_session_ex)(open_params.as_mut_ptr(), &mut encoder) };
        if st != NV_ENC_SUCCESS || encoder.is_null() {
            return Err(format!("nvEncOpenEncodeSessionEx failed with status {st}"));
        }

        let roi = DamageRoiState::new(cfg.codec_id, cfg.width, cfg.height);
        let mut sess = Self {
            api,
            lease,
            encoder,
            input_buf: ptr::null_mut(),
            input_fmt: 0,
            bs_buf: ptr::null_mut(),
            cfg: cfg.clone(),
            caps: NvencCodecCaps::default(),
            enc_cfg_buf: AlignedBuf::zeroed(),
            init_params_buf: AlignedBuf::zeroed(),
            dmabuf_cache: Vec::with_capacity(DMABUF_CACHE_MAX_ENTRIES),
            dmabuf_lru_seq: 0,
            roi,
            frame_idx: 0,
            gop_id: 0,
            force_idr: true,
        };

        sess.caps = NvencCodecCaps {
            intra_refresh: sess.query_cap(codec_guid, NV_ENC_CAPS_SUPPORT_INTRA_REFRESH) > 0,
            single_slice_intra_refresh: sess
                .query_cap(codec_guid, NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH)
                > 0,
        };

        // Query NVIDIA's preset defaults for ULTRA_LOW_LATENCY so internal tuning fields stay valid.
        let mut preset_cfg = AlignedBuf::<SZ_PRESET_CONFIG>::zeroed();
        preset_cfg.write_u32(0, NV_ENC_PRESET_CONFIG_VER);
        preset_cfg.write_u32(OFF_PRESET_CFG, NV_ENC_CONFIG_VER);
        // SAFETY: `sess.encoder` is open and `preset_cfg` matches `NV_ENC_PRESET_CONFIG`.
        let st = unsafe {
            (sess.api.get_preset_cfg_ex)(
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
        let st =
            unsafe { (sess.api.init_encoder)(sess.encoder, sess.init_params_buf.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(sess.format_err("nvEncInitializeEncoder", st));
        }

        // Create output bitstream buffer once.
        let mut create_bs = AlignedBuf::<SZ_CREATE_BS_BUF>::zeroed();
        create_bs.write_u32(0, NV_ENC_CREATE_BITSTREAM_BUFFER_VER);
        // SAFETY: `sess.encoder` is initialized and `create_bs` matches NVENC 12.2 struct.
        let st = unsafe { (sess.api.create_bs_buf)(sess.encoder, create_bs.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(sess.format_err("nvEncCreateBitstreamBuffer", st));
        }
        let bs_buf = create_bs.read_ptr(OFF_CBS_HANDLE);
        if bs_buf.is_null() {
            return Err("nvEncCreateBitstreamBuffer returned NULL handle".to_owned());
        }
        sess.bs_buf = bs_buf;
        Ok(sess)
    }

    fn query_cap(&self, codec_guid: Guid, cap_id: u32) -> i32 {
        let mut param = AlignedBuf::<SZ_CAPS_PARAM>::zeroed();
        param.write_u32(0, NV_ENC_CAPS_PARAM_VER);
        param.write_u32(OFF_CAPS_TO_QUERY, cap_id);
        let mut val: c_int = 0;
        // SAFETY: `self.encoder` is open and `param` matches NVENC 12.2 `NV_ENC_CAPS_PARAM`.
        let st = unsafe {
            (self.api.get_encode_caps)(self.encoder, codec_guid, param.as_mut_ptr(), &mut val)
        };
        if st == NV_ENC_SUCCESS {
            val
        } else {
            0
        }
    }

    fn apply_enc_cfg(&mut self, cfg: &MediaEncoderConfig) {
        apply_enc_cfg_into_buf(&mut self.enc_cfg_buf, cfg, self.caps);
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

        // SAFETY: `self.encoder` is initialized and `reconf` points to live `enc_cfg_buf`.
        let st = unsafe { (self.api.reconf_encoder)(self.encoder, reconf.as_mut_ptr()) };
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
                let _ = (self.api.destroy_input_buf)(self.encoder, self.input_buf);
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
        let st = unsafe { (self.api.create_input_buf)(self.encoder, create_in.as_mut_ptr()) };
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

    fn destroy_cached_dmabuf(&self, mut entry: CachedDmabufResource) {
        if !entry.registered_ptr.is_null() {
            // SAFETY: unregister NVENC handle BEFORE unregistering CUDA/EGL resources.
            unsafe {
                let _ = (self.api.unregister_resource)(self.encoder, entry.registered_ptr);
            }
            entry.registered_ptr = ptr::null_mut();
        }
        entry.egl_import.destroy_in_pushed_ctx();
        drop(entry._fd_keepalive);
    }

    /// Look up or register `dmabuf` inside our bounded LRU cache (caller holds pushed CUDA ctx).
    fn get_or_register_dmabuf(
        &mut self,
        dmabuf: &LinuxDmaBufFrame,
    ) -> Result<(*mut c_void, bool, u32), String> {
        let key = DmabufCacheKey::from_frame(dmabuf);
        self.dmabuf_lru_seq = self.dmabuf_lru_seq.wrapping_add(1);
        let seq = self.dmabuf_lru_seq;
        if let Some(entry) = self.dmabuf_cache.iter_mut().find(|e| e.key == key) {
            entry.last_used_seq = seq;
            return Ok((entry.registered_ptr, entry.is_array, entry.pitch));
        }

        // Import DMA-BUF via headless NVIDIA EGL + CUDA-EGL interop.
        let mut egl_import = CudaEglDmabufImport::import_in_pushed_ctx(&self.lease, dmabuf)?;
        let is_array = egl_import.frame.frame_type == CU_EGL_FRAME_TYPE_ARRAY;
        let pitch = if is_array { 0 } else { egl_import.frame.pitch };

        let mut reg = AlignedBuf::<SZ_REGISTER_RESOURCE>::zeroed();
        reg.write_u32(0, NV_ENC_REGISTER_RESOURCE_VER);
        reg.write_u32(
            OFF_REG_RESOURCE_TYPE,
            if is_array {
                NV_ENC_INPUT_RESOURCE_TYPE_CUDAARRAY
            } else {
                NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR
            },
        );
        reg.write_u32(OFF_REG_WIDTH, u32::from(dmabuf.width));
        reg.write_u32(OFF_REG_HEIGHT, u32::from(dmabuf.height));
        reg.write_u32(OFF_REG_PITCH, pitch);
        reg.write_ptr(OFF_REG_RESOURCE_PTR, egl_import.frame.planes[0]);
        reg.write_u32(OFF_REG_BUFFER_FORMAT, egl_import.nvenc_fmt);
        reg.write_u32(OFF_REG_BUFFER_USAGE, NV_ENC_INPUT_IMAGE);

        // SAFETY: `self.encoder` is initialized and `egl_import` holds a live CUDA array/deviceptr.
        let st = unsafe { (self.api.register_resource)(self.encoder, reg.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            egl_import.destroy_in_pushed_ctx();
            return Err(self.format_err("nvEncRegisterResource(DmaBuf)", st));
        }
        let registered_ptr = reg.read_ptr(OFF_REG_REGISTERED_HANDLE);
        if registered_ptr.is_null() {
            egl_import.destroy_in_pushed_ctx();
            return Err("nvEncRegisterResource(DmaBuf) returned NULL handle".to_owned());
        }

        if self.dmabuf_cache.len() >= DMABUF_CACHE_MAX_ENTRIES {
            let seqs: Vec<u64> = self.dmabuf_cache.iter().map(|e| e.last_used_seq).collect();
            if let Some(evict_idx) = select_lru_evict_idx(&seqs) {
                let evicted = self.dmabuf_cache.swap_remove(evict_idx);
                self.destroy_cached_dmabuf(evicted);
            }
        }

        self.dmabuf_cache.push(CachedDmabufResource {
            key,
            _fd_keepalive: Arc::clone(&dmabuf.fd),
            egl_import,
            registered_ptr,
            is_array,
            pitch,
            last_used_seq: seq,
        });
        Ok((registered_ptr, is_array, pitch))
    }

    pub(crate) fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
        let (fw, fh) = frame.size();
        if fw != self.cfg.width || fh != self.cfg.height {
            return Err(format!(
                "NVENC input size {fw}x{fh} != configured {}x{}",
                self.cfg.width, self.cfg.height
            ));
        }

        let _guard = self.lease.push()?;
        let is_forced_idr = self.force_idr || self.frame_idx == 0;

        match frame {
            MediaFrameInput::DmaBuf(dmabuf) => {
                let (registered_ptr, is_array, pitch) = self.get_or_register_dmabuf(dmabuf)?;

                let mut map = AlignedBuf::<SZ_MAP_INPUT_RESOURCE>::zeroed();
                map.write_u32(0, NV_ENC_MAP_INPUT_RESOURCE_VER);
                map.write_ptr(OFF_MAP_REGISTERED_HANDLE, registered_ptr);
                // SAFETY: `registered_ptr` is cached and owned by `self.encoder`.
                let st = unsafe { (self.api.map_input_resource)(self.encoder, map.as_mut_ptr()) };
                if st != NV_ENC_SUCCESS {
                    return Err(self.format_err("nvEncMapInputResource", st));
                }
                let mapped_ptr = map.read_ptr(OFF_MAP_MAPPED_HANDLE);
                let mapped_fmt = map.read_u32(OFF_MAP_MAPPED_FMT);
                if mapped_ptr.is_null() {
                    return Err("nvEncMapInputResource returned NULL mappedResource".to_owned());
                }
                let _unmap_guard = MappedResourceGuard {
                    api: Arc::clone(&self.api),
                    encoder: self.encoder,
                    mapped_ptr,
                };

                let qp_map = self.roi.update(&dmabuf.damage_rects, is_forced_idr);
                let dst_pitch = if is_array {
                    usize::from(fw) * 4
                } else {
                    pitch as usize
                };
                let pic = build_pic_params(NvencPicSpec {
                    width: fw,
                    height: fh,
                    dst_pitch,
                    is_forced_idr,
                    frame_idx: self.frame_idx,
                    pts_us: dmabuf.pts_us,
                    target_fps: self.cfg.target_fps,
                    input_buf: mapped_ptr,
                    bs_buf: self.bs_buf,
                    buf_fmt: mapped_fmt,
                    qp_delta_map: qp_map,
                });
                self.submit_and_lock_bitstream(pic, is_forced_idr, dmabuf.pts_us)
            }
            MediaFrameInput::BgraCpu { .. } | MediaFrameInput::Nv12Cpu { .. } => {
                let want_fmt = match frame {
                    MediaFrameInput::BgraCpu { .. } => NV_ENC_BUFFER_FORMAT_ARGB,
                    MediaFrameInput::Nv12Cpu { .. } => NV_ENC_BUFFER_FORMAT_NV12,
                    MediaFrameInput::DmaBuf(_) => unreachable!(),
                };
                self.ensure_input_buffer(want_fmt)?;

                // Lock NVENC input buffer and copy frame planes cleanly row-by-row.
                let mut lock_in = AlignedBuf::<SZ_LOCK_INPUT_BUF>::zeroed();
                lock_in.write_u32(0, NV_ENC_LOCK_INPUT_BUFFER_VER);
                lock_in.write_ptr(OFF_LIN_HANDLE, self.input_buf);
                // SAFETY: `self.input_buf` is owned by `self.encoder`.
                let st = unsafe { (self.api.lock_input_buf)(self.encoder, lock_in.as_mut_ptr()) };
                if st != NV_ENC_SUCCESS {
                    return Err(self.format_err("nvEncLockInputBuffer", st));
                }
                let dst_ptr = lock_in.read_ptr(OFF_LIN_DATA_PTR).cast::<u8>();
                let dst_pitch = lock_in.read_u32(OFF_LIN_PITCH) as usize;

                let copy_res = copy_frame_into_nvenc(frame, dst_ptr, dst_pitch);
                // SAFETY: always unlock input buffer paired with the lock above, even on copy error.
                let unlock_st =
                    unsafe { (self.api.unlock_input_buf)(self.encoder, self.input_buf) };
                copy_res?;
                if unlock_st != NV_ENC_SUCCESS {
                    return Err(self.format_err("nvEncUnlockInputBuffer", unlock_st));
                }

                if is_forced_idr {
                    self.roi.reset();
                }
                let pic = build_pic_params(NvencPicSpec {
                    width: fw,
                    height: fh,
                    dst_pitch,
                    is_forced_idr,
                    frame_idx: self.frame_idx,
                    pts_us: frame.pts_us(),
                    target_fps: self.cfg.target_fps,
                    input_buf: self.input_buf,
                    bs_buf: self.bs_buf,
                    buf_fmt: want_fmt,
                    qp_delta_map: None,
                });
                self.submit_and_lock_bitstream(pic, is_forced_idr, frame.pts_us())
            }
        }
    }

    fn submit_and_lock_bitstream(
        &mut self,
        mut pic: AlignedBuf<SZ_PIC_PARAMS>,
        is_forced_idr: bool,
        pts_us: u64,
    ) -> Result<Vec<EncodedUnit>, String> {
        // SAFETY: `pic` references our valid input and bitstream buffers (and live `roi.qp_deltas`).
        let st = unsafe { (self.api.encode_picture)(self.encoder, pic.as_mut_ptr()) };
        if st != NV_ENC_SUCCESS {
            return Err(self.format_err("nvEncEncodePicture", st));
        }

        // Lock output bitstream and copy Annex-B NAL payload.
        let mut lock_bs = AlignedBuf::<SZ_LOCK_BS>::zeroed();
        lock_bs.write_u32(0, NV_ENC_LOCK_BITSTREAM_VER);
        lock_bs.write_ptr(OFF_LBS_HANDLE, self.bs_buf);
        // SAFETY: `self.bs_buf` holds the synchronously encoded picture from `nvEncEncodePicture`.
        let st = unsafe { (self.api.lock_bs)(self.encoder, lock_bs.as_mut_ptr()) };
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
        let _ = unsafe { (self.api.unlock_bs)(self.encoder, self.bs_buf) };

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
            pts_us,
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
            let p = (self.api.get_last_error_str)(self.encoder);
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
        // Unregister every cached DMA-BUF NVENC handle and CUDA/EGL import BEFORE destroying the
        // NVENC session or releasing the CUDA primary context.
        let cached = std::mem::take(&mut self.dmabuf_cache);
        for entry in cached {
            self.destroy_cached_dmabuf(entry);
        }
        // SAFETY: tearing down NVENC resources in reverse creation order before releasing CUDA ctx.
        unsafe {
            if !self.bs_buf.is_null() {
                let _ = (self.api.destroy_bs_buf)(self.encoder, self.bs_buf);
                self.bs_buf = ptr::null_mut();
            }
            if !self.input_buf.is_null() {
                let _ = (self.api.destroy_input_buf)(self.encoder, self.input_buf);
                self.input_buf = ptr::null_mut();
            }
            if !self.encoder.is_null() {
                let _ = (self.api.destroy_encoder)(self.encoder);
                self.encoder = ptr::null_mut();
            }
        }
    }
}

/// Compute `(intraRefreshPeriod, intraRefreshCnt)` from `max_gop_frames`, enforcing NVENC's
/// contract `intraRefreshCnt < intraRefreshPeriod` so rolling intra-refresh sweeps smoothly
/// across `~25%` of each refresh interval without emitting periodic IDR bitrate spikes.
#[must_use]
fn intra_refresh_schedule(max_gop_frames: u32) -> (u32, u32) {
    let period = max_gop_frames.max(60);
    let cnt = (period / 4).clamp(15, 60).min(period.saturating_sub(1));
    (period, cnt)
}

fn apply_enc_cfg_into_buf(
    enc_cfg_buf: &mut AlignedBuf<SZ_ENC_CONFIG>,
    cfg: &MediaEncoderConfig,
    caps: NvencCodecCaps,
) {
    let bps = cfg.bitrate_kbps.saturating_mul(1_000).max(250_000);
    let fps = u32::from(cfg.target_fps.max(1));
    let vbv = (bps / fps).max(32_000);
    let (ir_period, ir_cnt) = intra_refresh_schedule(cfg.max_gop_frames);

    enc_cfg_buf.write_u32(0, NV_ENC_CONFIG_VER);
    enc_cfg_buf.write_u32(OFF_CFG_GOP_LENGTH, NVENC_INFINITE_GOPLENGTH);
    enc_cfg_buf.write_u32(OFF_CFG_FRAME_INTERVAL_P, 1);

    let rc = OFF_CFG_RC_PARAMS;
    enc_cfg_buf.write_u32(rc + OFF_RC_MODE, NV_ENC_PARAMS_RC_CBR);
    enc_cfg_buf.write_u32(rc + OFF_RC_AVG_BITRATE, bps);
    enc_cfg_buf.write_u32(rc + OFF_RC_MAX_BITRATE, bps);
    enc_cfg_buf.write_u32(rc + OFF_RC_VBV_BUF_SIZE, vbv);
    enc_cfg_buf.write_u32(rc + OFF_RC_VBV_INIT_DELAY, vbv);
    // Signal zero reordering delay (`num_reorder_frames = 0`) so hardware decoders such as
    // VideoToolbox emit frames immediately with zero DPB buffering delay, and enable Spatial AQ
    // (`enableAQ = 1`, `aqStrength = 8`) so the ASIC lowers QP on crisp text/UI edges at 0 CPU.
    enc_cfg_buf.or_u32(
        rc + OFF_RC_FLAGS,
        MASK_RC_ZERO_REORDER_DELAY | MASK_RC_ENABLE_AQ,
    );
    enc_cfg_buf.set_masked_u32(
        rc + OFF_RC_FLAGS,
        MASK_RC_AQ_STRENGTH,
        NVENC_SPATIAL_AQ_STRENGTH << SHIFT_RC_AQ_STRENGTH,
    );
    // Enable `NV_ENC_QP_MAP_DELTA` so partial `SPA_META_VideoDamage` frames can steer per-CTB/MB
    // QP deltas cleanly while full-screen / no-damage frames pass `qpDeltaMap = NULL`.
    enc_cfg_buf.write_u32(rc + OFF_RC_QP_MAP_MODE, NV_ENC_QP_MAP_DELTA);

    let cc = OFF_CFG_CODEC_CONFIG;
    match cfg.codec_id {
        CodecId::H264AnnexB => {
            enc_cfg_buf.or_u32(cc + OFF_H264_FLAGS0, MASK_H264_REPEAT_SPSPPS);
            enc_cfg_buf.write_u32(cc + OFF_H264_IDR_PERIOD, NVENC_INFINITE_GOPLENGTH);
            enc_cfg_buf.write_u32(cc + OFF_H264_SLICE_MODE, 0);
            enc_cfg_buf.write_u32(cc + OFF_H264_SLICE_MODE_DATA, 0);
            enc_cfg_buf.write_u32(cc + OFF_H264_VUI_BS_RESTRICTION, 1);
            if caps.intra_refresh {
                enc_cfg_buf.or_u32(cc + OFF_H264_FLAGS0, MASK_H264_ENABLE_INTRA_REFRESH);
                if caps.single_slice_intra_refresh {
                    enc_cfg_buf.or_u32(cc + OFF_H264_FLAGS0, MASK_H264_SINGLE_SLICE_INTRA_REFRESH);
                }
                enc_cfg_buf.write_u32(cc + OFF_H264_INTRA_REFRESH_PERIOD, ir_period);
                enc_cfg_buf.write_u32(cc + OFF_H264_INTRA_REFRESH_CNT, ir_cnt);
            }
        }
        CodecId::HevcAnnexB => {
            enc_cfg_buf.or_u32(cc + OFF_HEVC_FLAGS4, MASK_HEVC_REPEAT_SPSPPS);
            enc_cfg_buf.write_u32(cc + OFF_HEVC_IDR_PERIOD, NVENC_INFINITE_GOPLENGTH);
            enc_cfg_buf.write_u32(cc + OFF_HEVC_SLICE_MODE, 0);
            enc_cfg_buf.write_u32(cc + OFF_HEVC_SLICE_MODE_DATA, 0);
            enc_cfg_buf.write_u32(cc + OFF_HEVC_VUI_BS_RESTRICTION, 1);
            if caps.intra_refresh {
                enc_cfg_buf.or_u32(cc + OFF_HEVC_FLAGS4, MASK_HEVC_ENABLE_INTRA_REFRESH);
                if caps.single_slice_intra_refresh {
                    enc_cfg_buf.or_u32(cc + OFF_HEVC_FLAGS4, MASK_HEVC_SINGLE_SLICE_INTRA_REFRESH);
                }
                enc_cfg_buf.write_u32(cc + OFF_HEVC_INTRA_REFRESH_PERIOD, ir_period);
                enc_cfg_buf.write_u32(cc + OFF_HEVC_INTRA_REFRESH_CNT, ir_cnt);
            }
        }
        _ => {}
    }
}

struct NvencPicSpec<'a> {
    width: u16,
    height: u16,
    dst_pitch: usize,
    is_forced_idr: bool,
    frame_idx: u32,
    pts_us: u64,
    target_fps: u16,
    input_buf: *mut c_void,
    bs_buf: *mut c_void,
    buf_fmt: u32,
    qp_delta_map: Option<&'a [i8]>,
}

fn build_pic_params(spec: NvencPicSpec<'_>) -> AlignedBuf<SZ_PIC_PARAMS> {
    let mut pic = AlignedBuf::<SZ_PIC_PARAMS>::zeroed();
    pic.write_u32(0, NV_ENC_PIC_PARAMS_VER);
    pic.write_u32(OFF_PIC_WIDTH, u32::from(spec.width));
    pic.write_u32(OFF_PIC_HEIGHT, u32::from(spec.height));
    // Pass the locked byte pitch returned by `nvEncLockInputBuffer` (never pixel width `width`).
    pic.write_u32(OFF_PIC_PITCH, spec.dst_pitch as u32);
    if spec.is_forced_idr {
        pic.write_u32(
            OFF_PIC_FLAGS,
            NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS,
        );
    }
    pic.write_u32(OFF_PIC_FRAME_IDX, spec.frame_idx);
    pic.write_u64(OFF_PIC_TIMESTAMP, spec.pts_us);
    pic.write_u64(
        OFF_PIC_DURATION,
        1_000_000u64 / u64::from(spec.target_fps.max(1)),
    );
    pic.write_ptr(OFF_PIC_INPUT_BUF, spec.input_buf);
    pic.write_ptr(OFF_PIC_OUTPUT_BS, spec.bs_buf);
    pic.write_u32(OFF_PIC_BUF_FMT, spec.buf_fmt);
    pic.write_u32(OFF_PIC_STRUCT, NV_ENC_PIC_STRUCT_FRAME);
    if let Some(map) = spec.qp_delta_map {
        if !map.is_empty() {
            pic.write_ptr(OFF_PIC_QP_DELTA_MAP, map.as_ptr().cast_mut().cast());
            pic.write_u32(OFF_PIC_QP_DELTA_MAP_SIZE, map.len() as u32);
        }
    }
    pic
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
            // SAFETY: NVENC NV12 UV plane immediately follows `h * dst_pitch` bytes of Y plane.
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
        MediaFrameInput::DmaBuf(_) => {
            Err("DmaBuf frames use zero-copy EGL/CUDA registration, not CPU lock copy".to_owned())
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
        assert_eq!(NV_ENC_CAPS_PARAM_VER, 0x7201_000c);
        assert_eq!(NV_ENC_PRESET_CONFIG_VER, 0xf205_000c);
        assert_eq!(NV_ENC_CONFIG_VER, 0xf209_000c);
        assert_eq!(NV_ENC_INITIALIZE_PARAMS_VER, 0xf207_000c);
        assert_eq!(NV_ENC_RECONFIGURE_PARAMS_VER, 0xf202_000c);
        assert_eq!(NV_ENC_CREATE_INPUT_BUFFER_VER, 0x7202_000c);
        assert_eq!(NV_ENC_CREATE_BITSTREAM_BUFFER_VER, 0x7201_000c);
        assert_eq!(NV_ENC_LOCK_INPUT_BUFFER_VER, 0x7201_000c);
        assert_eq!(NV_ENC_REGISTER_RESOURCE_VER, 0x7205_000c);
        assert_eq!(NV_ENC_MAP_INPUT_RESOURCE_VER, 0x7204_000c);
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

    #[test]
    fn nvenc_enc_cfg_sets_spatial_aq_intra_refresh_and_zero_reorder_delay_for_h264_and_hevc() {
        let full_caps = NvencCodecCaps {
            intra_refresh: true,
            single_slice_intra_refresh: true,
        };
        // Seed a non-zero preset `aqStrength` (e.g. 15) to verify `set_masked_u32` replaces the
        // 4-bit field cleanly instead of ORing into stale preset bits.
        let mut h264_buf = AlignedBuf::<SZ_ENC_CONFIG>::zeroed();
        h264_buf.write_u32(
            OFF_CFG_RC_PARAMS + OFF_RC_FLAGS,
            0xf << SHIFT_RC_AQ_STRENGTH,
        );
        apply_enc_cfg_into_buf(
            &mut h264_buf,
            &MediaEncoderConfig {
                codec_id: CodecId::H264AnnexB,
                width: 1920,
                height: 1080,
                target_fps: 60,
                bitrate_kbps: 12_000,
                max_gop_frames: 120,
                ..MediaEncoderConfig::default()
            },
            full_caps,
        );
        let h264_rc = h264_buf.read_u32(OFF_CFG_RC_PARAMS + OFF_RC_FLAGS);
        assert_ne!(
            h264_rc & MASK_RC_ZERO_REORDER_DELAY,
            0,
            "H.264 NV_ENC_RC_PARAMS::zeroReorderDelay must be set"
        );
        assert_ne!(
            h264_rc & MASK_RC_ENABLE_AQ,
            0,
            "H.264 NV_ENC_RC_PARAMS::enableAQ must be set"
        );
        assert_eq!(
            (h264_rc & MASK_RC_AQ_STRENGTH) >> SHIFT_RC_AQ_STRENGTH,
            NVENC_SPATIAL_AQ_STRENGTH,
            "H.264 aqStrength must be exact 4-bit value 8"
        );
        let h264_flags0 = h264_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_FLAGS0);
        assert_ne!(h264_flags0 & MASK_H264_ENABLE_INTRA_REFRESH, 0);
        assert_ne!(h264_flags0 & MASK_H264_SINGLE_SLICE_INTRA_REFRESH, 0);
        assert_eq!(
            h264_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_INTRA_REFRESH_PERIOD),
            120
        );
        assert_eq!(
            h264_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_INTRA_REFRESH_CNT),
            30
        );
        assert_eq!(
            h264_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_H264_VUI_BS_RESTRICTION),
            1,
            "H.264 h264VUIParameters.bitstreamRestrictionFlag must be 1"
        );

        let mut hevc_buf = AlignedBuf::<SZ_ENC_CONFIG>::zeroed();
        apply_enc_cfg_into_buf(
            &mut hevc_buf,
            &MediaEncoderConfig {
                codec_id: CodecId::HevcAnnexB,
                width: 2560,
                height: 1440,
                target_fps: 60,
                bitrate_kbps: 16_000,
                max_gop_frames: 120,
                ..MediaEncoderConfig::default()
            },
            full_caps,
        );
        let hevc_rc = hevc_buf.read_u32(OFF_CFG_RC_PARAMS + OFF_RC_FLAGS);
        assert_ne!(hevc_rc & MASK_RC_ZERO_REORDER_DELAY, 0);
        assert_ne!(hevc_rc & MASK_RC_ENABLE_AQ, 0);
        assert_eq!(
            (hevc_rc & MASK_RC_AQ_STRENGTH) >> SHIFT_RC_AQ_STRENGTH,
            NVENC_SPATIAL_AQ_STRENGTH
        );
        let hevc_flags4 = hevc_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_FLAGS4);
        assert_ne!(hevc_flags4 & MASK_HEVC_ENABLE_INTRA_REFRESH, 0);
        assert_ne!(hevc_flags4 & MASK_HEVC_SINGLE_SLICE_INTRA_REFRESH, 0);
        assert_eq!(
            hevc_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_INTRA_REFRESH_PERIOD),
            120
        );
        assert_eq!(
            hevc_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_INTRA_REFRESH_CNT),
            30
        );
        assert_eq!(
            hevc_buf.read_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_VUI_BS_RESTRICTION),
            1,
            "HEVC hevcVUIParameters.bitstreamRestrictionFlag must be 1"
        );

        // When hardware caps report no intra-refresh support, leave intra-refresh bits clear.
        let mut no_ir = AlignedBuf::<SZ_ENC_CONFIG>::zeroed();
        apply_enc_cfg_into_buf(
            &mut no_ir,
            &MediaEncoderConfig {
                codec_id: CodecId::HevcAnnexB,
                ..MediaEncoderConfig::default()
            },
            NvencCodecCaps::default(),
        );
        assert_eq!(
            no_ir.read_u32(OFF_CFG_CODEC_CONFIG + OFF_HEVC_FLAGS4)
                & (MASK_HEVC_ENABLE_INTRA_REFRESH | MASK_HEVC_SINGLE_SLICE_INTRA_REFRESH),
            0
        );
    }

    #[test]
    fn intra_refresh_schedule_always_keeps_count_strictly_below_period() {
        for gop in [0, 1, 10, 60, 120, 240, 600] {
            let (period, cnt) = intra_refresh_schedule(gop);
            assert!(period >= 60, "period={period} for gop={gop}");
            assert!(
                cnt >= 15 && cnt < period,
                "cnt={cnt} must satisfy 15 <= cnt < period ({period}) for gop={gop}"
            );
        }
    }

    #[test]
    fn nvenc_pic_params_uses_locked_byte_pitch_and_optional_qp_delta_map() {
        let map = [-3i8, 2, -4, 2];
        let pic = build_pic_params(NvencPicSpec {
            width: 1920,
            height: 1080,
            dst_pitch: 8192,
            is_forced_idr: true,
            frame_idx: 7,
            pts_us: 123_456,
            target_fps: 60,
            input_buf: ptr::null_mut(),
            bs_buf: ptr::null_mut(),
            buf_fmt: NV_ENC_BUFFER_FORMAT_ARGB,
            qp_delta_map: Some(&map),
        });
        assert_eq!(pic.read_u32(OFF_PIC_WIDTH), 1920);
        assert_eq!(pic.read_u32(OFF_PIC_HEIGHT), 1080);
        assert_eq!(
            pic.read_u32(OFF_PIC_PITCH),
            8192,
            "OFF_PIC_PITCH must carry locked byte pitch (8192), not pixel width (1920)"
        );
        assert_eq!(
            pic.read_ptr(OFF_PIC_QP_DELTA_MAP),
            map.as_ptr().cast_mut().cast()
        );
        assert_eq!(pic.read_u32(OFF_PIC_QP_DELTA_MAP_SIZE), 4);

        let pic_none = build_pic_params(NvencPicSpec {
            width: 1920,
            height: 1080,
            dst_pitch: 7680,
            is_forced_idr: false,
            frame_idx: 8,
            pts_us: 140_000,
            target_fps: 60,
            input_buf: ptr::null_mut(),
            bs_buf: ptr::null_mut(),
            buf_fmt: NV_ENC_BUFFER_FORMAT_ARGB,
            qp_delta_map: None,
        });
        assert!(pic_none.read_ptr(OFF_PIC_QP_DELTA_MAP).is_null());
        assert_eq!(pic_none.read_u32(OFF_PIC_QP_DELTA_MAP_SIZE), 0);
    }

    #[test]
    fn damage_roi_state_tracks_active_settled_static_and_bypasses_fullscreen_and_idr() {
        // 1920x1080 HEVC -> 60x34 CTBs (32x32).
        let mut roi = DamageRoiState::new(CodecId::HevcAnnexB, 1920, 1080);
        assert_eq!((roi.cols, roi.rows), (60, 34));

        // 1. Forced IDR always resets & returns None.
        assert!(roi
            .update(
                &[DamageRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64
                }],
                true
            )
            .is_none());

        // 2. Partial damage (top-left 64x64 -> 2x2 CTBs) gets ROI_QP_DELTA_ACTIVE (-3), rest +2.
        let m1 = roi
            .update(
                &[DamageRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                }],
                false,
            )
            .expect("partial damage emits qpDeltaMap");
        assert_eq!(m1.len(), 60 * 34);
        assert_eq!(m1[0], ROI_QP_DELTA_ACTIVE);
        assert_eq!(m1[1], ROI_QP_DELTA_ACTIVE);
        assert_eq!(m1[60], ROI_QP_DELTA_ACTIVE);
        assert_eq!(m1[2], ROI_QP_DELTA_STATIC);

        // 3. Next frame damages a different rect -> previous (0,0) block enters settled (-4)!
        let m2 = roi
            .update(
                &[DamageRect {
                    x: 1024,
                    y: 512,
                    width: 64,
                    height: 64,
                }],
                false,
            )
            .expect("second partial damage");
        assert_eq!(m2[0], ROI_QP_DELTA_SETTLED);
        assert_eq!(m2[16 * 60 + 32], ROI_QP_DELTA_ACTIVE);
        assert_eq!(m2[2], ROI_QP_DELTA_STATIC);

        // 4. After > ROI_SETTLED_FRAMES undamaged frames, block 0 returns to static (+2).
        for _ in 0..ROI_SETTLED_FRAMES {
            let _ = roi.update(
                &[DamageRect {
                    x: 1024,
                    y: 512,
                    width: 32,
                    height: 32,
                }],
                false,
            );
        }
        let m_late = roi
            .update(
                &[DamageRect {
                    x: 1024,
                    y: 512,
                    width: 32,
                    height: 32,
                }],
                false,
            )
            .expect("late partial damage");
        assert_eq!(m_late[0], ROI_QP_DELTA_STATIC);

        // 5. Full-screen damage (>= 75% of blocks) bypasses explicit QP map so Spatial AQ drives.
        assert!(roi
            .update(
                &[DamageRect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                }],
                false
            )
            .is_none());

        // 6. H.264 uses 16x16 MB grid.
        let h264_roi = DamageRoiState::new(CodecId::H264AnnexB, 1920, 1080);
        assert_eq!((h264_roi.cols, h264_roi.rows), (120, 68));
    }

    #[test]
    fn dmabuf_lru_eviction_selects_oldest_sequence() {
        assert_eq!(select_lru_evict_idx(&[]), None);
        assert_eq!(select_lru_evict_idx(&[42]), Some(0));
        assert_eq!(select_lru_evict_idx(&[10, 3, 25, 7]), Some(1));
    }
}
