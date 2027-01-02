//! Wire protocol constants, packet types, and stream event definitions for the v2 remote
//! pixel stream.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::frame_ring::MAX_RING_DIM;
use crate::pane::{OverlayPlacement, PaneCursor};
use crate::surface::{ColorSpace, PixelBatch, PixelFormat, SurfaceInput, SurfaceMeta};

/// Remote stream wire protocol version (`TileBatch` v2, little-endian framing).
pub const REMOTE_PROTOCOL_VERSION: u32 = 2;

/// Default HiDPI scale in 8.8 fixed point (`256 = 1.0x`, `512 = 2.0x`).
pub const DEFAULT_SCALE_FP8: u16 = 256;

/// Minimum accepted HiDPI scale in 8.8 fixed point (`64 = 0.25x`).
pub const MIN_SCALE_FP8: u16 = 64;

/// Maximum accepted HiDPI scale in 8.8 fixed point (`4096 = 16.0x`).
pub const MAX_SCALE_FP8: u16 = 4096;

/// Default receiver sliding in-flight window for desktop hosts (`W = 3`, Wi-Fi/LAN pipelining).
pub const DEFAULT_INFLIGHT_WINDOW_DESKTOP: u16 = 3;

/// Default receiver sliding in-flight window for E-Ink / edge hosts (`W = 1`).
pub const DEFAULT_INFLIGHT_WINDOW_EINK: u16 = 1;

/// Maximum number of dirty rectangles permitted inside one [`TileBatch`].
pub const MAX_BATCH_RECTS: usize = 1024;

/// Maximum disjoint dirty rectangles accumulated on the sender before collapsing to `FULL_FRAME`.
pub const MAX_ACCUMULATED_DIRTY_RECTS: usize = 64;

/// Area percentage numerator (`> 60%`) above which [`super::DirtyRectAccumulator`] collapses to
/// one `FULL_FRAME` rect covering the whole surface.
pub const FULL_FRAME_AREA_THRESHOLD_PCT: u64 = 60;

/// Minimum non-zero presentation pace in Hz.
pub const MIN_PACE_HZ: u16 = 1;
/// Maximum presentation pace in Hz.
pub const MAX_PACE_HZ: u16 = 1000;
/// Default desktop presentation pace in Hz.
pub const DEFAULT_PACE_HZ: u16 = 60;
/// Leading-edge token bucket burst size (matches `g3d-termd 1.15` tile pacing).
pub const DEFAULT_PACE_BURST: f64 = 2.0;

/// Maximum decoded pixel payload bytes per batch (`64 MiB = 4096x4096x4`).
pub const MAX_DECODED_FRAME_BYTES: usize = (MAX_RING_DIM as usize) * (MAX_RING_DIM as usize) * 4;

/// Fixed binary [`TileBatch`] header size in bytes (excluding the 1-byte wire `kind`).
pub const TILE_BATCH_HEADER_BYTES: usize = 32;

/// Fixed binary [`TileRect`] entry header size in bytes.
pub const TILE_RECT_HEADER_BYTES: usize = 16;

/// Maximum encoded packet size accepted on the wire (enough for a 4096×4096 raw batch + headers).
pub const MAX_REMOTE_PACKET_BYTES: usize = MAX_DECODED_FRAME_BYTES
    + 1
    + TILE_BATCH_HEADER_BYTES
    + MAX_BATCH_RECTS * TILE_RECT_HEADER_BYTES;

/// Maximum JSON control packet size accepted on the wire (`64 KiB`).
pub const MAX_REMOTE_JSON_BYTES: usize = 64 * 1024;

/// Maximum queued un-uploaded [`PixelBatch`]es in receiver mailbox before overflow triggers
/// `RequestFull` (defense-in-depth against a sender ignoring `inflight_window`).
pub const MAX_QUEUED_TILE_BATCHES: usize = 8;

/// Maximum queued decoded tile bytes in receiver mailbox on desktop (`32 MiB`).
pub const MAX_QUEUED_TILE_BYTES_DESKTOP: usize = 32 * 1024 * 1024;

/// Maximum queued decoded tile bytes in receiver mailbox on edge devices (`8 MiB`).
pub const MAX_QUEUED_TILE_BYTES_EDGE: usize = 8 * 1024 * 1024;

pub(super) const WIRE_KIND_JSON: u8 = 0x01;
pub(super) const WIRE_KIND_TILE_BATCH: u8 = 0x02;

pub(super) const BATCH_FLAG_FULL_FRAME: u16 = 1 << 0;
pub(super) const BATCH_FLAG_PREMULTIPLIED: u16 = 1 << 1;
pub(super) const BATCH_FLAGS_KNOWN_MASK: u16 = BATCH_FLAG_FULL_FRAME | BATCH_FLAG_PREMULTIPLIED;

pub(super) const RECT_FLAG_SOLID_FILL: u8 = 1 << 0;
pub(super) const RECT_FLAGS_KNOWN_MASK: u8 = RECT_FLAG_SOLID_FILL;

pub(super) const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const OUTBOUND_INPUT_CAP: usize = 256;
pub(super) const OUTBOUND_CONTROL_CAP: usize = 1024;
pub(super) const MAX_QUEUED_CONTROL_EVENTS: usize = 256;

fn default_inflight_window() -> u16 {
    DEFAULT_INFLIGHT_WINDOW_DESKTOP
}

fn default_max_dim() -> u32 {
    MAX_RING_DIM
}

fn default_scale_fp8() -> u16 {
    DEFAULT_SCALE_FP8
}

/// Pixel payload compression codec on the wire for each [`TileRect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameEncoding {
    /// Uncompressed tightly-packed 4-byte pixels (`w * h * 4` bytes).
    Raw,
    /// Compact 4-byte pixel run-length encoding (`[count: u8 (1..=255), px: 4 bytes]`).
    Rle4,
    /// Raw RFC 1951 Deflate (`flate2`, level 1).
    Deflate,
}

/// One encoded rectangle inside a binary [`TileBatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub codec: FrameEncoding,
    /// When `true`, `payload` holds exactly 4 bytes (one RGBA/BGRA/BGRX pixel expanded to `w * h`).
    pub solid_fill: bool,
    pub payload: Vec<u8>,
}

/// Complete, atomic frame update carried as a single `kind = 0x02` wire packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileBatch {
    pub batch_seq: u32,
    pub surface_gen: u32,
    /// Target surface layer (`0` = main pane, non-zero = overlay id).
    pub layer: u32,
    /// `0` = none, else the `ConfigureSerial` applied by this batch (`layer == 0` only).
    pub ack_configure: u64,
    pub surface_w: u16,
    pub surface_h: u16,
    /// HiDPI buffer scale in 8.8 fixed point (`256 = 1.0x`, `512 = 2.0x`; `0` is invalid).
    pub scale_fp8: u16,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    pub full_frame: bool,
    pub premultiplied: bool,
    pub rects: Vec<TileRect>,
}

/// Length-prefixed packet exchanged over a remote surface stream (`REMOTE_PROTOCOL_VERSION = 2`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RemotePacket {
    Hello {
        version: u32,
        meta: SurfaceMeta,
        #[serde(default = "default_inflight_window")]
        inflight_window: u16,
        #[serde(default = "default_max_dim")]
        max_dim: u32,
    },
    /// Binary `kind = 0x02` atomic dirty-tile batch (never serialized as JSON).
    #[serde(skip)]
    TileBatch(TileBatch),
    Configure {
        #[serde(default)]
        serial: u64,
        width: u32,
        height: u32,
        #[serde(default = "default_scale_fp8")]
        scale_fp8: u16,
    },
    /// Cumulative sliding-window acknowledgement up through `last_batch_seq`, with an optional
    /// receiver-requested `window` update (`max_inflight`).
    BatchAck {
        last_batch_seq: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<u16>,
    },
    Visibility {
        visible: bool,
    },
    /// Stage keyboard focus for this pane (Stage -> producer). A producer hosting its own seat
    /// (e.g. a nested Wayland compositor) enters/leaves keyboard focus and releases held keys on
    /// `focused: false`; producers without a seat ignore it.
    /// Stage -> producer pane keyboard focus state (sent on connect and focus transitions;
    /// producers rebuild in lockstep with Stage on protocol v2).
    Focus {
        focused: bool,
    },
    SetPace {
        hz: u16,
    },
    RequestFull {
        reason: String,
    },
    Input {
        event: SurfaceInput,
    },
    /// Producer -> Stage: named, hidden, or inline custom cursor (`<= 64×64` px).
    SetCursor {
        cursor: PaneCursor,
    },
    /// Bidirectional inline UTF-8 clipboard sync (`<= MAX_INLINE_CLIPBOARD_BYTES`):
    /// - Producer -> Stage: guest copied text (honored only while pane holds Stage focus).
    /// - Stage -> Producer: host clipboard synced into the guest on focus gain.
    SetClipboard {
        text: String,
        #[serde(default)]
        primary: bool,
    },
    /// Producer -> Stage: create or update a child overlay (`id != 0`) anchored to this pane.
    UpsertOverlay {
        overlay: OverlayPlacement,
    },
    /// Producer -> Stage: remove a child overlay (`id != 0`) and free its texture.
    RemoveOverlay {
        id: u32,
    },
    /// Stage -> Producer: dismiss any active grabbing overlays on this pane.
    DismissOverlays,
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    Close,
}

/// Events emitted by [`super::RemoteStreamClient`] for consumption by `glyph-host`.
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteStreamEvent {
    /// Emitted once the transport is connected (`connect_background` or `from_unix_stream`).
    Connected,
    Hello {
        version: u32,
        meta: SurfaceMeta,
        inflight_window: u16,
        max_dim: u32,
    },
    Batch(PixelBatch),
    CursorChanged(PaneCursor),
    ClipboardSet {
        text: String,
        primary: bool,
    },
    OverlayUpserted(OverlayPlacement),
    OverlayRemoved {
        id: u32,
    },
    Pong {
        nonce: u64,
    },
    Closed {
        reason: Option<String>,
    },
}
