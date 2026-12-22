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
//! - **Proactive `STALLED_50MS` GOP shed**: requests IDR, emits `0x04 STREAM_RESET(ERR_STALE_GOP)`,
//!   and opens `gop_id + 1` via `0x02 STREAM_NEW` on the next frame.
//! - **Visibility pause**: `Visibility(false)` stops encoding immediately (`0` frames / `0` airtime).

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use glyph_port::{SurfaceInput, SurfaceMeta};
use local_sock::{DataFrame, PathTelemetry};
use serde::{Deserialize, Serialize};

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
/// QUIC stream reset / stop-sending error code for superseded or stalled GOPs.
pub const ERR_STALE_GOP: u32 = 0x0001;
/// Minimum floor between consecutive receiver PLI requests (`250 ms`).
pub const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Default maximum frames allowed in-flight during an active stall episode (`PLAN.md §4.3`).
pub const DEFAULT_MAX_INFLIGHT_STALLED_FRAMES: u32 = 2;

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
    Close,
}

/// Write one length-prefixed JSON [`PairedControlMsg`] (`[len: u32 LE][json]`) to `ctrl_fd`.
///
/// # Errors
/// Returns an error if serialization fails, message exceeds 64 KiB, or the write fails.
pub fn write_ctrl_msg<W: Write>(writer: &mut W, msg: &PairedControlMsg) -> io::Result<()> {
    let json = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode ctrl: {e}")))?;
    if json.len() > MAX_CTRL_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ctrl msg {} exceeds {MAX_CTRL_MSG_BYTES} B", json.len()),
        ));
    }
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(&json)?;
    writer.flush()
}

/// Read one length-prefixed JSON [`PairedControlMsg`] (`[len: u32 LE][json]`) from `ctrl_fd`.
///
/// # Errors
/// Returns `UnexpectedEof` on clean close, `InvalidData` on corrupt framing/JSON, or I/O errors.
pub fn read_ctrl_msg<R: Read>(reader: &mut R) -> io::Result<PairedControlMsg> {
    let mut len_buf = [0u8; 4];
    read_exact_eintr(reader, &mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CTRL_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid ctrl msg length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    read_exact_eintr(reader, &mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad ctrl JSON: {e}")))
}

fn read_exact_eintr<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ctrl_fd closed before message completed",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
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
            frames_encoded: 0,
            gops_shed: 0,
        })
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
                let dims_changed = width > 0
                    && height > 0
                    && (width != self.cfg.width || height != self.cfg.height);
                if dims_changed {
                    self.cfg.width = width;
                    self.cfg.height = height;
                    if max_kbps > 0 {
                        self.cfg.bitrate_kbps = max_kbps;
                    }
                    self.cfg.target_fps = target_hz;
                    self.encoder.configure(self.cfg.clone())?;
                    self.encoder.request_idr();
                    self.pending_new_gop = true;
                    self.stalled_episode = false;
                    self.inflight_frames = 0;
                } else if max_kbps > 0 && max_kbps != self.cfg.bitrate_kbps {
                    self.cfg.bitrate_kbps = max_kbps;
                    self.encoder.reconfigure_bitrate(max_kbps)?;
                }
            }
            PairedControlMsg::Pli { .. } => {
                self.encoder.request_idr();
                self.pending_new_gop = true;
                self.inflight_frames = 0;
            }
            PairedControlMsg::Hello { .. }
            | PairedControlMsg::Input { .. }
            | PairedControlMsg::Close => {}
        }
        Ok(())
    }

    /// Process piggybacked `0x05 PATH_TELEMETRY`. When `STALLED_50MS` is signaled, proactively
    /// sheds the stalled GOP once per stall episode (hysteresis prevents repeated shedding on
    /// every telemetry tick while a stall persists) by requesting an IDR, forcing the next frame
    /// onto `gop_id + 1` via `0x02 STREAM_NEW`, and emitting
    /// `0x04 STREAM_RESET(current_gop_id, ERR_STALE_GOP)`.
    pub fn handle_telemetry(&mut self, telemetry: PathTelemetry) -> Vec<DataFrame> {
        if !telemetry.is_stalled_50ms() {
            self.stalled_episode = false;
            self.inflight_frames = 0;
            return Vec::new();
        }
        if self.stalled_episode {
            return Vec::new();
        }
        self.stalled_episode = true;
        self.inflight_frames = 0;
        self.encoder.request_idr();
        self.pending_new_gop = true;
        self.gops_shed += 1;
        if self.current_gop_id > 0 {
            vec![DataFrame::StreamReset {
                stream_id: self.current_gop_id,
                error_code: ERR_STALE_GOP,
            }]
        } else {
            Vec::new()
        }
    }

    /// Advance the sender's starting GOP ID (useful in tests simulating GOP #14 stall -> GOP #15).
    pub fn set_gop_id(&mut self, gop_id: u32) {
        self.current_gop_id = gop_id;
    }

    /// Encode `frame` into `data_fd` [`DataFrame`]s (`0x02 STREAM_NEW` on IDR/new GOP, `0x03
    /// STREAM_APPEND` for P-frames). Returns an empty `Vec` with **0 encoder calls and 0 wire
    /// bytes** when `Visibility(false)`, `target_hz == 0`, or when the in-flight cap during a
    /// stall episode (`max_inflight_frames = 2`) is already reached.
    ///
    /// Mutates `current_gop_id`, `next_frame_seq`, `pending_new_gop`, and `frames_encoded` only
    /// AFTER every unit frames cleanly; on any framing failure (e.g. AU > 2 MiB), re-arms an IDR
    /// so the next frame cannot emit an orphan delta against an unsent reference.
    ///
    /// # Errors
    /// Propagates encoder or wire framing errors.
    pub fn submit_frame(&mut self, frame: &MediaFrameInput) -> Result<Vec<DataFrame>, String> {
        if !self.visible || self.target_hz == 0 {
            return Ok(Vec::new());
        }
        if self.stalled_episode && self.inflight_frames >= self.max_inflight_frames {
            return Ok(Vec::new());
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
            self.inflight_frames = self.inflight_frames.saturating_add(1);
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

    /// Trigger a reveal recovery (`Visibility(false -> true)`): flush stale GOP references and
    /// emit a rate-limited PLI.
    pub fn on_reveal(
        &mut self,
        decoder: &mut dyn MediaDecoder,
        now: Instant,
    ) -> Option<PairedControlMsg> {
        decoder.flush_gop();
        self.active_gop = None;
        self.last_frame_seq = None;
        self.maybe_pli(now, "reveal")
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
            DataFrame::StreamReset { stream_id, .. } => {
                let matches_active = self
                    .active_gop
                    .is_some_and(|g| stream_id == 0 || g.gop_id == stream_id);
                if matches_active {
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
                            stream_id: hdr.gop_id,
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
                                stream_id: hdr.gop_id,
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
                                stream_id: hdr.gop_id,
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
                        stream_id: 0,
                        error_code: ERR_STALE_GOP,
                    });
                    out.pli_msg = self.maybe_pli(now, "malformed_gop_header");
                }
            },
            DataFrame::StreamAppend(bytes) => {
                let Some(hdr) = self.active_gop else {
                    self.stales_rejected += 1;
                    // Suppress duplicate `StreamReset(0)` frames for remaining in-flight appends
                    // belonging to an already-reset GOP so they cannot cancel recovery GOP N+1.
                    if !self.orphan_reset_sent {
                        self.orphan_reset_sent = true;
                        out.reset_frame = Some(DataFrame::StreamReset {
                            stream_id: 0,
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
                                    stream_id: hdr.gop_id,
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
                                    stream_id: hdr.gop_id,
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
                            stream_id: hdr.gop_id,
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
