//! NVIDIA Video Codec SDK 12.2 (`nvEncodeAPI.h`) ABI constants, GUIDs, struct sizes/offsets,
//! and bounds-checked 8-byte-aligned struct buffer for `nvenc_ffi` (`#[cfg(target_os = "linux")]`).

use std::ffi::c_void;

pub(crate) const NVENCAPI_MAJOR_VERSION: u32 = 12;
pub(crate) const NVENCAPI_MINOR_VERSION: u32 = 2;
pub(crate) const NVENCAPI_VERSION_12_2: u32 =
    NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

pub(crate) const fn nvenc_struct_ver(ver: u32, hi_bit: bool) -> u32 {
    NVENCAPI_VERSION_12_2 | (ver << 16) | (0x7 << 28) | if hi_bit { 1 << 31 } else { 0 }
}

pub(crate) const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvenc_struct_ver(2, false);
pub(crate) const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvenc_struct_ver(1, false);
pub(crate) const NV_ENC_CAPS_PARAM_VER: u32 = nvenc_struct_ver(1, false);
pub(crate) const NV_ENC_PRESET_CONFIG_VER: u32 = nvenc_struct_ver(5, true);
pub(crate) const NV_ENC_CONFIG_VER: u32 = nvenc_struct_ver(9, true);
pub(crate) const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nvenc_struct_ver(7, true);
pub(crate) const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = nvenc_struct_ver(2, true);
pub(crate) const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = nvenc_struct_ver(2, false);
pub(crate) const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvenc_struct_ver(1, false);
pub(crate) const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = nvenc_struct_ver(1, false);
pub(crate) const NV_ENC_REGISTER_RESOURCE_VER: u32 = nvenc_struct_ver(5, false);
pub(crate) const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = nvenc_struct_ver(4, false);
pub(crate) const NV_ENC_PIC_PARAMS_VER: u32 = nvenc_struct_ver(7, true);
pub(crate) const NV_ENC_LOCK_BITSTREAM_VER: u32 = nvenc_struct_ver(2, true);

pub(crate) const NV_ENC_SUCCESS: i32 = 0;
pub(crate) const NV_ENC_DEVICE_TYPE_CUDA: u32 = 1;
pub(crate) const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
pub(crate) const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
pub(crate) const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
pub(crate) const NV_ENC_BUFFER_FORMAT_ABGR: u32 = 0x1000_0000;
pub(crate) const NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR: u32 = 1;
pub(crate) const NV_ENC_INPUT_RESOURCE_TYPE_CUDAARRAY: u32 = 2;
pub(crate) const NV_ENC_INPUT_IMAGE: u32 = 0;
pub(crate) const NV_ENC_PARAMS_RC_CBR: u32 = 0x2;
pub(crate) const NV_ENC_QP_MAP_DELTA: u32 = 2;
pub(crate) const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
pub(crate) const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
pub(crate) const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
pub(crate) const NV_ENC_PIC_TYPE_I: u32 = 0x02;
pub(crate) const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
pub(crate) const NVENC_INFINITE_GOPLENGTH: u32 = 0xffff_ffff;
pub(crate) const NV_ENC_CAPS_SUPPORT_INTRA_REFRESH: u32 = 25;
pub(crate) const NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH: u32 = 50;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Guid {
    pub(crate) data1: u32,
    pub(crate) data2: u16,
    pub(crate) data3: u16,
    pub(crate) data4: [u8; 8],
}

pub(crate) const NV_ENC_CODEC_H264_GUID: Guid = Guid {
    data1: 0x6bc8_2762,
    data2: 0x4e63,
    data3: 0x4ca4,
    data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};

pub(crate) const NV_ENC_CODEC_HEVC_GUID: Guid = Guid {
    data1: 0x790c_dc88,
    data2: 0x4522,
    data3: 0x4d7b,
    data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};

/// `NV_ENC_PRESET_P2_GUID`: ultra-low-latency speed with clean desktop text.
pub(crate) const NV_ENC_PRESET_P2_GUID: Guid = Guid {
    data1: 0xf581_cfb8,
    data2: 0x88d6,
    data3: 0x4381,
    data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};

// Exact byte sizes & offsets verified by C compiler probe against nvEncodeAPI.h 12.2 on x86_64.
pub(crate) const SZ_FN_LIST: usize = 2552;
pub(crate) const OFF_FN_GET_ENCODE_CAPS: usize = 64;
pub(crate) const OFF_FN_INITIALIZE_ENCODER: usize = 96;
pub(crate) const OFF_FN_CREATE_INPUT_BUFFER: usize = 104;
pub(crate) const OFF_FN_DESTROY_INPUT_BUFFER: usize = 112;
pub(crate) const OFF_FN_CREATE_BITSTREAM_BUFFER: usize = 120;
pub(crate) const OFF_FN_DESTROY_BITSTREAM_BUFFER: usize = 128;
pub(crate) const OFF_FN_ENCODE_PICTURE: usize = 136;
pub(crate) const OFF_FN_LOCK_BITSTREAM: usize = 144;
pub(crate) const OFF_FN_UNLOCK_BITSTREAM: usize = 152;
pub(crate) const OFF_FN_LOCK_INPUT_BUFFER: usize = 160;
pub(crate) const OFF_FN_UNLOCK_INPUT_BUFFER: usize = 168;
pub(crate) const OFF_FN_MAP_INPUT_RESOURCE: usize = 208;
pub(crate) const OFF_FN_UNMAP_INPUT_RESOURCE: usize = 216;
pub(crate) const OFF_FN_DESTROY_ENCODER: usize = 224;
pub(crate) const OFF_FN_OPEN_ENCODE_SESSION_EX: usize = 240;
pub(crate) const OFF_FN_REGISTER_RESOURCE: usize = 248;
pub(crate) const OFF_FN_UNREGISTER_RESOURCE: usize = 256;
pub(crate) const OFF_FN_RECONFIGURE_ENCODER: usize = 264;
pub(crate) const OFF_FN_GET_LAST_ERROR_STRING: usize = 304;
pub(crate) const OFF_FN_GET_ENCODE_PRESET_CONFIG_EX: usize = 320;

pub(crate) const SZ_OPEN_SESSION_EX: usize = 1552;
pub(crate) const OFF_OPEN_DEVICE_TYPE: usize = 4;
pub(crate) const OFF_OPEN_DEVICE: usize = 8;
pub(crate) const OFF_OPEN_API_VERSION: usize = 24;

pub(crate) const SZ_CAPS_PARAM: usize = 256;
pub(crate) const OFF_CAPS_TO_QUERY: usize = 4;

pub(crate) const SZ_PRESET_CONFIG: usize = 5128;
pub(crate) const OFF_PRESET_CFG: usize = 8;

pub(crate) const SZ_ENC_CONFIG: usize = 3584;
pub(crate) const OFF_CFG_GOP_LENGTH: usize = 20;
pub(crate) const OFF_CFG_FRAME_INTERVAL_P: usize = 24;
pub(crate) const OFF_CFG_RC_PARAMS: usize = 40;
pub(crate) const OFF_RC_MODE: usize = 4;
pub(crate) const OFF_RC_AVG_BITRATE: usize = 20;
pub(crate) const OFF_RC_MAX_BITRATE: usize = 24;
pub(crate) const OFF_RC_VBV_BUF_SIZE: usize = 28;
pub(crate) const OFF_RC_VBV_INIT_DELAY: usize = 32;
pub(crate) const OFF_RC_FLAGS: usize = 36;
pub(crate) const OFF_RC_QP_MAP_MODE: usize = 96;
pub(crate) const MASK_RC_ENABLE_AQ: u32 = 0x0000_0008;
pub(crate) const MASK_RC_ZERO_REORDER_DELAY: u32 = 0x0000_0200;
pub(crate) const MASK_RC_AQ_STRENGTH: u32 = 0x0000_f000;
pub(crate) const SHIFT_RC_AQ_STRENGTH: u32 = 12;
pub(crate) const OFF_CFG_CODEC_CONFIG: usize = 168;
pub(crate) const OFF_H264_FLAGS0: usize = 0;
pub(crate) const MASK_H264_ENABLE_INTRA_REFRESH: u32 = 0x0000_0400;
pub(crate) const MASK_H264_REPEAT_SPSPPS: u32 = 0x0000_1000;
pub(crate) const MASK_H264_SINGLE_SLICE_INTRA_REFRESH: u32 = 0x0010_0000;
pub(crate) const OFF_H264_IDR_PERIOD: usize = 8;
pub(crate) const OFF_H264_INTRA_REFRESH_PERIOD: usize = 52;
pub(crate) const OFF_H264_INTRA_REFRESH_CNT: usize = 56;
pub(crate) const OFF_H264_SLICE_MODE: usize = 64;
pub(crate) const OFF_H264_SLICE_MODE_DATA: usize = 68;
pub(crate) const OFF_H264_VUI_BS_RESTRICTION: usize = 120;
pub(crate) const OFF_HEVC_FLAGS4: usize = 16;
pub(crate) const MASK_HEVC_REPEAT_SPSPPS: u32 = 0x0000_0080;
pub(crate) const MASK_HEVC_ENABLE_INTRA_REFRESH: u32 = 0x0000_0100;
pub(crate) const MASK_HEVC_SINGLE_SLICE_INTRA_REFRESH: u32 = 0x0002_0000;
pub(crate) const OFF_HEVC_IDR_PERIOD: usize = 20;
pub(crate) const OFF_HEVC_INTRA_REFRESH_PERIOD: usize = 24;
pub(crate) const OFF_HEVC_INTRA_REFRESH_CNT: usize = 28;
pub(crate) const OFF_HEVC_SLICE_MODE: usize = 52;
pub(crate) const OFF_HEVC_SLICE_MODE_DATA: usize = 56;
pub(crate) const OFF_HEVC_VUI_BS_RESTRICTION: usize = 112;

pub(crate) const SZ_INIT_PARAMS: usize = 1800;
pub(crate) const OFF_INIT_ENCODE_GUID: usize = 4;
pub(crate) const OFF_INIT_PRESET_GUID: usize = 20;
pub(crate) const OFF_INIT_WIDTH: usize = 36;
pub(crate) const OFF_INIT_HEIGHT: usize = 40;
pub(crate) const OFF_INIT_DAR_WIDTH: usize = 44;
pub(crate) const OFF_INIT_DAR_HEIGHT: usize = 48;
pub(crate) const OFF_INIT_FPS_NUM: usize = 52;
pub(crate) const OFF_INIT_FPS_DEN: usize = 56;
pub(crate) const OFF_INIT_ENABLE_PTD: usize = 64;
pub(crate) const OFF_INIT_ENCODE_CONFIG: usize = 88;
pub(crate) const OFF_INIT_MAX_WIDTH: usize = 96;
pub(crate) const OFF_INIT_MAX_HEIGHT: usize = 100;
pub(crate) const OFF_INIT_TUNING_INFO: usize = 136;

pub(crate) const SZ_RECONF_PARAMS: usize = 1816;
pub(crate) const OFF_RECONF_INIT_PARAMS: usize = 8;

pub(crate) const SZ_CREATE_INPUT_BUF: usize = 776;
pub(crate) const OFF_CIN_WIDTH: usize = 4;
pub(crate) const OFF_CIN_HEIGHT: usize = 8;
pub(crate) const OFF_CIN_FMT: usize = 16;
pub(crate) const OFF_CIN_HANDLE: usize = 24;

pub(crate) const SZ_CREATE_BS_BUF: usize = 776;
pub(crate) const OFF_CBS_HANDLE: usize = 16;

pub(crate) const SZ_LOCK_INPUT_BUF: usize = 1544;
pub(crate) const OFF_LIN_HANDLE: usize = 8;
pub(crate) const OFF_LIN_DATA_PTR: usize = 16;
pub(crate) const OFF_LIN_PITCH: usize = 24;

pub(crate) const SZ_REGISTER_RESOURCE: usize = 1536;
pub(crate) const OFF_REG_RESOURCE_TYPE: usize = 4;
pub(crate) const OFF_REG_WIDTH: usize = 8;
pub(crate) const OFF_REG_HEIGHT: usize = 12;
pub(crate) const OFF_REG_PITCH: usize = 16;
pub(crate) const OFF_REG_RESOURCE_PTR: usize = 24;
pub(crate) const OFF_REG_REGISTERED_HANDLE: usize = 32;
pub(crate) const OFF_REG_BUFFER_FORMAT: usize = 40;
pub(crate) const OFF_REG_BUFFER_USAGE: usize = 44;

pub(crate) const SZ_MAP_INPUT_RESOURCE: usize = 1544;
pub(crate) const OFF_MAP_REGISTERED_HANDLE: usize = 16;
pub(crate) const OFF_MAP_MAPPED_HANDLE: usize = 24;
pub(crate) const OFF_MAP_MAPPED_FMT: usize = 32;

pub(crate) const SZ_PIC_PARAMS: usize = 3360;
pub(crate) const OFF_PIC_WIDTH: usize = 4;
pub(crate) const OFF_PIC_HEIGHT: usize = 8;
pub(crate) const OFF_PIC_PITCH: usize = 12;
pub(crate) const OFF_PIC_FLAGS: usize = 16;
pub(crate) const OFF_PIC_FRAME_IDX: usize = 20;
pub(crate) const OFF_PIC_TIMESTAMP: usize = 24;
pub(crate) const OFF_PIC_DURATION: usize = 32;
pub(crate) const OFF_PIC_INPUT_BUF: usize = 40;
pub(crate) const OFF_PIC_OUTPUT_BS: usize = 48;
pub(crate) const OFF_PIC_BUF_FMT: usize = 64;
pub(crate) const OFF_PIC_STRUCT: usize = 68;
pub(crate) const OFF_PIC_QP_DELTA_MAP: usize = 1712;
pub(crate) const OFF_PIC_QP_DELTA_MAP_SIZE: usize = 1720;

pub(crate) const SZ_LOCK_BS: usize = 1544;
pub(crate) const OFF_LBS_HANDLE: usize = 8;
pub(crate) const OFF_LBS_SIZE: usize = 36;
pub(crate) const OFF_LBS_DATA_PTR: usize = 56;
pub(crate) const OFF_LBS_PIC_TYPE: usize = 64;

/// 8-byte-aligned raw ABI struct buffer with bounds-checked typed offset accessors.
#[repr(C, align(8))]
#[derive(Clone)]
pub(crate) struct AlignedBuf<const N: usize>(pub(crate) [u8; N]);

impl<const N: usize> AlignedBuf<N> {
    pub(crate) fn zeroed() -> Self {
        Self([0u8; N])
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }

    pub(crate) fn write_u32(&mut self, off: usize, val: u32) {
        self.0[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn or_u32(&mut self, off: usize, mask: u32) {
        let cur = self.read_u32(off);
        self.write_u32(off, cur | mask);
    }

    pub(crate) fn set_masked_u32(&mut self, off: usize, mask: u32, val_shifted: u32) {
        let cur = self.read_u32(off);
        self.write_u32(off, (cur & !mask) | (val_shifted & mask));
    }

    pub(crate) fn write_u64(&mut self, off: usize, val: u64) {
        self.0[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    pub(crate) fn write_ptr(&mut self, off: usize, ptr_val: *mut c_void) {
        self.write_u64(off, ptr_val as usize as u64);
    }

    pub(crate) fn write_guid(&mut self, off: usize, g: Guid) {
        self.0[off..off + 4].copy_from_slice(&g.data1.to_le_bytes());
        self.0[off + 4..off + 6].copy_from_slice(&g.data2.to_le_bytes());
        self.0[off + 6..off + 8].copy_from_slice(&g.data3.to_le_bytes());
        self.0[off + 8..off + 16].copy_from_slice(&g.data4);
    }

    pub(crate) fn read_u32(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().expect("4 bytes"))
    }

    pub(crate) fn read_ptr(&self, off: usize) -> *mut c_void {
        let raw = u64::from_le_bytes(self.0[off..off + 8].try_into().expect("8 bytes"));
        raw as usize as *mut c_void
    }
}
