//! Codec-agnostic `MediaEncoder` / `MediaDecoder` seam, per-GOP video wire protocol, hardware
//! video backends, and generalized GPU surface fence retirement (`PLAN.md §4.3`, `I12`, `I13`, `J6`).
//!
//! This module lives in `glyph-host` (strictly OUTSIDE GPU-free, `Bytes`-free `glyph-port`) so
//! decoders may emit CPU BGRA, CPU 2-plane NV12 (`R8Unorm` + `Rg8Unorm`), or zero-copy platform
//! [`glyph_port::GpuSurfaceHandle`] frames paired with a [`SurfaceLease`] retired in
//! `wgpu::Queue::on_submitted_work_done`.

pub mod codecs;
pub mod fence;
#[cfg(target_os = "linux")]
pub mod linux_hw;
#[cfg(target_os = "macos")]
pub mod macos_vt;
pub mod provider;
pub mod vt_common;
pub mod wire;

use glyph_compose::Nv12ColorRange;
use serde::{Deserialize, Serialize};

pub use codecs::{CustomFleetCodec, RawBgraCodec, CUSTOM_FLEET_DEMO_CODEC_ID};
pub use fence::{GpuFenceRetirer, GpuFenceToken, SurfaceLease, SurfaceSlotPool};
pub use provider::RemoteMediaProvider;
pub use wire::{
    encode_au, encode_gop_stream_new, parse_au, parse_gop_stream_new, read_ctrl_msg,
    write_ctrl_msg, AccessUnitHeader, GopReceiveOutcome, GopStreamHeader, MediaGopReceiver,
    MediaGopSender, PairedControlMsg, PliRateLimiter, AU_HEADER_LEN, ERR_STALE_GOP,
    GOP_STREAM_HEADER_LEN, MAX_AU_PAYLOAD_BYTES, MEDIA_STREAM_KIND_GOP, MEDIA_WIRE_VERSION,
    PLI_MIN_INTERVAL,
};

/// Wire codec identifier (`PLAN.md §4.3`).
///
/// Values `128..=255` are exclusively reserved for custom or experimental fleet encoders,
/// guaranteeing zero transport, `data.sock`, or Stage rewrites when plugging in new codecs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodecId {
    /// `0`: uncompressed BGRA pixels.
    Raw,
    /// `1`: 4-byte pixel RLE (`DirtyTiles`).
    Rle4,
    /// `2`: raw Deflate (`DirtyTiles`).
    Deflate,
    /// `3`: H.264 / AVC Annex-B (SPS/PPS prepended to every IDR).
    H264AnnexB,
    /// `4`: H.265 / HEVC Annex-B (VPS/SPS/PPS prepended to every IDR).
    HevcAnnexB,
    /// `5`: AV1 (reserved opt-in only; Apple M2 lacks HW AV1).
    Av1Reserved,
    /// `6`: Zstd (reserved).
    ZstdReserved,
    /// `7..=127`: reserved for future standard codecs.
    StandardReserved(u8),
    /// `128..=255`: reserved for custom/experimental fleet codecs.
    CustomFleet(u8),
}

impl CodecId {
    /// Decode a wire `codec_id: u8`.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Raw,
            1 => Self::Rle4,
            2 => Self::Deflate,
            3 => Self::H264AnnexB,
            4 => Self::HevcAnnexB,
            5 => Self::Av1Reserved,
            6 => Self::ZstdReserved,
            7..=127 => Self::StandardReserved(raw),
            128..=255 => Self::CustomFleet(raw),
        }
    }

    /// Encode to wire `codec_id: u8`.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Raw => 0,
            Self::Rle4 => 1,
            Self::Deflate => 2,
            Self::H264AnnexB => 3,
            Self::HevcAnnexB => 4,
            Self::Av1Reserved => 5,
            Self::ZstdReserved => 6,
            Self::StandardReserved(v) | Self::CustomFleet(v) => v,
        }
    }

    /// Whether this codec falls in the custom fleet range (`128..=255`).
    #[must_use]
    pub const fn is_custom_fleet(self) -> bool {
        matches!(self, Self::CustomFleet(_))
    }

    /// Whether this codec is a hardware bitstream codec (H.264 / HEVC).
    #[must_use]
    pub const fn is_hw_bitstream(self) -> bool {
        matches!(self, Self::H264AnnexB | Self::HevcAnnexB)
    }
}

/// Wire color-space/range identifier (`color_info: u8` in the 16-byte GOP stream header).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum MediaColorInfo {
    /// `0`: standard sRGB (BGRA/RGBA).
    #[default]
    Srgb = 0,
    /// `1`: Display P3.
    DisplayP3 = 1,
    /// `2`: ITU-R BT.709 limited/video range (`Y [16..235]`, `Cb/Cr [16..240]`).
    Bt709Limited = 2,
    /// `3`: ITU-R BT.709 full/PC range (`[0..255]`).
    Bt709Full = 3,
}

impl MediaColorInfo {
    /// Parse a wire `color_info: u8` (unknown values default to `Bt709Limited`).
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::Srgb,
            1 => Self::DisplayP3,
            2 => Self::Bt709Limited,
            3 => Self::Bt709Full,
            _ => Self::Bt709Limited,
        }
    }

    /// Wire byte representation.
    #[must_use]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Corresponding 2-plane NV12 color range for `stage_quad_nv12.wgsl`.
    #[must_use]
    pub const fn nv12_range(self) -> Nv12ColorRange {
        match self {
            Self::Bt709Full => Nv12ColorRange::Full,
            Self::Srgb | Self::DisplayP3 | Self::Bt709Limited => Nv12ColorRange::Limited,
        }
    }
}

/// Access-unit flags carried in the 17-byte AU header (`au_flags: u8`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct UnitFlags(u8);

impl UnitFlags {
    /// No flags set (inter/P-frame).
    pub const EMPTY: Self = Self(0);
    /// Bit 0: Instantaneous Decoder Refresh keyframe (self-contained GOP start).
    pub const IDR: Self = Self(1 << 0);
    /// Bit 1: Codec parameter sets / configuration only (produces no displayed picture).
    pub const CONFIG_ONLY: Self = Self(1 << 1);

    /// Construct from raw wire bits (masking reserved bits cleanly).
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & (Self::IDR.0 | Self::CONFIG_ONLY.0))
    }

    /// Raw wire bitmask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Bitwise union of two flag sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether [`Self::IDR`] is set.
    #[must_use]
    pub const fn is_idr(self) -> bool {
        (self.0 & Self::IDR.0) != 0
    }

    /// Whether [`Self::CONFIG_ONLY`] is set.
    #[must_use]
    pub const fn is_config_only(self) -> bool {
        (self.0 & Self::CONFIG_ONLY.0) != 0
    }
}

/// One codec-agnostic encoded access unit crossing the per-GOP wire protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedUnit {
    pub codec_id: CodecId,
    pub gop_id: u32,
    pub frame_seq: u32,
    pub pts_us: u64,
    pub flags: UnitFlags,
    pub payload: Vec<u8>,
}

/// Configuration handed to [`MediaEncoder::configure`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaEncoderConfig {
    pub codec_id: CodecId,
    pub width: u16,
    pub height: u16,
    pub color_info: MediaColorInfo,
    pub target_fps: u16,
    pub bitrate_kbps: u32,
    pub max_gop_frames: u32,
}

impl Default for MediaEncoderConfig {
    fn default() -> Self {
        Self {
            codec_id: CodecId::Raw,
            width: 1280,
            height: 720,
            color_info: MediaColorInfo::Srgb,
            target_fps: 60,
            bitrate_kbps: 8_000,
            max_gop_frames: 120,
        }
    }
}

/// Configuration handed to [`MediaDecoder::configure`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaDecoderConfig {
    pub codec_id: CodecId,
    pub width: u16,
    pub height: u16,
    pub color_info: MediaColorInfo,
}

/// Raw uncompressed frame submitted to [`MediaEncoder::encode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaFrameInput {
    /// CPU 8-bit BGRA (`[B, G, R, A]`) frame.
    BgraCpu {
        width: u16,
        height: u16,
        stride: u32,
        pts_us: u64,
        data: Vec<u8>,
    },
    /// CPU 2-plane NV12 (`R8` full-res Y + `Rg8` half-res UV) frame.
    Nv12Cpu {
        width: u16,
        height: u16,
        y_stride: u32,
        uv_stride: u32,
        color_info: MediaColorInfo,
        pts_us: u64,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
    },
}

impl MediaFrameInput {
    /// Frame dimensions `(width, height)`.
    #[must_use]
    pub const fn size(&self) -> (u16, u16) {
        match self {
            Self::BgraCpu { width, height, .. } | Self::Nv12Cpu { width, height, .. } => {
                (*width, *height)
            }
        }
    }

    /// Presentation timestamp in microseconds.
    #[must_use]
    pub const fn pts_us(&self) -> u64 {
        match self {
            Self::BgraCpu { pts_us, .. } | Self::Nv12Cpu { pts_us, .. } => *pts_us,
        }
    }
}

/// Decoded surface returned by [`MediaDecoder::decode`], ready for Stage GPU upload or import.
#[derive(Debug)]
pub enum DecodedSurface {
    /// CPU 8-bit BGRA frame (`StageCompositor::upload_pixel_frame`).
    BgraCpu {
        width: u32,
        height: u32,
        stride: u32,
        premultiplied: bool,
        pts_us: u64,
        data: Vec<u8>,
    },
    /// CPU 2-plane NV12 frame (`StageCompositor::upload_nv12_frame`, `R8Unorm` + `Rg8Unorm`).
    Nv12Cpu {
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
        color_info: MediaColorInfo,
        pts_us: u64,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
    },
    /// Zero-copy platform GPU handle (Linux DMA-BUF or macOS `IOSurface`) paired with a
    /// [`SurfaceLease`] that prevents pool recycling until `wgpu::Queue::on_submitted_work_done`.
    GpuHandle {
        handle: glyph_port::GpuSurfaceHandle,
        pts_us: u64,
        lease: SurfaceLease,
    },
}

impl DecodedSurface {
    /// Surface pixel dimensions `(width, height)`.
    #[must_use]
    pub fn size_px(&self) -> (u32, u32) {
        match self {
            Self::BgraCpu { width, height, .. } | Self::Nv12Cpu { width, height, .. } => {
                (*width, *height)
            }
            Self::GpuHandle { handle, .. } => handle.size_px(),
        }
    }

    /// Presentation timestamp in microseconds.
    #[must_use]
    pub const fn pts_us(&self) -> u64 {
        match self {
            Self::BgraCpu { pts_us, .. }
            | Self::Nv12Cpu { pts_us, .. }
            | Self::GpuHandle { pts_us, .. } => *pts_us,
        }
    }
}

/// Codec-agnostic video encoder seam (`Raw`, `CustomFleet(128..=255)`, `VideoToolbox`,
/// Linux shared-context NVENC / Vulkan Video).
pub trait MediaEncoder: Send {
    /// Wire codec ID produced by this encoder.
    fn codec_id(&self) -> CodecId;
    /// Initialize or reconfigure encoder dimensions, color space, FPS, and bitrate.
    fn configure(&mut self, cfg: MediaEncoderConfig) -> Result<(), String>;
    /// Adjust target bitrate dynamically without tearing down the session.
    fn reconfigure_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String>;
    /// Force the next encoded frame to be an IDR keyframe (starting a fresh GOP).
    fn request_idr(&mut self);
    /// Encode one raw input frame into zero or more wire [`EncodedUnit`]s.
    fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String>;
}

/// Construct a host-appropriate [`MediaDecoder`] for `codec_id` (`Raw`, `CustomFleet(128..=255)`,
/// or macOS `VideoToolbox` for `H264AnnexB` / `HevcAnnexB`).
///
/// Returns `Err` for codecs with no active decoder on this platform (including Linux hardware
/// video, which is currently a capability-probe scaffold only) so callers reject unsupported
/// streams cleanly instead of entering a keyframe-request storm.
pub fn create_media_decoder(codec_id: CodecId) -> Result<Box<dyn MediaDecoder>, String> {
    match codec_id {
        CodecId::Raw => Ok(Box::new(RawBgraCodec::new())),
        CodecId::CustomFleet(id) => Ok(Box::new(CustomFleetCodec::new(id))),
        CodecId::H264AnnexB | CodecId::HevcAnnexB => {
            #[cfg(target_os = "macos")]
            {
                macos_vt::VideoToolboxDecoder::new(
                    codec_id,
                    vt_common::VideoToolboxPolicy::default(),
                )
                .map(|dec| Box::new(dec) as Box<dyn MediaDecoder>)
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(format!(
                    "no active hardware or software decoder for {codec_id:?} on this platform"
                ))
            }
        }
        other => Err(format!("unsupported media stream codec {other:?}")),
    }
}

/// Codec-agnostic video decoder seam (`Raw`, `CustomFleet(128..=255)`, `VideoToolbox`,
/// Linux shared-context NVDEC / Vulkan Video).
pub trait MediaDecoder: Send {
    /// Wire codec ID accepted by this decoder.
    fn codec_id(&self) -> CodecId;
    /// Initialize or reconfigure decoder dimensions and color info.
    fn configure(&mut self, cfg: MediaDecoderConfig) -> Result<(), String>;
    /// Decode one wire [`EncodedUnit`] into an optional [`DecodedSurface`] (`None` for
    /// `CONFIG_ONLY` units).
    fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String>;
    /// Discard in-flight reference pictures after GOP cancellation, stall reset, or PLI.
    fn flush_gop(&mut self);
}
