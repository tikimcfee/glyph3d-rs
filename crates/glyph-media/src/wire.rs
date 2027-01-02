//! Per-GOP video wire protocol (`MediaGopWire`) matching `PLAN.md §4.3`.
//!
//! Aligns QUIC uni-stream boundaries with decoder GOP boundaries:
//! - **16-byte GOP uni-stream header** (`0x02 STREAM_NEW`):
//!   `[version: u8 = 1][kind: u8 = 1][session_id: u32][gop_id: u32][codec_id: u8][color_info: u8][width: u16][height: u16]` (LE)
//! - **17-byte Access Unit header** (`<= 2 MiB` hard payload cap):
//!   `[au_len: u32][frame_seq: u32][pts_us: u64][au_flags: u8][payload]` (LE)
//! - **Paired control bi-stream** (`ctrl_fd`): `[len: u32 LE][json]` carrying [`PairedControlMsg`]
//!   (`Hello`, `Configure`, `Visibility`, `Input`, `Pli`, `Close`).
//! - **Rate-limited PLI**: `>= max(250 ms, 2 * srtt)` (deterministic, injectable `Instant`).
//! - **Proactive `STALLED_50MS` GOP shed**: requests IDR, emits
//!   `0x04 STREAM_RESET(ResetDirection::Outbound, ERR_STALE_GOP)`, and opens `gop_id + 1` via
//!   `0x02 STREAM_NEW` on the next frame.
//! - **Visibility pause**: `Visibility(false)` stops encoding immediately (`0` frames / `0` airtime).

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use agent_dp_wire::{DataFrame, PathTelemetry, ResetDirection};
use glyph_port::{SurfaceInput, SurfaceMeta};
use serde::{Deserialize, Serialize};

use super::audio::AUDIO_MAX_PACKET_BYTES;
use super::transport::{read_framed_ctrl_bytes, write_framed_ctrl_bytes};
use super::{
    CodecId, DecodedSurface, EncodedUnit, MediaColorInfo, MediaDecoder, MediaDecoderConfig,
    MediaEncoder, MediaEncoderConfig, MediaFrameInput, UnitFlags,
};

/// Wire protocol version for per-GOP video streams.
pub const MEDIA_WIRE_VERSION: u8 = 1;
/// Uni-stream kind byte for GOP video streams (`1 = GopStream`).
pub const MEDIA_STREAM_KIND_GOP: u8 = 1;
/// Fixed length of [`GopStreamHeader`] in bytes (`16`).
pub const GOP_STREAM_HEADER_LEN: usize = 16;
/// Fixed length of [`AccessUnitHeader`] in bytes (`17`).
pub const AU_HEADER_LEN: usize = 17;
/// Hard cap on one encoded access unit payload (`2 MiB`, `PLAN.md §4.3`).
pub const MAX_AU_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// Maximum JSON control message length on `ctrl_fd` (`64 KiB`).
pub const MAX_CTRL_MSG_BYTES: usize = 64 * 1024;
/// Safe UTF-8 payload ceiling for [`PairedControlMsg::Clipboard`] on `ctrl_fd` (`48 KiB`),
/// leaving generous JSON escaping & envelope headroom below [`MAX_CTRL_MSG_BYTES`] so clipboard
/// sync never risks tearing down `ctrl_fd`.
pub const MAX_CLIPBOARD_CTRL_BYTES: usize = 48 * 1024;
/// QUIC stream reset / stop-sending error code for superseded or stalled GOPs.
pub const ERR_STALE_GOP: u32 = 0x0001;
/// Minimum floor between consecutive receiver PLI requests (`250 ms`).
pub const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Default maximum frames allowed in-flight during an active stall episode (`PLAN.md §4.3`).
pub const DEFAULT_MAX_INFLIGHT_STALLED_FRAMES: u32 = 2;
/// Minimum interval between bounded stall-probe frames when `stalled_episode` has reached
/// `max_inflight_frames`, preventing permanent deadlock under zero-timer piggybacked telemetry.
pub const STALL_PROBE_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Upper bound on the stall-probe interval even under severe SRTT spikes.
const STALL_PROBE_MAX_INTERVAL: Duration = Duration::from_secs(1);

/// RFC 1982 modular strictly-less comparison for wrapping `u32` GOP IDs.
#[inline]
const fn u32_lt(a: u32, b: u32) -> bool {
    a != b && (a.wrapping_sub(b) as i32) < 0
}

/// RFC 1982 modular strictly-greater comparison for wrapping `u32` GOP IDs.
#[inline]
const fn u32_gt(a: u32, b: u32) -> bool {
    a != b && (a.wrapping_sub(b) as i32) > 0
}

/// 16-byte little-endian GOP uni-stream header written once at the start of `0x02 STREAM_NEW`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GopStreamHeader {
    pub version: u8,
    pub kind: u8,
    pub session_id: u32,
    pub gop_id: u32,
    pub codec_id: CodecId,
    pub color_info: MediaColorInfo,
    pub width: u16,
    pub height: u16,
}

impl GopStreamHeader {
    /// Encode to the exact 16-byte little-endian header.
    #[must_use]
    pub fn to_bytes(self) -> [u8; GOP_STREAM_HEADER_LEN] {
        let mut out = [0u8; GOP_STREAM_HEADER_LEN];
        out[0] = self.version;
        out[1] = self.kind;
        out[2..6].copy_from_slice(&self.session_id.to_le_bytes());
        out[6..10].copy_from_slice(&self.gop_id.to_le_bytes());
        out[10] = self.codec_id.to_u8();
        out[11] = self.color_info.to_u8();
        out[12..14].copy_from_slice(&self.width.to_le_bytes());
        out[14..16].copy_from_slice(&self.height.to_le_bytes());
        out
    }

    /// Decode from a slice of at least 16 bytes.
    ///
    /// # Errors
    /// Returns an error if truncated, version/kind mismatch, or dimensions are zero.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < GOP_STREAM_HEADER_LEN {
            return Err(format!(
                "GOP stream header truncated: {} < {GOP_STREAM_HEADER_LEN}",
                bytes.len()
            ));
        }
        let version = bytes[0];
        if version != MEDIA_WIRE_VERSION {
            return Err(format!(
                "unsupported media GOP wire version {version} (expected {MEDIA_WIRE_VERSION})"
            ));
        }
        let kind = bytes[1];
        if kind != MEDIA_STREAM_KIND_GOP {
            return Err(format!(
                "unsupported media stream kind {kind} (expected {MEDIA_STREAM_KIND_GOP})"
            ));
        }
        let width = u16::from_le_bytes(bytes[12..14].try_into().expect("2 bytes"));
        let height = u16::from_le_bytes(bytes[14..16].try_into().expect("2 bytes"));
        if width == 0 || height == 0 {
            return Err(format!("invalid GOP stream dimensions {width}x{height}"));
        }
        Ok(Self {
            version,
            kind,
            session_id: u32::from_le_bytes(bytes[2..6].try_into().expect("4 bytes")),
            gop_id: u32::from_le_bytes(bytes[6..10].try_into().expect("4 bytes")),
            codec_id: CodecId::from_u8(bytes[10]),
            color_info: MediaColorInfo::from_u8(bytes[11]),
            width,
            height,
        })
    }
}

/// 17-byte little-endian access-unit header preceding each encoded payload (`<= 2 MiB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessUnitHeader {
    pub au_len: u32,
    pub frame_seq: u32,
    pub pts_us: u64,
    pub flags: UnitFlags,
}

impl AccessUnitHeader {
    /// Encode to the exact 17-byte little-endian header.
    #[must_use]
    pub fn to_bytes(self) -> [u8; AU_HEADER_LEN] {
        let mut out = [0u8; AU_HEADER_LEN];
        out[0..4].copy_from_slice(&self.au_len.to_le_bytes());
        out[4..8].copy_from_slice(&self.frame_seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.pts_us.to_le_bytes());
        out[16] = self.flags.bits();
        out
    }

    /// Decode from a slice of at least 17 bytes.
    ///
    /// # Errors
    /// Returns an error if truncated or `au_len > MAX_AU_PAYLOAD_BYTES`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < AU_HEADER_LEN {
            return Err(format!(
                "AU header truncated: {} < {AU_HEADER_LEN}",
                bytes.len()
            ));
        }
        let au_len = u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes"));
        if (au_len as usize) > MAX_AU_PAYLOAD_BYTES {
            return Err(format!(
                "AU payload {au_len} bytes exceeds hard cap {MAX_AU_PAYLOAD_BYTES}"
            ));
        }
        Ok(Self {
            au_len,
            frame_seq: u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")),
            pts_us: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
            flags: UnitFlags::from_bits(bytes[16]),
        })
    }
}

/// Encode a `0x02 STREAM_NEW` payload (`16 B GopStreamHeader + 17 B AccessUnitHeader + payload`).
///
/// # Errors
/// Returns an error if `unit.payload.len() > MAX_AU_PAYLOAD_BYTES`.
pub fn encode_gop_stream_new(
    header: GopStreamHeader,
    unit: &EncodedUnit,
) -> Result<Vec<u8>, String> {
    if unit.payload.len() > MAX_AU_PAYLOAD_BYTES {
        return Err(format!(
            "AU payload {} bytes exceeds {MAX_AU_PAYLOAD_BYTES} cap",
            unit.payload.len()
        ));
    }
    let au = AccessUnitHeader {
        au_len: unit.payload.len() as u32,
        frame_seq: unit.frame_seq,
        pts_us: unit.pts_us,
        flags: unit.flags,
    };
    let mut out = Vec::with_capacity(GOP_STREAM_HEADER_LEN + AU_HEADER_LEN + unit.payload.len());
    out.extend_from_slice(&header.to_bytes());
    out.extend_from_slice(&au.to_bytes());
    out.extend_from_slice(&unit.payload);
    Ok(out)
}

/// Parse a `0x02 STREAM_NEW` payload into `(GopStreamHeader, EncodedUnit)`.
///
/// # Errors
/// Returns an error on malformed header, truncated payload, or `> 2 MiB` AU length.
pub fn parse_gop_stream_new(bytes: &[u8]) -> Result<(GopStreamHeader, EncodedUnit), String> {
    let header = GopStreamHeader::from_bytes(bytes)?;
    let unit = parse_au(
        &bytes[GOP_STREAM_HEADER_LEN..],
        header.codec_id,
        header.gop_id,
    )?;
    Ok((header, unit))
}

/// Encode a `0x03 STREAM_APPEND` payload (`17 B AccessUnitHeader + payload`).
///
/// # Errors
/// Returns an error if `unit.payload.len() > MAX_AU_PAYLOAD_BYTES`.
pub fn encode_au(unit: &EncodedUnit) -> Result<Vec<u8>, String> {
    if unit.payload.len() > MAX_AU_PAYLOAD_BYTES {
        return Err(format!(
            "AU payload {} bytes exceeds {MAX_AU_PAYLOAD_BYTES} cap",
            unit.payload.len()
        ));
    }
    let au = AccessUnitHeader {
        au_len: unit.payload.len() as u32,
        frame_seq: unit.frame_seq,
        pts_us: unit.pts_us,
        flags: unit.flags,
    };
    let mut out = Vec::with_capacity(AU_HEADER_LEN + unit.payload.len());
    out.extend_from_slice(&au.to_bytes());
    out.extend_from_slice(&unit.payload);
    Ok(out)
}

/// Parse a `0x03 STREAM_APPEND` payload (`17 B AccessUnitHeader + payload`) into an [`EncodedUnit`].
///
/// # Errors
/// Returns an error if truncated, trailing garbage differs from `au_len`, or `> 2 MiB`.
pub fn parse_au(bytes: &[u8], codec_id: CodecId, gop_id: u32) -> Result<EncodedUnit, String> {
    let au = AccessUnitHeader::from_bytes(bytes)?;
    let payload_slice = &bytes[AU_HEADER_LEN..];
    if payload_slice.len() != au.au_len as usize {
        return Err(format!(
            "AU payload length mismatch: header claims {}, buffer has {}",
            au.au_len,
            payload_slice.len()
        ));
    }
    Ok(EncodedUnit {
        codec_id,
        gop_id,
        frame_seq: au.frame_seq,
        pts_us: au.pts_us,
        flags: au.flags,
        payload: payload_slice.to_vec(),
    })
}

/// Capability name for physical desktop KVM video + input (`latest_wins` + `paired_control`).
pub const CAP_DESK_SCREEN: &str = "stage.desk.screen/v1";
/// Capability name for on-demand virtual monitor KVM (`latest_wins` + `paired_control`).
pub const CAP_DESK_VIRTUAL: &str = "stage.desk.virtual/v1";
/// Capability name for ultra-low-latency audio + hardware cursor (`datagram` + `paired_control`).
pub const CAP_DESK_RT: &str = "stage.desk.rt/v1";
/// Capability name for zero-idle remote single-app control RPC (`reliable_stream`).
pub const CAP_APP_CTL: &str = "stage.app.ctl/v1";
/// Capability prefix for remote single-app media and per-app audio endpoints (`stage.app.<id>[.rt]/v1`).
pub const CAP_APP_PREFIX: &str = "stage.app.";

/// Metadata for one monitor stream exposed by a multi-monitor `g3d-desk` session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskMonitorSpec {
    pub index: u16,
    pub label: String,
    /// `data.sock` capability name for this monitor's dedicated split channel.
    pub capability: String,
    pub width: u16,
    pub height: u16,
    pub x: i32,
    pub y: i32,
}

/// Reliable paired control messages carried over `ctrl_fd` (`Priority +20`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairedControlMsg {
    Hello {
        session_id: u32,
        meta: SurfaceMeta,
        codec_id: u8,
        color_info: u8,
        width: u16,
        height: u16,
    },
    Configure {
        serial: u64,
        width: u16,
        height: u16,
        target_hz: u16,
        max_kbps: u32,
        /// Viewer display scale percentage (`100` = 1.0x, `200` = 2.0x Retina, `0` = unspecified).
        #[serde(default)]
        scale_pct: u16,
    },
    Visibility {
        visible: bool,
    },
    Input {
        event: SurfaceInput,
    },
    Pli {
        last_good_gop: u32,
        reason: String,
    },
    /// Release all currently pressed keys and mouse buttons on the remote host (sent on viewer
    /// focus loss or disconnect so stuck keys cannot occur).
    ReleaseKeys,
    /// Host -> viewer authoritative desktop coordinate geometry so pointer events map accurately
    /// under aspect-ratio letterboxing or virtual-output resize.
    DeskGeometry {
        width: u16,
        height: u16,
        scale_fp8: u16,
        virtual_output: bool,
    },
    /// Host -> viewer hardware cursor RGBA bitmap update, keyed by `hash` so unchanged cursors
    /// never resend pixel bytes.
    CursorShape {
        hash: u64,
        width: u16,
        height: u16,
        hotspot_x: i16,
        hotspot_y: i16,
        rgba_b64: String,
    },
    /// Viewer -> host: whether the pointer now moves by [`Self::PointerDelta`] (a game turning its
    /// camera) or to the desktop coordinates its events carry. While it is relative, the
    /// coordinates of a click or a wheel event say nothing.
    PointerMode {
        relative: bool,
    },
    /// Viewer -> host: move the pointer by this much, as the viewer's OS reports the mouse.
    PointerDelta {
        dx: f32,
        dy: f32,
    },
    /// Bidirectional clipboard synchronization with monotonic sequence for loop suppression.
    Clipboard {
        seq: u64,
        mime: String,
        text: String,
    },
    /// Audio session negotiation for paired `stage.desk.rt/v1` Opus datagrams.
    AudioConfig {
        enabled: bool,
        sample_rate: u32,
        channels: u8,
        frame_ms: u8,
        /// Exact samples per channel per packet (`120` = 2.5 ms @ 48 kHz, `0` = legacy `frame_ms`).
        #[serde(default)]
        frame_samples: u16,
        mute_local: bool,
    },
    /// Host -> viewer advertisement of additional monitor streams belonging to the same portal
    /// session (`index >= 1`), allowing Stage to spawn one independent pane per monitor.
    DeskMonitors {
        monitors: Vec<DeskMonitorSpec>,
    },
    /// Host -> viewer advertisement of a dedicated per-session RT audio capability (e.g.
    /// `stage.app.<id>.rt/v1` backed by an isolated PipeWire null sink).
    AudioEndpoint {
        capability: String,
    },
    Close {
        /// Optional human-readable reason when the host ends the session due to an error
        /// (e.g. PipeWire capture error or EIS disconnect). Omitted on clean/viewer close.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl PairedControlMsg {
    /// Construct a clean `Close` message with no error reason.
    #[must_use]
    pub const fn close() -> Self {
        Self::Close { reason: None }
    }

    /// Construct a `Close` message carrying an optional non-empty error reason.
    #[must_use]
    pub fn close_with_reason(reason: Option<String>) -> Self {
        let reason = reason.and_then(|raw| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        Self::Close { reason }
    }

    /// Deserialize a [`PairedControlMsg`] from JSON bytes.
    ///
    /// Non-generic entry point compiled once inside `glyph-media` so downstream crates
    /// (`glyph-host`, `glyph-desk`) do not re-monomorphize its `serde` `Deserialize` graph.
    ///
    /// # Errors
    /// Returns a `serde_json::Error` if `bytes` is not valid [`PairedControlMsg`] JSON.
    pub fn from_json_slice(bytes: &[u8]) -> serde_json::Result<Self> {
        serde_json::from_slice(bytes)
    }

    /// Serialize this [`PairedControlMsg`] to JSON bytes.
    ///
    /// Non-generic entry point compiled once inside `glyph-media` so downstream crates do
    /// not re-monomorphize its `serde` `Serialize` graph.
    ///
    /// # Errors
    /// Returns a `serde_json::Error` if serialization fails.
    pub fn to_json_vec(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(self)
    }

    /// Construct a [`Self::Clipboard`] message only if `text` fits safely within
    /// [`MAX_CLIPBOARD_CTRL_BYTES`] (and the encoded JSON stays under [`MAX_CTRL_MSG_BYTES`]).
    ///
    /// # Errors
    /// Returns `Err(text.len())` when `text` exceeds the safe `ctrl_fd` clipboard budget so
    /// callers can emit a clean notice without ever triggering a `ctrl_fd` frame-size teardown.
    pub fn clipboard_bounded(
        seq: u64,
        mime: impl Into<String>,
        text: String,
    ) -> Result<Self, usize> {
        let len = text.len();
        if len > MAX_CLIPBOARD_CTRL_BYTES {
            return Err(len);
        }
        let msg = Self::Clipboard {
            seq,
            mime: mime.into(),
            text,
        };
        let encoded_len = msg.to_json_vec().map_or(usize::MAX, |v| v.len());
        if encoded_len > MAX_CTRL_MSG_BYTES {
            return Err(len);
        }
        Ok(msg)
    }
}

/// Binary tag for `stage.desk.rt/v1` RFC 9221 QUIC datagrams (zero JSON on the 200 Hz hot path).
pub const RT_TAG_AUDIO_OPUS: u8 = 0x01;
pub const RT_TAG_CURSOR_POS: u8 = 0x02;
pub const RT_TAG_INPUT_REL_MOTION: u8 = 0x03;
pub const RT_TAG_CLOCK_PING: u8 = 0x04;
pub const RT_TAG_CLOCK_PONG: u8 = 0x05;
/// Primary 2.5 ms Opus frame plus up to [`MAX_AUDIO_RED_FRAMES`] prior frames piggybacked in one
/// datagram for zero-latency lossless packet-loss recovery.
pub const RT_TAG_AUDIO_OPUS_RED: u8 = 0x06;

/// Maximum number of piggybacked prior Opus frames carried in [`DeskRtDatagram::AudioOpusRed`].
pub const MAX_AUDIO_RED_FRAMES: usize = 3;
/// Fixed header size for [`DeskRtDatagram::AudioOpusRed`] before length-prefixed Opus slices:
/// `[tag: u8][seq: u32][timestamp_48k: u32][capture_mono_us: u64][red_count: u8]`.
pub const AUDIO_OPUS_RED_HEADER_LEN: usize = 18;

/// Hard cap on a single `stage.desk.rt/v1` datagram payload (fits one UDP/QUIC MTU cleanly).
pub const MAX_DESK_RT_DATAGRAM_BYTES: usize = 1100;

/// Read the host's shared OS monotonic clock in microseconds.
///
/// Uses `CLOCK_MONOTONIC` on Linux / other Unix targets and `CLOCK_UPTIME_RAW` on macOS
/// (matching `mach_absolute_time` / `std::time::Instant` without sleep jumps), so separate
/// `g3d-desk` worker processes (`screen` and `rt`) share one calibrated clock domain.
#[must_use]
pub fn monotonic_clock_us() -> u64 {
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        const CLOCK_ID: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_os = "macos"))]
        const CLOCK_ID: libc::clockid_t = libc::CLOCK_MONOTONIC;

        let mut ts = std::mem::MaybeUninit::<libc::timespec>::zeroed();
        // SAFETY: `ts` points to a valid writable `libc::timespec`; `clock_gettime` initializes
        // all fields when it returns 0.
        let rc = unsafe { libc::clock_gettime(CLOCK_ID, ts.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: `clock_gettime` returned 0, confirming `ts` is initialized.
            let ts = unsafe { ts.assume_init() };
            if ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
                return (ts.tv_sec as u64)
                    .saturating_mul(1_000_000)
                    .saturating_add((ts.tv_nsec as u64) / 1_000);
            }
        }
        0
    }
    #[cfg(not(unix))]
    {
        use std::sync::OnceLock;
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
    }
}

fn read_red_opus_slice<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a [u8], String> {
    if bytes.len().saturating_sub(*pos) < 2 {
        return Err(format!(
            "truncated AudioOpusRed slice length at offset {}",
            *pos
        ));
    }
    let len = u16::from_le_bytes(bytes[*pos..*pos + 2].try_into().expect("2")) as usize;
    *pos += 2;
    if len == 0 {
        return Err("AudioOpusRed payload slice must not be empty".to_owned());
    }
    if len > AUDIO_MAX_PACKET_BYTES {
        return Err(format!(
            "AudioOpusRed slice {len} B exceeds {AUDIO_MAX_PACKET_BYTES} B Opus cap"
        ));
    }
    if bytes.len().saturating_sub(*pos) < len {
        return Err(format!(
            "truncated AudioOpusRed slice payload: need {len} B at offset {}, have {}",
            *pos,
            bytes.len().saturating_sub(*pos)
        ));
    }
    let slice = &bytes[*pos..*pos + len];
    *pos += len;
    Ok(slice)
}

/// Ultra-low-latency binary datagram carried on `stage.desk.rt/v1`.
#[derive(Clone, Debug, PartialEq)]
pub enum DeskRtDatagram {
    /// 2.5 ms (`120`-sample) 48 kHz stereo Opus frame (`~65–85 B` total on the wire).
    AudioOpus {
        seq: u32,
        timestamp_48k: u32,
        capture_mono_us: u64,
        payload: Vec<u8>,
    },
    /// 2.5 ms (`120`-sample) 48 kHz stereo Opus frame plus up to [`MAX_AUDIO_RED_FRAMES`] prior
    /// encoded frames ordered newest-first (`[seq-1, seq-2, ..., seq-k]`) for zero-latency
    /// lossless packet-loss recovery.
    AudioOpusRed {
        seq: u32,
        timestamp_48k: u32,
        capture_mono_us: u64,
        primary: Vec<u8>,
        redundant: Vec<Vec<u8>>,
    },
    /// Separate hardware cursor position (`18 B` total on the wire).
    CursorPos {
        seq: u32,
        x_norm_u16: u16,
        y_norm_u16: u16,
        visible: bool,
        shape_hash: u64,
    },
    /// Optional ultra-low-latency relative pointer delta when pointer-locked (`13 B`).
    InputRelMotion { seq: u32, dx: f32, dy: f32 },
    /// One-way latency measurement ping (`21 B`).
    ClockPing {
        ping_id: u32,
        t0_us: u64,
        t1_us: u64,
    },
    /// One-way latency measurement pong (`21 B`).
    ClockPong {
        ping_id: u32,
        t0_us: u64,
        t1_us: u64,
    },
}

impl DeskRtDatagram {
    /// Encode to compact binary datagram bytes.
    ///
    /// # Errors
    /// Returns an error if the encoded datagram would exceed [`MAX_DESK_RT_DATAGRAM_BYTES`] or
    /// violates per-variant framing constraints.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let out = match self {
            Self::AudioOpus {
                seq,
                timestamp_48k,
                capture_mono_us,
                payload,
            } => {
                if payload.is_empty() {
                    return Err("AudioOpus datagram payload must not be empty".to_owned());
                }
                let total = 17 + payload.len();
                if total > MAX_DESK_RT_DATAGRAM_BYTES {
                    return Err(format!(
                        "AudioOpus datagram {total} B exceeds {MAX_DESK_RT_DATAGRAM_BYTES} B cap"
                    ));
                }
                let mut v = Vec::with_capacity(total);
                v.push(RT_TAG_AUDIO_OPUS);
                v.extend_from_slice(&seq.to_le_bytes());
                v.extend_from_slice(&timestamp_48k.to_le_bytes());
                v.extend_from_slice(&capture_mono_us.to_le_bytes());
                v.extend_from_slice(payload);
                v
            }
            Self::AudioOpusRed {
                seq,
                timestamp_48k,
                capture_mono_us,
                primary,
                redundant,
            } => {
                if primary.is_empty() {
                    return Err("AudioOpusRed primary payload must not be empty".to_owned());
                }
                if primary.len() > AUDIO_MAX_PACKET_BYTES {
                    return Err(format!(
                        "AudioOpusRed primary payload {} B exceeds {AUDIO_MAX_PACKET_BYTES} B cap",
                        primary.len()
                    ));
                }
                if redundant.len() > MAX_AUDIO_RED_FRAMES {
                    return Err(format!(
                        "AudioOpusRed redundant count {} exceeds {MAX_AUDIO_RED_FRAMES}",
                        redundant.len()
                    ));
                }
                let mut total = AUDIO_OPUS_RED_HEADER_LEN + 2 + primary.len();
                for (idx, frame) in redundant.iter().enumerate() {
                    if frame.is_empty() {
                        return Err(format!(
                            "AudioOpusRed redundant payload[{idx}] must not be empty"
                        ));
                    }
                    if frame.len() > AUDIO_MAX_PACKET_BYTES {
                        return Err(format!(
                            "AudioOpusRed redundant payload[{idx}] {} B exceeds {AUDIO_MAX_PACKET_BYTES} B cap",
                            frame.len()
                        ));
                    }
                    total = total.saturating_add(2 + frame.len());
                }
                if total > MAX_DESK_RT_DATAGRAM_BYTES {
                    return Err(format!(
                        "AudioOpusRed datagram {total} B exceeds {MAX_DESK_RT_DATAGRAM_BYTES} B cap"
                    ));
                }
                let mut v = Vec::with_capacity(total);
                v.push(RT_TAG_AUDIO_OPUS_RED);
                v.extend_from_slice(&seq.to_le_bytes());
                v.extend_from_slice(&timestamp_48k.to_le_bytes());
                v.extend_from_slice(&capture_mono_us.to_le_bytes());
                v.push(redundant.len() as u8);
                v.extend_from_slice(&(primary.len() as u16).to_le_bytes());
                v.extend_from_slice(primary);
                for frame in redundant {
                    v.extend_from_slice(&(frame.len() as u16).to_le_bytes());
                    v.extend_from_slice(frame);
                }
                v
            }
            Self::CursorPos {
                seq,
                x_norm_u16,
                y_norm_u16,
                visible,
                shape_hash,
            } => {
                let mut v = Vec::with_capacity(18);
                v.push(RT_TAG_CURSOR_POS);
                v.extend_from_slice(&seq.to_le_bytes());
                v.extend_from_slice(&x_norm_u16.to_le_bytes());
                v.extend_from_slice(&y_norm_u16.to_le_bytes());
                v.push(u8::from(*visible));
                v.extend_from_slice(&shape_hash.to_le_bytes());
                v
            }
            Self::InputRelMotion { seq, dx, dy } => {
                let mut v = Vec::with_capacity(13);
                v.push(RT_TAG_INPUT_REL_MOTION);
                v.extend_from_slice(&seq.to_le_bytes());
                v.extend_from_slice(&dx.to_le_bytes());
                v.extend_from_slice(&dy.to_le_bytes());
                v
            }
            Self::ClockPing {
                ping_id,
                t0_us,
                t1_us,
            } => {
                let mut v = Vec::with_capacity(21);
                v.push(RT_TAG_CLOCK_PING);
                v.extend_from_slice(&ping_id.to_le_bytes());
                v.extend_from_slice(&t0_us.to_le_bytes());
                v.extend_from_slice(&t1_us.to_le_bytes());
                v
            }
            Self::ClockPong {
                ping_id,
                t0_us,
                t1_us,
            } => {
                let mut v = Vec::with_capacity(21);
                v.push(RT_TAG_CLOCK_PONG);
                v.extend_from_slice(&ping_id.to_le_bytes());
                v.extend_from_slice(&t0_us.to_le_bytes());
                v.extend_from_slice(&t1_us.to_le_bytes());
                v
            }
        };
        Ok(out)
    }

    /// Decode a binary `stage.desk.rt/v1` datagram.
    ///
    /// # Errors
    /// Returns an error on empty, truncated, oversized, malformed, or unknown-tag payloads.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() || bytes.len() > MAX_DESK_RT_DATAGRAM_BYTES {
            return Err(format!("invalid DeskRtDatagram length {}", bytes.len()));
        }
        match bytes[0] {
            RT_TAG_AUDIO_OPUS => {
                if bytes.len() < 18 {
                    return Err(format!("truncated AudioOpus datagram ({} B)", bytes.len()));
                }
                Ok(Self::AudioOpus {
                    seq: u32::from_le_bytes(bytes[1..5].try_into().expect("4")),
                    timestamp_48k: u32::from_le_bytes(bytes[5..9].try_into().expect("4")),
                    capture_mono_us: u64::from_le_bytes(bytes[9..17].try_into().expect("8")),
                    payload: bytes[17..].to_vec(),
                })
            }
            RT_TAG_AUDIO_OPUS_RED => {
                if bytes.len() < AUDIO_OPUS_RED_HEADER_LEN {
                    return Err(format!(
                        "truncated AudioOpusRed datagram ({} B)",
                        bytes.len()
                    ));
                }
                let seq = u32::from_le_bytes(bytes[1..5].try_into().expect("4"));
                let timestamp_48k = u32::from_le_bytes(bytes[5..9].try_into().expect("4"));
                let capture_mono_us = u64::from_le_bytes(bytes[9..17].try_into().expect("8"));
                let red_count = bytes[17] as usize;
                if red_count > MAX_AUDIO_RED_FRAMES {
                    return Err(format!(
                        "AudioOpusRed redundant count {red_count} exceeds {MAX_AUDIO_RED_FRAMES}"
                    ));
                }
                let mut pos = AUDIO_OPUS_RED_HEADER_LEN;
                let primary = read_red_opus_slice(bytes, &mut pos)?.to_vec();
                let mut redundant = Vec::with_capacity(red_count);
                for _ in 0..red_count {
                    redundant.push(read_red_opus_slice(bytes, &mut pos)?.to_vec());
                }
                if pos != bytes.len() {
                    return Err(format!(
                        "AudioOpusRed has {} trailing byte(s)",
                        bytes.len() - pos
                    ));
                }
                Ok(Self::AudioOpusRed {
                    seq,
                    timestamp_48k,
                    capture_mono_us,
                    primary,
                    redundant,
                })
            }
            RT_TAG_CURSOR_POS => {
                if bytes.len() != 18 {
                    return Err(format!("invalid CursorPos length {}", bytes.len()));
                }
                Ok(Self::CursorPos {
                    seq: u32::from_le_bytes(bytes[1..5].try_into().expect("4")),
                    x_norm_u16: u16::from_le_bytes(bytes[5..7].try_into().expect("2")),
                    y_norm_u16: u16::from_le_bytes(bytes[7..9].try_into().expect("2")),
                    visible: bytes[9] != 0,
                    shape_hash: u64::from_le_bytes(bytes[10..18].try_into().expect("8")),
                })
            }
            RT_TAG_INPUT_REL_MOTION => {
                if bytes.len() != 13 {
                    return Err(format!("invalid InputRelMotion length {}", bytes.len()));
                }
                let dx = f32::from_le_bytes(bytes[5..9].try_into().expect("4"));
                let dy = f32::from_le_bytes(bytes[9..13].try_into().expect("4"));
                if !dx.is_finite() || !dy.is_finite() {
                    return Err("non-finite InputRelMotion delta".to_owned());
                }
                Ok(Self::InputRelMotion {
                    seq: u32::from_le_bytes(bytes[1..5].try_into().expect("4")),
                    dx,
                    dy,
                })
            }
            RT_TAG_CLOCK_PING => {
                if bytes.len() != 21 {
                    return Err(format!("invalid ClockPing length {}", bytes.len()));
                }
                Ok(Self::ClockPing {
                    ping_id: u32::from_le_bytes(bytes[1..5].try_into().expect("4")),
                    t0_us: u64::from_le_bytes(bytes[5..13].try_into().expect("8")),
                    t1_us: u64::from_le_bytes(bytes[13..21].try_into().expect("8")),
                })
            }
            RT_TAG_CLOCK_PONG => {
                if bytes.len() != 21 {
                    return Err(format!("invalid ClockPong length {}", bytes.len()));
                }
                Ok(Self::ClockPong {
                    ping_id: u32::from_le_bytes(bytes[1..5].try_into().expect("4")),
                    t0_us: u64::from_le_bytes(bytes[5..13].try_into().expect("8")),
                    t1_us: u64::from_le_bytes(bytes[13..21].try_into().expect("8")),
                })
            }
            other => Err(format!("unknown DeskRtDatagram tag 0x{other:02x}")),
        }
    }
}

/// Write one length-prefixed JSON [`PairedControlMsg`] (`[len: u32 LE][json]`) to `ctrl_fd`.
///
/// # Errors
/// Returns an error if serialization fails, message exceeds 64 KiB, or the write fails.
pub fn write_ctrl_msg<W: Write>(writer: &mut W, msg: &PairedControlMsg) -> io::Result<()> {
    let json = msg
        .to_json_vec()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode ctrl: {e}")))?;
    write_framed_ctrl_bytes(writer, &json, MAX_CTRL_MSG_BYTES)
}

/// Read one length-prefixed JSON [`PairedControlMsg`] (`[len: u32 LE][json]`) from `ctrl_fd`.
///
/// # Errors
/// Returns `UnexpectedEof` on clean close, `InvalidData` on corrupt framing/JSON, or I/O errors.
pub fn read_ctrl_msg<R: Read>(reader: &mut R) -> io::Result<PairedControlMsg> {
    let buf = read_framed_ctrl_bytes(reader, MAX_CTRL_MSG_BYTES)?;
    PairedControlMsg::from_json_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad ctrl JSON: {e}")))
}

/// Deterministic receiver PLI rate limiter enforcing `interval >= max(250 ms, 2 * srtt)`.
#[derive(Clone, Debug, Default)]
pub struct PliRateLimiter {
    last_sent: Option<Instant>,
}

impl PliRateLimiter {
    /// Create a fresh PLI rate limiter.
    #[must_use]
    pub const fn new() -> Self {
        Self { last_sent: None }
    }

    /// Required cooldown duration for the observed `srtt`.
    #[must_use]
    pub fn min_interval(srtt: Duration) -> Duration {
        PLI_MIN_INTERVAL.max(srtt.saturating_mul(2))
    }

    /// Attempt to send a PLI at `now` given current `srtt`. Returns `true` and records `now` when
    /// allowed; returns `false` when still inside the cooldown window.
    pub fn try_acquire(&mut self, now: Instant, srtt: Duration) -> bool {
        let min_gap = Self::min_interval(srtt);
        if let Some(prev) = self.last_sent {
            if now.saturating_duration_since(prev) < min_gap {
                return false;
            }
        }
        self.last_sent = Some(now);
        true
    }
}

/// Sender-side per-GOP state machine driving any [`MediaEncoder`] into `data_fd` [`DataFrame`]s.
pub struct MediaGopSender {
    session_id: u32,
    encoder: Box<dyn MediaEncoder>,
    cfg: MediaEncoderConfig,
    current_gop_id: u32,
    next_frame_seq: u32,
    visible: bool,
    target_hz: u16,
    pending_new_gop: bool,
    stalled_episode: bool,
    inflight_frames: u32,
    max_inflight_frames: u32,
    last_srtt: Duration,
    last_stalled_send_at: Option<Instant>,
    frames_encoded: u64,
    gops_shed: u64,
}

impl MediaGopSender {
    /// Construct and configure a per-GOP sender wrapping `encoder`.
    ///
    /// # Errors
    /// Propagates any [`MediaEncoder::configure`] failure.
    pub fn new(
        session_id: u32,
        mut encoder: Box<dyn MediaEncoder>,
        cfg: MediaEncoderConfig,
    ) -> Result<Self, String> {
        encoder.configure(cfg.clone())?;
        encoder.request_idr();
        let target_hz = cfg.target_fps.max(1);
        Ok(Self {
            session_id,
            encoder,
            cfg,
            current_gop_id: 0,
            next_frame_seq: 0,
            visible: true,
            target_hz,
            pending_new_gop: true,
            stalled_episode: false,
            inflight_frames: 0,
            max_inflight_frames: DEFAULT_MAX_INFLIGHT_STALLED_FRAMES,
            last_srtt: Duration::from_millis(50),
            last_stalled_send_at: None,
            frames_encoded: 0,
            gops_shed: 0,
        })
    }

    fn stall_probe_interval(&self) -> Duration {
        STALL_PROBE_MIN_INTERVAL
            .max(self.last_srtt.saturating_mul(2))
            .min(STALL_PROBE_MAX_INTERVAL)
    }

    /// Next silence-supervision deadline at which a frame dropped under the stall cap may be
    /// re-probed if capture goes idle, or `None` when not currently stall-capped (or paused).
    #[must_use]
    pub fn next_stall_probe_deadline(&self) -> Option<Instant> {
        if self.visible
            && self.target_hz > 0
            && self.stalled_episode
            && self.inflight_frames >= self.max_inflight_frames
        {
            self.last_stalled_send_at
                .map(|t| t + self.stall_probe_interval())
        } else {
            None
        }
    }

    /// Current active GOP ID (`0` before the first IDR has been emitted).
    #[must_use]
    pub const fn current_gop_id(&self) -> u32 {
        self.current_gop_id
    }

    /// Total frames encoded (must remain unchanged while `Visibility(false)` is active).
    #[must_use]
    pub const fn frames_encoded(&self) -> u64 {
        self.frames_encoded
    }

    /// Total GOPs proactively shed in response to `STALLED_50MS` telemetry.
    #[must_use]
    pub const fn gops_shed(&self) -> u64 {
        self.gops_shed
    }

    /// Whether the sender is currently visible and permitted to encode frames.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Current active target presentation pace in Hz (`0` = paused).
    #[must_use]
    pub const fn target_hz(&self) -> u16 {
        self.target_hz
    }

    /// Build the initial [`PairedControlMsg::Hello`] matching this sender's active config.
    #[must_use]
    pub fn hello_msg(&self, meta: SurfaceMeta) -> PairedControlMsg {
        PairedControlMsg::Hello {
            session_id: self.session_id,
            meta,
            codec_id: self.encoder.codec_id().to_u8(),
            color_info: self.cfg.color_info.to_u8(),
            width: self.cfg.width,
            height: self.cfg.height,
        }
    }

    /// Apply one reliable control message received on `ctrl_fd`.
    ///
    /// # Errors
    /// Propagates encoder reconfiguration errors.
    pub fn handle_control(&mut self, msg: PairedControlMsg) -> Result<(), String> {
        match msg {
            PairedControlMsg::Visibility { visible } => {
                let was_hidden = !self.visible;
                self.visible = visible;
                if visible && was_hidden {
                    self.encoder.request_idr();
                    self.pending_new_gop = true;
                    self.stalled_episode = false;
                    self.inflight_frames = 0;
                    self.last_stalled_send_at = None;
                }
            }
            PairedControlMsg::Configure {
                width,
                height,
                target_hz,
                max_kbps,
                ..
            } => {
                self.target_hz = target_hz;
                if target_hz > 0 {
                    self.cfg.target_fps = target_hz;
                }
                let dims_changed = width > 0
                    && height > 0
                    && (width != self.cfg.width || height != self.cfg.height);
                if dims_changed {
                    self.cfg.width = width;
                    self.cfg.height = height;
                    if max_kbps > 0 {
                        self.cfg.bitrate_kbps = max_kbps;
                    }
                    self.encoder.configure(self.cfg.clone())?;
                    self.encoder.request_idr();
                    self.pending_new_gop = true;
                    self.stalled_episode = false;
                    self.inflight_frames = 0;
                    self.last_stalled_send_at = None;
                } else if max_kbps > 0 && max_kbps != self.cfg.bitrate_kbps {
                    self.cfg.bitrate_kbps = max_kbps;
                    self.encoder.reconfigure_bitrate(max_kbps)?;
                }
            }
            PairedControlMsg::Pli { .. } => {
                self.encoder.request_idr();
                self.pending_new_gop = true;
                self.inflight_frames = 0;
                self.last_stalled_send_at = None;
            }
            PairedControlMsg::Hello { .. }
            | PairedControlMsg::Input { .. }
            | PairedControlMsg::ReleaseKeys
            | PairedControlMsg::DeskGeometry { .. }
            | PairedControlMsg::CursorShape { .. }
            | PairedControlMsg::PointerMode { .. }
            | PairedControlMsg::PointerDelta { .. }
            | PairedControlMsg::Clipboard { .. }
            | PairedControlMsg::AudioConfig { .. }
            | PairedControlMsg::DeskMonitors { .. }
            | PairedControlMsg::AudioEndpoint { .. }
            | PairedControlMsg::Close { .. } => {}
        }
        Ok(())
    }

    /// Process piggybacked `0x05 PATH_TELEMETRY`. When `STALLED_50MS` is signaled, proactively
    /// sheds the stalled GOP once per stall episode (hysteresis prevents repeated shedding on
    /// every telemetry tick while a stall persists) by requesting an IDR, forcing the next frame
    /// onto `gop_id + 1` via `0x02 STREAM_NEW`, and emitting
    /// `0x04 STREAM_RESET(ResetDirection::Outbound, ERR_STALE_GOP)`.
    pub fn handle_telemetry(&mut self, telemetry: PathTelemetry) -> Vec<DataFrame> {
        if telemetry.srtt_us > 0 {
            self.last_srtt = Duration::from_micros(u64::from(telemetry.srtt_us));
        }
        if !telemetry.is_stalled_50ms() {
            self.stalled_episode = false;
            self.inflight_frames = 0;
            self.last_stalled_send_at = None;
            return Vec::new();
        }
        if self.stalled_episode {
            return Vec::new();
        }
        self.stalled_episode = true;
        self.inflight_frames = 0;
        self.last_stalled_send_at = None;
        self.encoder.request_idr();
        self.pending_new_gop = true;
        self.gops_shed += 1;
        if self.current_gop_id > 0 {
            vec![DataFrame::StreamReset {
                direction: ResetDirection::Outbound,
                error_code: ERR_STALE_GOP,
            }]
        } else {
            Vec::new()
        }
    }

    /// Advance the sender's starting GOP ID (useful in tests simulating GOP #14 stall -> GOP #15).
    #[doc(hidden)]
    pub fn set_gop_id(&mut self, gop_id: u32) {
        self.current_gop_id = gop_id;
    }

    /// Advance the sender's next AU frame sequence counter (useful in tests exercising
    /// `u32::MAX -> 0` wraparound without encoding 2^32 frames).
    #[doc(hidden)]
    pub fn set_frame_seq(&mut self, frame_seq: u32) {
        self.next_frame_seq = frame_seq;
    }

    /// Encode `frame` into `data_fd` [`DataFrame`]s (`0x02 STREAM_NEW` on IDR/new GOP, `0x03
    /// STREAM_APPEND` for P-frames). Returns an empty `Vec` with **0 encoder calls and 0 wire
    /// bytes** when `Visibility(false)`, `target_hz == 0`, or when the in-flight cap during a
    /// stall episode (`max_inflight_frames = 2`) is already reached and the bounded probe window
    /// (`clamp(max(250 ms, 2 * srtt), ..=1 s)`) has not yet elapsed.
    ///
    /// Non-zero [`Self::target_hz`] frame-interval pacing (trailing-edge latest-wins) is enforced
    /// by the session/capture driver loop (`g3d-desk`), keeping [`Self::submit_frame_at`]
    /// deterministic and free of hidden frame drops for callers that drive it directly.
    ///
    /// Mutates `current_gop_id`, `next_frame_seq`, `pending_new_gop`, and `frames_encoded` only
    /// AFTER every unit frames cleanly; on any framing failure (e.g. AU > 2 MiB), re-arms an IDR
    /// so the next frame cannot emit an orphan delta against an unsent reference.
    ///
    /// # Errors
    /// Propagates encoder or wire framing errors.
    pub fn submit_frame(&mut self, frame: &MediaFrameInput) -> Result<Vec<DataFrame>, String> {
        self.submit_frame_at(frame, Instant::now())
    }

    /// Deterministic clock-injectable variant of [`Self::submit_frame`] (allows zero-sleep tests
    /// of stall-probe deadlock recovery).
    ///
    /// # Errors
    /// Propagates encoder or wire framing errors.
    pub fn submit_frame_at(
        &mut self,
        frame: &MediaFrameInput,
        now: Instant,
    ) -> Result<Vec<DataFrame>, String> {
        if !self.visible || self.target_hz == 0 {
            return Ok(Vec::new());
        }
        if self.stalled_episode && self.inflight_frames >= self.max_inflight_frames {
            // `TelemetryTracker` is zero-timer piggybacked on outbound frames: halting outbound
            // traffic forever deadlocks recovery when both stalled frames finish before healthy
            // telemetry arrives. Permit one bounded probe frame after `stall_probe_interval()`
            // when a new frame arrives so piggybacked telemetry can report link recovery.
            let probe_due = self
                .last_stalled_send_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.stall_probe_interval());
            if !probe_due {
                return Ok(Vec::new());
            }
        }
        let units = self.encoder.encode(frame)?;
        if units.is_empty() {
            return Ok(Vec::new());
        }
        let mut staged_gop_id = self.current_gop_id;
        let mut staged_frame_seq = self.next_frame_seq;
        let mut staged_pending_new_gop = self.pending_new_gop;
        let mut out = Vec::with_capacity(units.len());
        let (fw, fh) = frame.size();
        // Multi-unit frames like `[CONFIG_ONLY, IDR]` MUST stay on ONE GOP: open `StreamNew`
        // once for the first unit (`idx == 0`) and follow with `StreamAppend` for remaining units.
        let frame_starts_gop = self.pending_new_gop
            || self.current_gop_id == 0
            || units.iter().any(|u| u.flags.is_idr());
        for (idx, mut unit) in units.into_iter().enumerate() {
            staged_frame_seq = staged_frame_seq.wrapping_add(1);
            unit.frame_seq = staged_frame_seq;
            if frame_starts_gop && idx == 0 {
                staged_gop_id = staged_gop_id.wrapping_add(1).max(1);
                staged_pending_new_gop = false;
                unit.gop_id = staged_gop_id;
                let hdr = GopStreamHeader {
                    version: MEDIA_WIRE_VERSION,
                    kind: MEDIA_STREAM_KIND_GOP,
                    session_id: self.session_id,
                    gop_id: staged_gop_id,
                    codec_id: unit.codec_id,
                    color_info: self.cfg.color_info,
                    width: fw,
                    height: fh,
                };
                match encode_gop_stream_new(hdr, &unit) {
                    Ok(payload) => out.push(DataFrame::StreamNew(payload)),
                    Err(err) => {
                        self.encoder.request_idr();
                        self.pending_new_gop = true;
                        return Err(err);
                    }
                }
            } else {
                unit.gop_id = staged_gop_id;
                match encode_au(&unit) {
                    Ok(payload) => out.push(DataFrame::StreamAppend(payload)),
                    Err(err) => {
                        self.encoder.request_idr();
                        self.pending_new_gop = true;
                        return Err(err);
                    }
                }
            }
        }
        self.current_gop_id = staged_gop_id;
        self.next_frame_seq = staged_frame_seq;
        self.pending_new_gop = staged_pending_new_gop;
        self.frames_encoded += out.len() as u64;
        if self.stalled_episode {
            self.inflight_frames = self
                .inflight_frames
                .saturating_add(1)
                .min(self.max_inflight_frames);
            self.last_stalled_send_at = Some(now);
        }
        Ok(out)
    }
}

/// Output produced by [`MediaGopReceiver::on_data_frame`].
#[derive(Debug, Default)]
pub struct GopReceiveOutcome {
    /// Decoded picture ready for Stage's 1-slot latest-wins mailbox (if any).
    pub surface: Option<DecodedSurface>,
    /// Optional `0x04 STREAM_RESET` to write back on `data_fd` to cancel a stale GOP stream.
    pub reset_frame: Option<DataFrame>,
    /// Optional rate-limited [`PairedControlMsg::Pli`] to send on `ctrl_fd`.
    pub pli_msg: Option<PairedControlMsg>,
}

/// Receiver-side per-GOP state machine driving any [`MediaDecoder`] from `data_fd` [`DataFrame`]s.
pub struct MediaGopReceiver {
    active_session_id: Option<u32>,
    active_gop: Option<GopStreamHeader>,
    configured_for: Option<(CodecId, u16, u16, MediaColorInfo)>,
    last_good_gop: u32,
    has_good_gop: bool,
    last_frame_seq: Option<u32>,
    orphan_reset_sent: bool,
    srtt: Duration,
    pli_limiter: PliRateLimiter,
    stales_rejected: u64,
}

impl Default for MediaGopReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaGopReceiver {
    /// Create a fresh per-GOP receiver.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_session_id: None,
            active_gop: None,
            configured_for: None,
            last_good_gop: 0,
            has_good_gop: false,
            last_frame_seq: None,
            orphan_reset_sent: false,
            srtt: Duration::from_millis(10),
            pli_limiter: PliRateLimiter::new(),
            stales_rejected: 0,
        }
    }

    /// Last successfully decoded GOP ID.
    #[must_use]
    pub const fn last_good_gop(&self) -> u32 {
        self.last_good_gop
    }

    /// Active GOP stream header currently being decoded, if any.
    #[must_use]
    pub const fn active_gop(&self) -> Option<GopStreamHeader> {
        self.active_gop
    }

    /// Current observed path SRTT used to pace PLI requests (`>= max(250 ms, 2 * srtt)`).
    #[must_use]
    pub const fn srtt(&self) -> Duration {
        self.srtt
    }

    /// Number of stale GOP streams rejected with `ERR_STALE_GOP`.
    #[must_use]
    pub const fn stales_rejected(&self) -> u64 {
        self.stales_rejected
    }

    fn maybe_pli(&mut self, now: Instant, reason: &str) -> Option<PairedControlMsg> {
        if self.pli_limiter.try_acquire(now, self.srtt) {
            Some(PairedControlMsg::Pli {
                last_good_gop: self.last_good_gop,
                reason: reason.to_owned(),
            })
        } else {
            None
        }
    }

    fn record_good_gop(&mut self, gop_id: u32) {
        if !self.has_good_gop || u32_gt(gop_id, self.last_good_gop) {
            self.last_good_gop = gop_id;
            self.has_good_gop = true;
        }
    }

    /// Update observed path SRTT from piggybacked [`PathTelemetry`] even before a decoder is
    /// instantiated (auto-select startup path).
    pub fn on_telemetry(&mut self, telemetry: PathTelemetry) {
        self.srtt = Duration::from_micros(u64::from(telemetry.srtt_us));
    }

    /// Trigger a reveal recovery (`Visibility(false -> true)`) before a decoder is active:
    /// clears stale GOP tracking and emits a rate-limited PLI using real observed SRTT.
    pub fn on_reveal_no_decoder(&mut self, now: Instant) -> Option<PairedControlMsg> {
        self.active_gop = None;
        self.last_frame_seq = None;
        self.maybe_pli(now, "reveal")
    }

    /// Trigger a reveal recovery (`Visibility(false -> true)`): flush stale GOP references and
    /// emit a rate-limited PLI.
    pub fn on_reveal(
        &mut self,
        decoder: &mut dyn MediaDecoder,
        now: Instant,
    ) -> Option<PairedControlMsg> {
        decoder.flush_gop();
        self.on_reveal_no_decoder(now)
    }

    /// Process one incoming [`DataFrame`] from `data_fd`.
    pub fn on_data_frame(
        &mut self,
        frame: DataFrame,
        decoder: &mut dyn MediaDecoder,
        now: Instant,
    ) -> GopReceiveOutcome {
        let mut out = GopReceiveOutcome::default();
        match frame {
            DataFrame::PathTelemetry(t) => {
                self.srtt = Duration::from_micros(u64::from(t.srtt_us));
            }
            DataFrame::StreamReset { direction, .. } => {
                // Only flush the active inbound GOP on inbound or bidirectional resets so outbound
                // `STOP_SENDING` (`ResetDirection::Outbound`) never flushes inbound GOPs.
                if matches!(direction, ResetDirection::Inbound | ResetDirection::Both)
                    && self.active_gop.is_some()
                {
                    decoder.flush_gop();
                    self.active_gop = None;
                    self.last_frame_seq = None;
                    self.orphan_reset_sent = false;
                }
            }
            DataFrame::StreamNew(bytes) => match parse_gop_stream_new(&bytes) {
                Ok((hdr, unit)) => {
                    if self
                        .active_session_id
                        .is_some_and(|sid| sid != hdr.session_id)
                    {
                        // Peer restarted with a new session_id: reset GOP monotonicity tracking.
                        decoder.flush_gop();
                        self.active_gop = None;
                        self.last_frame_seq = None;
                        self.has_good_gop = false;
                        self.last_good_gop = 0;
                        self.orphan_reset_sent = false;
                        self.active_session_id = Some(hdr.session_id);
                    } else if self.active_session_id.is_none() {
                        self.active_session_id = Some(hdr.session_id);
                    }

                    if self.has_good_gop && u32_lt(hdr.gop_id, self.last_good_gop) {
                        self.stales_rejected += 1;
                        out.reset_frame = Some(DataFrame::StreamReset {
                            direction: ResetDirection::Inbound,
                            error_code: ERR_STALE_GOP,
                        });
                        return out;
                    }
                    if self.active_gop.is_some_and(|cur| cur.gop_id != hdr.gop_id) {
                        decoder.flush_gop();
                        self.last_frame_seq = None;
                    }
                    let want_cfg = (hdr.codec_id, hdr.width, hdr.height, hdr.color_info);
                    if self.configured_for != Some(want_cfg) {
                        if let Err(err) = decoder.configure(MediaDecoderConfig {
                            codec_id: hdr.codec_id,
                            width: hdr.width,
                            height: hdr.height,
                            color_info: hdr.color_info,
                        }) {
                            log::warn!("glyph-host: media decoder configure failed: {err}");
                            self.active_gop = None;
                            self.last_frame_seq = None;
                            self.orphan_reset_sent = true;
                            out.reset_frame = Some(DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            });
                            out.pli_msg = self.maybe_pli(now, &format!("configure_error: {err}"));
                            return out;
                        }
                        self.configured_for = Some(want_cfg);
                    }
                    self.active_gop = Some(hdr);
                    self.orphan_reset_sent = false;
                    match decoder.decode(&unit) {
                        Ok(surface) => {
                            self.last_frame_seq = Some(unit.frame_seq);
                            if unit.flags.is_idr() || surface.is_some() {
                                self.record_good_gop(hdr.gop_id);
                            }
                            out.surface = surface;
                        }
                        Err(err) => {
                            log::warn!(
                                "glyph-host: media decode error on GOP {}: {err}",
                                hdr.gop_id
                            );
                            decoder.flush_gop();
                            self.active_gop = None;
                            self.last_frame_seq = None;
                            self.orphan_reset_sent = true;
                            out.reset_frame = Some(DataFrame::StreamReset {
                                direction: ResetDirection::Inbound,
                                error_code: ERR_STALE_GOP,
                            });
                            out.pli_msg = self.maybe_pli(now, &format!("decode_error: {err}"));
                        }
                    }
                }
                Err(err) => {
                    log::warn!("glyph-host: malformed STREAM_NEW GOP frame: {err}");
                    decoder.flush_gop();
                    self.active_gop = None;
                    self.last_frame_seq = None;
                    self.orphan_reset_sent = true;
                    out.reset_frame = Some(DataFrame::StreamReset {
                        direction: ResetDirection::Inbound,
                        error_code: ERR_STALE_GOP,
                    });
                    out.pli_msg = self.maybe_pli(now, "malformed_gop_header");
                }
            },
            DataFrame::StreamAppend(bytes) => {
                let Some(hdr) = self.active_gop else {
                    self.stales_rejected += 1;
                    // Suppress duplicate `StreamReset(ResetDirection::Inbound)` frames for remaining
                    // in-flight appends belonging to an already-reset GOP so they cannot cancel
                    // recovery GOP N+1.
                    if !self.orphan_reset_sent {
                        self.orphan_reset_sent = true;
                        out.reset_frame = Some(DataFrame::StreamReset {
                            direction: ResetDirection::Inbound,
                            error_code: ERR_STALE_GOP,
                        });
                    }
                    out.pli_msg = self.maybe_pli(now, "orphan_append_without_gop");
                    return out;
                };
                match parse_au(&bytes, hdr.codec_id, hdr.gop_id) {
                    Ok(unit) => {
                        if let Some(prev_seq) = self.last_frame_seq {
                            let expected = prev_seq.wrapping_add(1);
                            if unit.frame_seq != expected {
                                log::warn!(
                                    "glyph-host: media frame_seq gap on GOP {} (got {}, expected {expected})",
                                    hdr.gop_id,
                                    unit.frame_seq
                                );
                                decoder.flush_gop();
                                self.active_gop = None;
                                self.last_frame_seq = None;
                                self.orphan_reset_sent = true;
                                out.reset_frame = Some(DataFrame::StreamReset {
                                    direction: ResetDirection::Inbound,
                                    error_code: ERR_STALE_GOP,
                                });
                                out.pli_msg = self.maybe_pli(now, "frame_seq_gap");
                                return out;
                            }
                        }
                        match decoder.decode(&unit) {
                            Ok(surface) => {
                                self.last_frame_seq = Some(unit.frame_seq);
                                if unit.flags.is_idr() || surface.is_some() {
                                    self.record_good_gop(hdr.gop_id);
                                }
                                out.surface = surface;
                            }
                            Err(err) => {
                                log::warn!(
                                    "glyph-host: media decode error on GOP {} append: {err}",
                                    hdr.gop_id
                                );
                                decoder.flush_gop();
                                self.active_gop = None;
                                self.last_frame_seq = None;
                                self.orphan_reset_sent = true;
                                out.reset_frame = Some(DataFrame::StreamReset {
                                    direction: ResetDirection::Inbound,
                                    error_code: ERR_STALE_GOP,
                                });
                                out.pli_msg = self.maybe_pli(now, &format!("decode_error: {err}"));
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("glyph-host: malformed STREAM_APPEND AU: {err}");
                        decoder.flush_gop();
                        self.active_gop = None;
                        self.last_frame_seq = None;
                        self.orphan_reset_sent = true;
                        out.reset_frame = Some(DataFrame::StreamReset {
                            direction: ResetDirection::Inbound,
                            error_code: ERR_STALE_GOP,
                        });
                        out.pli_msg = self.maybe_pli(now, "malformed_au");
                    }
                }
            }
            DataFrame::Datagram(_) => {}
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use agent_dp_wire::TELEMETRY_FLAG_STALLED_50MS;

    use super::*;
    use crate::{CustomFleetCodec, RawBgraCodec, CUSTOM_FLEET_DEMO_CODEC_ID};

    fn test_frame(w: u16, h: u16, bgra: [u8; 4], pts_us: u64) -> MediaFrameInput {
        MediaFrameInput::BgraCpu {
            width: w,
            height: h,
            stride: u32::from(w) * 4,
            pts_us,
            data: bgra.repeat(usize::from(w) * usize::from(h)),
        }
    }

    struct FailingDecoder {
        codec: CodecId,
        fail_configure: bool,
        fail_decode: bool,
        flushes: u32,
    }

    impl MediaDecoder for FailingDecoder {
        fn codec_id(&self) -> CodecId {
            self.codec
        }

        fn configure(&mut self, _cfg: MediaDecoderConfig) -> Result<(), String> {
            if self.fail_configure {
                Err("injected configure failure".to_owned())
            } else {
                Ok(())
            }
        }

        fn decode(&mut self, _unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
            if self.fail_decode {
                Err("injected decode failure".to_owned())
            } else {
                Ok(None)
            }
        }

        fn flush_gop(&mut self) {
            self.flushes += 1;
        }
    }

    /// `I13` wire-alignment unit test: verifies `ResetDirection::Outbound` from sender proactive shed,
    /// `ResetDirection::Inbound` and `ResetDirection::Both` flushing receiver inbound GOP state, and
    /// `ResetDirection::Outbound` NOT flushing inbound GOP state.
    #[test]
    fn stream_reset_direction_selectors_inbound_outbound_both_and_non_selector() {
        let codec_id = CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID);
        let mut sender = MediaGopSender::new(
            77,
            Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
            MediaEncoderConfig {
                codec_id,
                width: 8,
                height: 8,
                color_info: MediaColorInfo::Srgb,
                target_fps: 60,
                bitrate_kbps: 4_000,
                max_gop_frames: 60,
            },
        )
        .expect("sender");
        let mut receiver = MediaGopReceiver::new();
        let mut decoder = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
        let t0 = Instant::now();

        let stall = PathTelemetry {
            srtt_us: 10_000,
            cwnd_bytes: 16_384,
            lost_packets: 1,
            max_datagram_payload: 1_200,
            tx_queue_age_ms: 55,
            flags: TELEMETRY_FLAG_STALLED_50MS,
            pacing_rate_kbps: 4_000,
        };
        let healthy = PathTelemetry {
            tx_queue_age_ms: 4,
            flags: 0,
            ..stall
        };

        // Proactive shed emits `ResetDirection::Outbound` regardless of `gop_id` (1, 2, 14).
        for target_gop in [1u32, 2, 14] {
            sender.set_gop_id(target_gop - 1);
            sender
                .handle_control(PairedControlMsg::Pli {
                    last_good_gop: 0,
                    reason: "force_new_gop".to_owned(),
                })
                .expect("pli");
            let idr = sender
                .submit_frame(&test_frame(8, 8, [1, 2, 3, 255], u64::from(target_gop)))
                .expect("idr");
            assert_eq!(sender.current_gop_id(), target_gop);
            assert!(matches!(idr[0], DataFrame::StreamNew(_)));

            let shed = sender.handle_telemetry(stall);
            assert_eq!(
                shed,
                vec![DataFrame::StreamReset {
                    direction: ResetDirection::Outbound,
                    error_code: ERR_STALE_GOP,
                }],
                "sender proactive shed on GOP {target_gop} must emit ResetDirection::Outbound"
            );
            assert!(sender.handle_telemetry(healthy).is_empty());
        }

        // Open GOP #14 on the receiver.
        sender.set_gop_id(13);
        let g14_idr = sender
            .submit_frame(&test_frame(8, 8, [10, 20, 30, 255], 100))
            .expect("g14 idr");
        let g14_p1 = sender
            .submit_frame(&test_frame(8, 8, [11, 21, 31, 255], 116))
            .expect("g14 p1");
        let g14_p2 = sender
            .submit_frame(&test_frame(8, 8, [12, 22, 32, 255], 132))
            .expect("g14 p2");
        assert!(receiver
            .on_data_frame(g14_idr[0].clone(), &mut decoder, t0)
            .surface
            .is_some());
        assert_eq!(receiver.active_gop().expect("active gop 14").gop_id, 14);

        // `ResetDirection::Outbound` (peer STOP_SENDING on our outbound stream) MUST NOT flush inbound GOP.
        let out_rst = receiver.on_data_frame(
            DataFrame::StreamReset {
                direction: ResetDirection::Outbound,
                error_code: ERR_STALE_GOP,
            },
            &mut decoder,
            t0 + Duration::from_millis(5),
        );
        assert!(out_rst.surface.is_none());
        assert!(out_rst.reset_frame.is_none());
        assert_eq!(
            receiver
                .active_gop()
                .expect("GOP 14 must stay active")
                .gop_id,
            14
        );

        // Subsequent P-frame on GOP #14 still decodes cleanly!
        assert!(receiver
            .on_data_frame(
                g14_p1[0].clone(),
                &mut decoder,
                t0 + Duration::from_millis(16)
            )
            .surface
            .is_some());

        // `ResetDirection::Inbound` MUST flush the active inbound GOP.
        let in_rst = receiver.on_data_frame(
            DataFrame::StreamReset {
                direction: ResetDirection::Inbound,
                error_code: ERR_STALE_GOP,
            },
            &mut decoder,
            t0 + Duration::from_millis(20),
        );
        assert!(in_rst.surface.is_none());
        assert!(receiver.active_gop().is_none());

        // Late P-frame after `ResetDirection::Inbound` is rejected with `ResetDirection::Inbound`.
        let orphan = receiver.on_data_frame(
            g14_p2[0].clone(),
            &mut decoder,
            t0 + Duration::from_millis(24),
        );
        assert_eq!(
            orphan.reset_frame,
            Some(DataFrame::StreamReset {
                direction: ResetDirection::Inbound,
                error_code: ERR_STALE_GOP,
            })
        );

        // Open GOP #15 and verify `ResetDirection::Both` ALSO flushes active inbound GOP.
        sender
            .handle_control(PairedControlMsg::Pli {
                last_good_gop: 14,
                reason: "recover".to_owned(),
            })
            .expect("pli");
        let g15_idr = sender
            .submit_frame(&test_frame(8, 8, [40, 50, 60, 255], 200))
            .expect("g15 idr");
        assert!(receiver
            .on_data_frame(
                g15_idr[0].clone(),
                &mut decoder,
                t0 + Duration::from_millis(30)
            )
            .surface
            .is_some());
        assert_eq!(receiver.active_gop().expect("active gop 15").gop_id, 15);

        let both_rst = receiver.on_data_frame(
            DataFrame::StreamReset {
                direction: ResetDirection::Both,
                error_code: ERR_STALE_GOP,
            },
            &mut decoder,
            t0 + Duration::from_millis(35),
        );
        assert!(both_rst.surface.is_none());
        assert!(
            receiver.active_gop().is_none(),
            "ResetDirection::Both must flush active inbound GOP"
        );
    }

    /// `I13` regression test: every receiver reject/error path emits `ResetDirection::Inbound` (never
    /// `gop_id`, which broke GOP 2 as `Outbound` and GOP >= 3 as `Both` on `busd`).
    #[test]
    fn receiver_reject_and_error_paths_always_emit_reset_inbound() {
        let codec_id = CodecId::Raw;
        let mut sender = MediaGopSender::new(
            9,
            Box::new(RawBgraCodec::new()),
            MediaEncoderConfig {
                codec_id,
                width: 4,
                height: 4,
                color_info: MediaColorInfo::Srgb,
                target_fps: 60,
                bitrate_kbps: 2_000,
                max_gop_frames: 60,
            },
        )
        .expect("sender");
        let t0 = Instant::now();

        // Build GOP #2 and GOP #3 StreamNew frames (GOP #2 specifically reproduced `cancel_in=false`).
        sender.set_gop_id(1);
        let g2 = sender
            .submit_frame(&test_frame(4, 4, [1, 0, 0, 255], 20))
            .expect("g2");
        assert_eq!(sender.current_gop_id(), 2);

        sender
            .handle_control(PairedControlMsg::Pli {
                last_good_gop: 2,
                reason: "next".to_owned(),
            })
            .expect("pli");
        let g3 = sender
            .submit_frame(&test_frame(4, 4, [2, 0, 0, 255], 30))
            .expect("g3");
        assert_eq!(sender.current_gop_id(), 3);
        let g3_p1 = sender
            .submit_frame(&test_frame(4, 4, [3, 0, 0, 255], 40))
            .expect("g3 p1");
        let g3_p2_gap = sender
            .submit_frame(&test_frame(4, 4, [4, 0, 0, 255], 50))
            .expect("g3 p2");

        let expected_reset = Some(DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        });

        // 1. Stale GOP #2 arriving after GOP #3 -> ResetDirection::Inbound (not 2!).
        let mut recv = MediaGopReceiver::new();
        let mut dec = RawBgraCodec::new();
        assert!(recv
            .on_data_frame(g3[0].clone(), &mut dec, t0)
            .surface
            .is_some());
        let stale_g2 = recv.on_data_frame(g2[0].clone(), &mut dec, t0 + Duration::from_millis(5));
        assert_eq!(stale_g2.reset_frame, expected_reset);
        assert_eq!(recv.stales_rejected(), 1);

        // 2. frame_seq gap on GOP #3 -> ResetDirection::Inbound (not 3!).
        let gap = recv.on_data_frame(
            g3_p2_gap[0].clone(),
            &mut dec,
            t0 + Duration::from_millis(10),
        );
        assert_eq!(gap.reset_frame, expected_reset);

        // 3. Malformed StreamNew -> ResetDirection::Inbound (not 0!).
        let bad_new = recv.on_data_frame(
            DataFrame::StreamNew(vec![0u8; 4]),
            &mut dec,
            t0 + Duration::from_millis(300),
        );
        assert_eq!(bad_new.reset_frame, expected_reset);

        // 4. Malformed StreamAppend on an active GOP -> ResetDirection::Inbound.
        assert!(recv
            .on_data_frame(g3[0].clone(), &mut dec, t0 + Duration::from_millis(600))
            .surface
            .is_some());
        let bad_app = recv.on_data_frame(
            DataFrame::StreamAppend(vec![0u8; 3]),
            &mut dec,
            t0 + Duration::from_millis(900),
        );
        assert_eq!(bad_app.reset_frame, expected_reset);

        // 5. Decoder configure failure on StreamNew -> ResetDirection::Inbound.
        let mut recv_cfg = MediaGopReceiver::new();
        let mut fail_cfg = FailingDecoder {
            codec: codec_id,
            fail_configure: true,
            fail_decode: false,
            flushes: 0,
        };
        let cfg_err = recv_cfg.on_data_frame(g3[0].clone(), &mut fail_cfg, t0);
        assert_eq!(cfg_err.reset_frame, expected_reset);

        // 6. Decoder decode failure on StreamNew -> ResetDirection::Inbound.
        let mut recv_dec = MediaGopReceiver::new();
        let mut fail_dec = FailingDecoder {
            codec: codec_id,
            fail_configure: false,
            fail_decode: true,
            flushes: 0,
        };
        let dec_new_err = recv_dec.on_data_frame(g3[0].clone(), &mut fail_dec, t0);
        assert_eq!(dec_new_err.reset_frame, expected_reset);
        assert_eq!(fail_dec.flushes, 1);

        // 7. Decoder decode failure on StreamAppend -> ResetDirection::Inbound.
        let mut recv_app_dec = MediaGopReceiver::new();
        let mut toggle_dec = FailingDecoder {
            codec: codec_id,
            fail_configure: false,
            fail_decode: false,
            flushes: 0,
        };
        let _ = recv_app_dec.on_data_frame(g3[0].clone(), &mut toggle_dec, t0);
        toggle_dec.fail_decode = true;
        let dec_app_err = recv_app_dec.on_data_frame(
            g3_p1[0].clone(),
            &mut toggle_dec,
            t0 + Duration::from_millis(16),
        );
        assert_eq!(dec_app_err.reset_frame, expected_reset);
        assert_eq!(toggle_dec.flushes, 1);
    }

    #[test]
    fn desk_rt_datagram_roundtrips_and_rejects_malformed_inputs() {
        let cases = [
            DeskRtDatagram::AudioOpus {
                seq: 42,
                timestamp_48k: 9600,
                capture_mono_us: 123_456_789,
                payload: vec![0xaa, 0xbb, 0xcc, 0xdd],
            },
            DeskRtDatagram::CursorPos {
                seq: 7,
                x_norm_u16: 32768,
                y_norm_u16: 16384,
                visible: true,
                shape_hash: 0xdead_beef_cafe_babe,
            },
            DeskRtDatagram::InputRelMotion {
                seq: 9,
                dx: -12.5,
                dy: 4.25,
            },
            DeskRtDatagram::ClockPing {
                ping_id: 3,
                t0_us: 1000,
                t1_us: 0,
            },
            DeskRtDatagram::ClockPong {
                ping_id: 3,
                t0_us: 1000,
                t1_us: 2500,
            },
        ];
        for c in cases {
            let bytes = c.to_bytes().expect("encode");
            let decoded = DeskRtDatagram::from_bytes(&bytes).expect("decode");
            assert_eq!(decoded, c);
        }
        assert!(DeskRtDatagram::from_bytes(&[]).is_err());
        assert!(DeskRtDatagram::from_bytes(&[0x99, 1, 2, 3]).is_err());
        assert!(DeskRtDatagram::from_bytes(&[RT_TAG_AUDIO_OPUS; 10]).is_err());
        let nan_rel = DeskRtDatagram::InputRelMotion {
            seq: 1,
            dx: f32::NAN,
            dy: 0.0,
        };
        let nan_bytes = nan_rel.to_bytes().expect("encode nan");
        assert!(DeskRtDatagram::from_bytes(&nan_bytes).is_err());
    }

    #[test]
    fn monotonic_clock_us_is_monotonic_and_advances() {
        let t0 = monotonic_clock_us();
        let t1 = monotonic_clock_us();
        assert!(
            t1 >= t0,
            "monotonic_clock_us moved backwards: t0={t0} t1={t1}"
        );
        #[cfg(unix)]
        assert!(t0 > 0, "Unix OS monotonic clock should be non-zero");
        std::thread::sleep(Duration::from_millis(2));
        let t2 = monotonic_clock_us();
        assert!(
            t2 > t0,
            "monotonic_clock_us failed to advance after 2 ms sleep: t0={t0} t2={t2}"
        );
    }

    #[test]
    fn audio_opus_red_roundtrips_and_rejects_malformed_inputs() {
        // Round-trip 0, 1, 2, and 3 redundant frames with exact wire layout verification.
        let red_cases = [
            vec![],
            vec![vec![0x11, 0x22, 0x33]],
            vec![vec![0x11, 0x22], vec![0x33, 0x44, 0x55]],
            vec![vec![0x01], vec![0x02, 0x03], vec![0x04, 0x05, 0x06]],
        ];
        for (idx, redundant) in red_cases.into_iter().enumerate() {
            let primary = vec![0xaa, 0xbb, 0xcc, idx as u8];
            let dgram = DeskRtDatagram::AudioOpusRed {
                seq: u32::MAX.wrapping_sub(idx as u32),
                timestamp_48k: 120 * (idx as u32 + 1),
                capture_mono_us: 987_654_321 + idx as u64,
                primary: primary.clone(),
                redundant: redundant.clone(),
            };
            let wire = dgram.to_bytes().expect("encode AudioOpusRed");
            let expected_len = AUDIO_OPUS_RED_HEADER_LEN
                + 2
                + primary.len()
                + redundant.iter().map(|r| 2 + r.len()).sum::<usize>();
            assert_eq!(wire.len(), expected_len);
            assert_eq!(wire[0], RT_TAG_AUDIO_OPUS_RED);
            assert_eq!(wire[17] as usize, redundant.len());
            assert_eq!(DeskRtDatagram::from_bytes(&wire), Ok(dgram));

            // Every truncation prefix MUST be rejected without panicking.
            for cut in 0..wire.len() {
                assert!(
                    DeskRtDatagram::from_bytes(&wire[..cut]).is_err(),
                    "truncation at {cut}/{} was accepted",
                    wire.len()
                );
            }
            // Any trailing garbage byte MUST be rejected.
            let mut trailing = wire.clone();
            trailing.push(0x00);
            assert!(DeskRtDatagram::from_bytes(&trailing).is_err());
        }

        // Exact AUDIO_MAX_PACKET_BYTES primary with 0 redundant fits under 1100 B cap.
        let max_primary = DeskRtDatagram::AudioOpusRed {
            seq: 1,
            timestamp_48k: 120,
            capture_mono_us: 1000,
            primary: vec![0x5a; AUDIO_MAX_PACKET_BYTES],
            redundant: Vec::new(),
        };
        let max_primary_wire = max_primary.to_bytes().expect("1024 B primary fits");
        assert_eq!(
            DeskRtDatagram::from_bytes(&max_primary_wire),
            Ok(max_primary)
        );

        // Primary exceeding AUDIO_MAX_PACKET_BYTES (1025 B) rejected on encode AND decode.
        assert!(DeskRtDatagram::AudioOpusRed {
            seq: 1,
            timestamp_48k: 120,
            capture_mono_us: 1000,
            primary: vec![0x5a; AUDIO_MAX_PACKET_BYTES + 1],
            redundant: Vec::new(),
        }
        .to_bytes()
        .is_err());
        let mut oversized_primary_wire = Vec::new();
        oversized_primary_wire.push(RT_TAG_AUDIO_OPUS_RED);
        oversized_primary_wire.extend_from_slice(&1u32.to_le_bytes());
        oversized_primary_wire.extend_from_slice(&120u32.to_le_bytes());
        oversized_primary_wire.extend_from_slice(&1000u64.to_le_bytes());
        oversized_primary_wire.push(0); // red_count = 0
        oversized_primary_wire
            .extend_from_slice(&((AUDIO_MAX_PACKET_BYTES + 1) as u16).to_le_bytes());
        oversized_primary_wire.extend_from_slice(&[0x5a; AUDIO_MAX_PACKET_BYTES + 1]);
        assert!(oversized_primary_wire.len() <= MAX_DESK_RT_DATAGRAM_BYTES);
        assert!(DeskRtDatagram::from_bytes(&oversized_primary_wire).is_err());

        // Exact MAX_DESK_RT_DATAGRAM_BYTES (1100 B = 18 + (2+539) + (2+539)) succeeds;
        // 1101 B fails on encode and decode.
        let at_mtu = DeskRtDatagram::AudioOpusRed {
            seq: 2,
            timestamp_48k: 240,
            capture_mono_us: 2000,
            primary: vec![0x11; 539],
            redundant: vec![vec![0x22; 539]],
        };
        let at_mtu_wire = at_mtu.to_bytes().expect("exact 1100 B MTU fits");
        assert_eq!(at_mtu_wire.len(), MAX_DESK_RT_DATAGRAM_BYTES);
        assert_eq!(DeskRtDatagram::from_bytes(&at_mtu_wire), Ok(at_mtu));
        assert!(DeskRtDatagram::AudioOpusRed {
            seq: 2,
            timestamp_48k: 240,
            capture_mono_us: 2000,
            primary: vec![0x11; 540],
            redundant: vec![vec![0x22; 539]],
        }
        .to_bytes()
        .is_err());

        // Empty primary, empty redundant slice, and count > 3 rejected on encode AND decode.
        assert!(DeskRtDatagram::AudioOpusRed {
            seq: 3,
            timestamp_48k: 360,
            capture_mono_us: 3000,
            primary: Vec::new(),
            redundant: vec![vec![0x11]],
        }
        .to_bytes()
        .is_err());
        assert!(DeskRtDatagram::AudioOpusRed {
            seq: 3,
            timestamp_48k: 360,
            capture_mono_us: 3000,
            primary: vec![0x11],
            redundant: vec![vec![0x22], Vec::new()],
        }
        .to_bytes()
        .is_err());
        assert!(DeskRtDatagram::AudioOpusRed {
            seq: 3,
            timestamp_48k: 360,
            capture_mono_us: 3000,
            primary: vec![0x11],
            redundant: vec![vec![1], vec![2], vec![3], vec![4]],
        }
        .to_bytes()
        .is_err());

        // Hand-crafted wire buffers with empty primary, empty redundant, count == 4, huge len.
        let make_raw = |count: u8, lens_and_payloads: &[(u16, &[u8])]| -> Vec<u8> {
            let mut v = Vec::new();
            v.push(RT_TAG_AUDIO_OPUS_RED);
            v.extend_from_slice(&7u32.to_le_bytes());
            v.extend_from_slice(&840u32.to_le_bytes());
            v.extend_from_slice(&9999u64.to_le_bytes());
            v.push(count);
            for (len, data) in lens_and_payloads {
                v.extend_from_slice(&len.to_le_bytes());
                v.extend_from_slice(data);
            }
            v
        };
        assert!(DeskRtDatagram::from_bytes(&make_raw(0, &[(0, &[])])).is_err());
        assert!(DeskRtDatagram::from_bytes(&make_raw(1, &[(2, &[1, 2]), (0, &[])])).is_err());
        assert!(DeskRtDatagram::from_bytes(&make_raw(
            4,
            &[(1, &[1]), (1, &[2]), (1, &[3]), (1, &[4]), (1, &[5])]
        ))
        .is_err());
        assert!(DeskRtDatagram::from_bytes(&make_raw(0, &[(u16::MAX, &[1, 2])])).is_err());
    }

    #[test]
    fn clipboard_bounded_enforces_48kib_and_64kib_json_caps() {
        let small = PairedControlMsg::clipboard_bounded(1, "text/plain", "hello".to_owned())
            .expect("small clipboard fits");
        assert!(matches!(small, PairedControlMsg::Clipboard { seq: 1, .. }));

        let at_cap = "a".repeat(MAX_CLIPBOARD_CTRL_BYTES);
        let msg = PairedControlMsg::clipboard_bounded(2, "text/plain", at_cap)
            .expect("48 KiB ASCII fits under 64 KiB JSON");
        let mut wire = Vec::new();
        write_ctrl_msg(&mut wire, &msg).expect("wire encode under 64 KiB");

        let over_cap = "a".repeat(MAX_CLIPBOARD_CTRL_BYTES + 1);
        assert_eq!(
            PairedControlMsg::clipboard_bounded(3, "text/plain", over_cap),
            Err(MAX_CLIPBOARD_CTRL_BYTES + 1)
        );

        // Escape-heavy UTF-8 (e.g. control bytes -> \u0001 = 6x expansion) under 48 KiB raw
        // MUST still be rejected if its JSON exceeds 64 KiB so `ctrl_fd` never tears down.
        let escape_heavy = "\x01".repeat(20 * 1024);
        assert_eq!(
            PairedControlMsg::clipboard_bounded(4, "text/plain", escape_heavy),
            Err(20 * 1024)
        );
    }

    #[test]
    fn receiver_on_telemetry_updates_srtt_before_decoder_init() {
        let mut rx = MediaGopReceiver::new();
        assert_eq!(rx.srtt(), Duration::from_millis(10));
        rx.on_telemetry(PathTelemetry {
            srtt_us: 300_000, // 300 ms -> min PLI interval = 600 ms
            ..PathTelemetry::default()
        });
        assert_eq!(rx.srtt(), Duration::from_millis(300));
        let t0 = Instant::now();
        assert!(rx.on_reveal_no_decoder(t0).is_some());
        // 400 ms < 2 * 300 ms = 600 ms -> paced out by real SRTT (would pass under 250 ms floor!).
        assert!(rx
            .on_reveal_no_decoder(t0 + Duration::from_millis(400))
            .is_none());
        assert!(rx
            .on_reveal_no_decoder(t0 + Duration::from_millis(650))
            .is_some());
    }

    #[test]
    fn media_gop_sender_breaks_piggybacked_telemetry_stall_deadlock_with_bounded_probe() {
        let codec_id = CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID);
        let mut sender = MediaGopSender::new(
            42,
            Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
            MediaEncoderConfig {
                codec_id,
                width: 8,
                height: 8,
                color_info: MediaColorInfo::Srgb,
                target_fps: 60,
                bitrate_kbps: 4_000,
                max_gop_frames: 60,
            },
        )
        .expect("sender");
        let mut receiver = MediaGopReceiver::new();
        let mut decoder = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
        let t0 = Instant::now();

        // Initial healthy GOP 1.
        let g1 = sender
            .submit_frame_at(&test_frame(8, 8, [1, 1, 1, 255], 10), t0)
            .expect("g1");
        assert!(receiver
            .on_data_frame(g1[0].clone(), &mut decoder, t0)
            .surface
            .is_some());

        // Enter stall episode (srtt = 20 ms -> probe interval = 250 ms).
        let stalled = PathTelemetry {
            srtt_us: 20_000,
            cwnd_bytes: 16_384,
            lost_packets: 1,
            max_datagram_payload: 1_200,
            tx_queue_age_ms: 55,
            flags: TELEMETRY_FLAG_STALLED_50MS,
            pacing_rate_kbps: 2_000,
        };
        assert_eq!(sender.handle_telemetry(stalled).len(), 1);
        assert_eq!(sender.gops_shed(), 1);

        // Emit the 2 allowed in-flight frames on GOP 2 (IDR + P).
        let g2_idr = sender
            .submit_frame_at(
                &test_frame(8, 8, [2, 2, 2, 255], 20),
                t0 + Duration::from_millis(10),
            )
            .expect("g2 idr");
        let g2_p1 = sender
            .submit_frame_at(
                &test_frame(8, 8, [3, 3, 3, 255], 30),
                t0 + Duration::from_millis(26),
            )
            .expect("g2 p1");
        assert!(matches!(g2_idr[0], DataFrame::StreamNew(_)));
        assert!(matches!(g2_p1[0], DataFrame::StreamAppend(_)));

        // Both frames finish while STALLED_50MS is still reported; zero-timer piggybacked
        // telemetry now goes silent until another outbound frame is sent!
        assert!(sender.handle_telemetry(stalled).is_empty());
        assert_eq!(sender.gops_shed(), 1);

        // Frames inside the 250 ms probe cooldown still drop cleanly (no link flooding).
        assert!(sender
            .submit_frame_at(
                &test_frame(8, 8, [4, 4, 4, 255], 40),
                t0 + Duration::from_millis(100),
            )
            .expect("drop during cooldown")
            .is_empty());

        // Once >= 250 ms passes after the last send (t0 + 26 ms), ONE bounded probe frame emits!
        let probe = sender
            .submit_frame_at(
                &test_frame(8, 8, [5, 5, 5, 255], 50),
                t0 + Duration::from_millis(280),
            )
            .expect("bounded probe");
        assert_eq!(
            probe.len(),
            1,
            "sender must emit a bounded probe frame instead of deadlocking forever"
        );
        assert!(matches!(probe[0], DataFrame::StreamAppend(_)));
        assert_eq!(sender.gops_shed(), 1);

        // Immediately following frame stays capped until healthy telemetry arrives or next window.
        assert!(sender
            .submit_frame_at(
                &test_frame(8, 8, [6, 6, 6, 255], 60),
                t0 + Duration::from_millis(296),
            )
            .expect("capped after probe")
            .is_empty());

        // Probe deadline scales with `clamp(2 * srtt, 250 ms..=1000 ms)`.
        let high_srtt_stalled = PathTelemetry {
            srtt_us: 200_000, // 2 * 200 ms = 400 ms
            ..stalled
        };
        assert!(sender.handle_telemetry(high_srtt_stalled).is_empty());
        assert_eq!(
            sender.next_stall_probe_deadline(),
            Some(t0 + Duration::from_millis(280 + 400))
        );
        // Inside 400 ms (at +350 ms > 250 ms floor!) -> still dropped, proving `2 * srtt` scaling!
        assert!(sender
            .submit_frame_at(
                &test_frame(8, 8, [6, 6, 6, 255], 62),
                t0 + Duration::from_millis(280 + 350),
            )
            .expect("still capped inside 2*srtt")
            .is_empty());
        // Very high SRTT (800 ms -> 2 * 800 ms = 1600 ms) clamps to STALL_PROBE_MAX_INTERVAL (1 s).
        let huge_srtt_stalled = PathTelemetry {
            srtt_us: 800_000,
            ..stalled
        };
        assert!(sender.handle_telemetry(huge_srtt_stalled).is_empty());
        assert_eq!(
            sender.next_stall_probe_deadline(),
            Some(t0 + Duration::from_millis(280 + 1_000))
        );

        // Probe triggers piggybacked healthy telemetry -> full-rate streaming resumes immediately!
        let healthy = PathTelemetry {
            tx_queue_age_ms: 4,
            flags: 0,
            ..stalled
        };
        assert!(sender.handle_telemetry(healthy).is_empty());
        assert!(sender.next_stall_probe_deadline().is_none());
        let recovered = sender
            .submit_frame_at(
                &test_frame(8, 8, [7, 7, 7, 255], 70),
                t0 + Duration::from_millis(312),
            )
            .expect("recovered");
        assert_eq!(recovered.len(), 1);

        // Receiver decodes the entire GOP 2 sequence (IDR -> P1 -> probe -> recovered) cleanly
        // with contiguous frame_seq and zero resets!
        for (i, df) in [
            g2_idr[0].clone(),
            g2_p1[0].clone(),
            probe[0].clone(),
            recovered[0].clone(),
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = receiver.on_data_frame(
                df,
                &mut decoder,
                t0 + Duration::from_millis(320 + i as u64 * 16),
            );
            assert!(outcome.surface.is_some(), "frame {i} must decode cleanly");
            assert!(outcome.reset_frame.is_none(), "frame {i} must not reset");
        }
    }

    #[test]
    fn media_gop_sender_tracks_target_hz_and_preserves_nonzero_encoder_fps_on_pause_resize() {
        let mut sender = MediaGopSender::new(
            11,
            Box::new(RawBgraCodec::new()),
            MediaEncoderConfig {
                codec_id: CodecId::Raw,
                width: 8,
                height: 8,
                color_info: MediaColorInfo::Srgb,
                target_fps: 60,
                bitrate_kbps: 4_000,
                max_gop_frames: 60,
            },
        )
        .expect("sender");
        assert_eq!(sender.target_hz(), 60);

        sender
            .handle_control(PairedControlMsg::Configure {
                serial: 1,
                width: 0,
                height: 0,
                target_hz: 30,
                max_kbps: 0,
                scale_pct: 0,
            })
            .expect("set 30 Hz");
        assert_eq!(sender.target_hz(), 30);

        // Pausing (`target_hz == 0`) suppresses encodes and never corrupts `cfg.target_fps` to 0
        // even if a resize Configure arrives while paused.
        sender
            .handle_control(PairedControlMsg::Configure {
                serial: 2,
                width: 16,
                height: 16,
                target_hz: 0,
                max_kbps: 0,
                scale_pct: 0,
            })
            .expect("pause + resize");
        assert_eq!(sender.target_hz(), 0);
        assert!(sender.cfg.target_fps >= 1);
        assert!(sender
            .submit_frame(&test_frame(16, 16, [1, 2, 3, 255], 100))
            .expect("paused submit")
            .is_empty());

        sender
            .handle_control(PairedControlMsg::Configure {
                serial: 3,
                width: 0,
                height: 0,
                target_hz: 120,
                max_kbps: 0,
                scale_pct: 0,
            })
            .expect("resume 120 Hz");
        assert_eq!(sender.target_hz(), 120);
        assert_eq!(sender.cfg.target_fps, 120);
        assert_eq!(
            sender
                .submit_frame(&test_frame(16, 16, [4, 5, 6, 255], 200))
                .expect("resumed submit")
                .len(),
            1
        );
    }

    #[test]
    fn close_control_msg_preserves_legacy_wire_format_and_roundtrips_reason() {
        let clean_bytes = PairedControlMsg::close()
            .to_json_vec()
            .expect("serialize clean close");
        assert_eq!(
            std::str::from_utf8(&clean_bytes).expect("utf8"),
            r#"{"type":"close"}"#
        );
        let decoded_legacy =
            PairedControlMsg::from_json_slice(br#"{"type":"close"}"#).expect("decode legacy close");
        assert_eq!(decoded_legacy, PairedControlMsg::Close { reason: None });

        let with_reason = PairedControlMsg::close_with_reason(Some(
            "  PipeWire capture error (monitor 0): no more input formats  ".to_owned(),
        ));
        let reason_bytes = with_reason.to_json_vec().expect("serialize reason close");
        let decoded_reason =
            PairedControlMsg::from_json_slice(&reason_bytes).expect("decode reason close");
        assert_eq!(
            decoded_reason,
            PairedControlMsg::Close {
                reason: Some(
                    "PipeWire capture error (monitor 0): no more input formats".to_owned()
                ),
            }
        );

        assert_eq!(
            PairedControlMsg::close_with_reason(Some("   ".to_owned())),
            PairedControlMsg::Close { reason: None }
        );
    }
}
