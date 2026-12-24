//! Framed remote pixel stream wire protocol v2 (`TileBatch` / `DirtyTiles`) over Unix socket
//! (including an injected `data.sock` `UnixStream`) or loopback TCP.
//!
//! Packets are framed on the wire as `[len: u32 LE][kind: u8][body...]`, capped at
//! [`MAX_REMOTE_PACKET_BYTES`]:
//! - `kind = 0x01`: compact JSON control (`<= MAX_REMOTE_JSON_BYTES`, 64 KiB) carrying `Hello`,
//!   `Configure`, `BatchAck`, `Visibility`, `SetPace`, `RequestFull`, `Input`, `Ping`, `Pong`,
//!   `Close`.
//! - `kind = 0x02`: atomic binary [`TileBatch`] (32-byte header + `rect_count` × 16-byte rect
//!   header + payload), supporting `Raw`, `Rle4`, raw `Deflate` (level 1, zip-bomb guarded),
//!   and 4-byte `SOLID_FILL`.
//!
//! This crate stays strictly GPU-free, network-runtime-free, and `Bytes`-free (`docs/stage.md`).

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{
    ColorSpace, PixelBatch, PixelFormat, PixelRectUpdate, SurfaceInput, SurfaceMeta,
};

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

/// Area percentage numerator (`> 60%`) above which [`DirtyRectAccumulator`] collapses to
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

const WIRE_KIND_JSON: u8 = 0x01;
const WIRE_KIND_TILE_BATCH: u8 = 0x02;

const BATCH_FLAG_FULL_FRAME: u16 = 1 << 0;
const BATCH_FLAG_PREMULTIPLIED: u16 = 1 << 1;
const BATCH_FLAGS_KNOWN_MASK: u16 = BATCH_FLAG_FULL_FRAME | BATCH_FLAG_PREMULTIPLIED;

const RECT_FLAG_SOLID_FILL: u8 = 1 << 0;
const RECT_FLAGS_KNOWN_MASK: u8 = RECT_FLAG_SOLID_FILL;

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTBOUND_INPUT_CAP: usize = 256;
const OUTBOUND_CONTROL_CAP: usize = 1024;
const MAX_QUEUED_CONTROL_EVENTS: usize = 256;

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
    /// `0` = none, else the `ConfigureSerial` applied by this batch.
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
    SetPace {
        hz: u16,
    },
    RequestFull {
        reason: String,
    },
    Input {
        event: SurfaceInput,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    Close,
}

/// Events emitted by [`RemoteStreamClient`] for consumption by `glyph-host`.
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
    Pong {
        nonce: u64,
    },
    Closed {
        reason: Option<String>,
    },
}

/// Physical pixel rectangle for sender-side dirty-region tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl DirtyRect {
    #[must_use]
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub const fn right(self) -> u32 {
        self.x as u32 + self.w as u32
    }

    #[must_use]
    pub const fn bottom(self) -> u32 {
        self.y as u32 + self.h as u32
    }

    #[must_use]
    pub const fn area(self) -> u64 {
        (self.w as u64) * (self.h as u64)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        (self.x as u32) < other.right()
            && (other.x as u32) < self.right()
            && (self.y as u32) < other.bottom()
            && (other.y as u32) < self.bottom()
    }

    #[must_use]
    pub const fn edge_mergeable(self, other: Self) -> bool {
        let same_x = self.x == other.x && self.w == other.w;
        let touch_y = self.bottom() == other.y as u32 || other.bottom() == self.y as u32;
        let same_y = self.y == other.y && self.h == other.h;
        let touch_x = self.right() == other.x as u32 || other.right() == self.x as u32;
        (same_x && touch_y) || (same_y && touch_x)
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0 as u32) as u16,
            h: (y1 - y0 as u32) as u16,
        }
    }

    #[must_use]
    pub fn clamp_to(self, surface_w: u16, surface_h: u16) -> Option<Self> {
        if self.w == 0 || self.h == 0 || self.x >= surface_w || self.y >= surface_h {
            return None;
        }
        let x1 = self.right().min(u32::from(surface_w));
        let y1 = self.bottom().min(u32::from(surface_h));
        let w = x1.saturating_sub(u32::from(self.x)) as u16;
        let h = y1.saturating_sub(u32::from(self.y)) as u16;
        (w > 0 && h > 0).then_some(Self {
            x: self.x,
            y: self.y,
            w,
            h,
        })
    }
}

/// RFB-style sender dirty-region accumulator:
/// - Tracks coordinates only (zero pixel copies while the sliding window is full).
/// - Keeps disjoint dirty rects pairwise non-overlapping, coalescing overlapping / edge-aligned
///   rects into their bounding union so no dirty pixel is ever lost.
/// - Collapses automatically to a single `FULL_FRAME` rect whenever accumulated count exceeds
///   [`MAX_ACCUMULATED_DIRTY_RECTS`] (`> 64`) or covered area exceeds
///   [`FULL_FRAME_AREA_THRESHOLD_PCT`] (`> 60%`) of the surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyRectAccumulator {
    surface_w: u16,
    surface_h: u16,
    rects: Vec<DirtyRect>,
    full_frame: bool,
}

impl DirtyRectAccumulator {
    #[must_use]
    pub fn new(surface_w: u16, surface_h: u16) -> Self {
        Self {
            surface_w,
            surface_h,
            rects: Vec::new(),
            full_frame: false,
        }
    }

    #[must_use]
    pub const fn surface_size(&self) -> (u16, u16) {
        (self.surface_w, self.surface_h)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.full_frame && self.rects.is_empty()
    }

    #[must_use]
    pub const fn is_full_frame(&self) -> bool {
        self.full_frame
    }

    #[must_use]
    pub fn rect_count(&self) -> usize {
        if self.full_frame {
            usize::from(self.surface_w > 0 && self.surface_h > 0)
        } else {
            self.rects.len()
        }
    }

    pub fn mark_full(&mut self) {
        if self.surface_w > 0 && self.surface_h > 0 {
            self.full_frame = true;
            self.rects.clear();
        }
    }

    pub fn resize(&mut self, surface_w: u16, surface_h: u16) {
        self.surface_w = surface_w;
        self.surface_h = surface_h;
        self.rects.clear();
        self.full_frame = surface_w > 0 && surface_h > 0;
    }

    pub fn clear(&mut self) {
        self.rects.clear();
        self.full_frame = false;
    }

    /// Accumulate one dirty rectangle into the pending dirty region.
    pub fn push(&mut self, rect: DirtyRect) {
        let Some(mut candidate) = rect.clamp_to(self.surface_w, self.surface_h) else {
            return;
        };
        if self.full_frame {
            return;
        }
        let full = DirtyRect::new(0, 0, self.surface_w, self.surface_h);
        if candidate == full {
            self.mark_full();
            return;
        }
        if self
            .rects
            .iter()
            .any(|existing| existing.contains(candidate))
        {
            return;
        }

        // Iteratively absorb any contained, overlapping, or edge-aligned adjacent rects so the
        // stored list stays strictly pairwise disjoint and exact area is simply the sum of areas.
        loop {
            let mut merged = false;
            let mut i = 0;
            while i < self.rects.len() {
                let existing = self.rects[i];
                if candidate.contains(existing) {
                    self.rects.swap_remove(i);
                    continue;
                }
                if candidate.overlaps(existing) || candidate.edge_mergeable(existing) {
                    candidate = candidate.union(existing);
                    self.rects.swap_remove(i);
                    merged = true;
                    continue;
                }
                i += 1;
            }
            if !merged {
                break;
            }
        }

        if candidate == full {
            self.mark_full();
            return;
        }
        self.rects.push(candidate);

        let surface_area = u64::from(self.surface_w) * u64::from(self.surface_h);
        let dirty_area: u64 = self.rects.iter().map(|r| r.area()).sum();
        if self.rects.len() > MAX_ACCUMULATED_DIRTY_RECTS
            || dirty_area.saturating_mul(100)
                > surface_area.saturating_mul(FULL_FRAME_AREA_THRESHOLD_PCT)
        {
            self.mark_full();
        }
    }

    /// Take the accumulated dirty region as `(full_frame, rects)`, clearing the accumulator.
    ///
    /// Returns `None` when nothing is dirty (`0 bps` idle).
    pub fn take(&mut self) -> Option<(bool, Vec<DirtyRect>)> {
        if self.is_empty() {
            return None;
        }
        if self.full_frame {
            self.full_frame = false;
            self.rects.clear();
            return Some((
                true,
                vec![DirtyRect::new(0, 0, self.surface_w, self.surface_h)],
            ));
        }
        let mut rects = std::mem::take(&mut self.rects);
        rects.sort_unstable_by_key(|r| (r.y, r.x));
        Some((false, rects))
    }
}

/// Leading-edge token bucket matching `g3d-termd 1.15`'s `PaceBucket`:
/// starts full (`burst = 2.0`) so the first update after idle emits with 0 ms delay,
/// refills continuously at `hz`, and pauses completely when `hz == 0`.
#[derive(Clone, Debug)]
pub struct PaceBucket {
    hz: u16,
    burst: f64,
    tokens: f64,
    last_refill: Instant,
}

impl PaceBucket {
    #[must_use]
    pub fn new(hz: u16, now: Instant) -> Self {
        let clamped = if hz == 0 {
            0
        } else {
            hz.clamp(MIN_PACE_HZ, MAX_PACE_HZ)
        };
        Self {
            hz: clamped,
            burst: DEFAULT_PACE_BURST,
            tokens: DEFAULT_PACE_BURST,
            last_refill: now,
        }
    }

    #[must_use]
    pub const fn hz(&self) -> u16 {
        self.hz
    }

    pub fn refill(&mut self, now: Instant) {
        if now <= self.last_refill {
            return;
        }
        let dt = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        if self.hz > 0 {
            self.tokens = (self.tokens + dt * f64::from(self.hz)).min(self.burst);
        }
    }

    pub fn set_hz(&mut self, hz: u16, now: Instant) {
        self.refill(now);
        self.hz = if hz == 0 {
            0
        } else {
            hz.clamp(MIN_PACE_HZ, MAX_PACE_HZ)
        };
    }

    #[must_use]
    pub fn has_token(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.hz > 0 && self.tokens >= 1.0
    }

    pub fn try_consume(&mut self, now: Instant) -> bool {
        if !self.has_token(now) {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    #[must_use]
    pub fn time_until_token(&mut self, now: Instant) -> Option<Duration> {
        self.refill(now);
        if self.hz == 0 {
            return None;
        }
        if self.tokens >= 1.0 {
            return Some(Duration::ZERO);
        }
        let needed = (1.0 - self.tokens) / f64::from(self.hz);
        Some(Duration::from_secs_f64(needed.max(0.0)))
    }
}

/// Sender-side RFB dirty-tile state machine combining [`DirtyRectAccumulator`], sliding in-flight
/// window (`W = 2..3` desktop, `W = 1` E-Ink), leading-edge [`PaceBucket`], visibility gating
/// (`0 bps` when hidden), and `surface_gen` / `RequestFull` recovery.
///
/// Sliding-window flow control derives strictly from
/// `in_flight = batch_seq.wrapping_sub(last_acked_batch_seq) < inflight_window`, so `FULL_FRAME`
/// superseding on the receiver never leaks window slots and stale `BatchAck` packets after
/// `RequestFull` / `Visibility(true)` never over-commit the window.
#[derive(Clone, Debug)]
pub struct TileBatchSender {
    damage: DirtyRectAccumulator,
    pace: PaceBucket,
    inflight_window: u16,
    visible: bool,
    needs_full_on_reveal: bool,
    batch_seq: u32,
    last_acked_batch_seq: u32,
    surface_gen: u32,
    pending_ack_configure: u64,
    scale_fp8: u16,
    format: PixelFormat,
    color_space: ColorSpace,
    premultiplied: bool,
}

impl TileBatchSender {
    #[expect(
        clippy::too_many_arguments,
        reason = "initial surface geometry, color format, and pacing knobs are distinct required fields"
    )]
    #[must_use]
    pub fn new(
        surface_w: u16,
        surface_h: u16,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
        inflight_window: u16,
        pace_hz: u16,
        now: Instant,
    ) -> Self {
        let w = inflight_window.max(1);
        let mut damage = DirtyRectAccumulator::new(surface_w, surface_h);
        damage.mark_full();
        Self {
            damage,
            pace: PaceBucket::new(pace_hz, now),
            inflight_window: w,
            visible: true,
            needs_full_on_reveal: false,
            batch_seq: 0,
            last_acked_batch_seq: 0,
            surface_gen: 1,
            pending_ack_configure: 0,
            scale_fp8: scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8),
            format,
            color_space,
            premultiplied,
        }
    }

    /// Number of emitted batches not yet acknowledged by `BatchAck.last_batch_seq`.
    #[must_use]
    pub const fn in_flight(&self) -> u32 {
        self.batch_seq.wrapping_sub(self.last_acked_batch_seq)
    }

    /// Maximum batches permitted in flight simultaneously (`inflight_window`).
    #[must_use]
    pub const fn max_inflight(&self) -> u16 {
        self.inflight_window
    }

    /// Remaining open slots in the sliding in-flight window (`inflight_window - in_flight`).
    #[must_use]
    pub const fn available_window(&self) -> u16 {
        let inflight = self.in_flight();
        if inflight >= self.inflight_window as u32 {
            0
        } else {
            self.inflight_window - inflight as u16
        }
    }

    #[must_use]
    pub const fn inflight_window(&self) -> u16 {
        self.inflight_window
    }

    #[must_use]
    pub const fn visible(&self) -> bool {
        self.visible
    }

    #[must_use]
    pub const fn surface_gen(&self) -> u32 {
        self.surface_gen
    }

    #[must_use]
    pub const fn batch_seq(&self) -> u32 {
        self.batch_seq
    }

    #[must_use]
    pub const fn last_acked_batch_seq(&self) -> u32 {
        self.last_acked_batch_seq
    }

    #[must_use]
    pub fn damage(&self) -> &DirtyRectAccumulator {
        &self.damage
    }

    pub fn mark_dirty(&mut self, rect: DirtyRect) {
        self.damage.push(rect);
    }

    pub fn mark_full(&mut self) {
        self.damage.mark_full();
    }

    #[cfg(test)]
    fn set_seq_for_test(&mut self, batch_seq: u32, last_acked_batch_seq: u32) {
        self.batch_seq = batch_seq;
        self.last_acked_batch_seq = last_acked_batch_seq;
    }

    /// Update backing geometry / scale / format, bumping `surface_gen` and marking a mandatory
    /// `FULL_FRAME`.
    #[expect(
        clippy::too_many_arguments,
        reason = "reconfigure updates all independent surface header fields atomically"
    )]
    pub fn reconfigure(
        &mut self,
        surface_w: u16,
        surface_h: u16,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
        ack_configure: u64,
    ) {
        let clamped_scale = scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
        let changed = self.damage.surface_size() != (surface_w, surface_h)
            || self.scale_fp8 != clamped_scale
            || self.format != format
            || self.color_space != color_space
            || self.premultiplied != premultiplied;
        if changed {
            self.surface_gen = self.surface_gen.wrapping_add(1).max(1);
            self.scale_fp8 = clamped_scale;
            self.format = format;
            self.color_space = color_space;
            self.premultiplied = premultiplied;
            self.damage.resize(surface_w, surface_h);
        }
        if ack_configure != 0 {
            self.pending_ack_configure = ack_configure;
        }
    }

    /// Apply one incoming control packet from Stage (`BatchAck`, `Visibility`, `SetPace`,
    /// `RequestFull`, `Configure`).
    pub fn handle_control(&mut self, packet: &RemotePacket, now: Instant) {
        match packet {
            RemotePacket::BatchAck {
                last_batch_seq,
                window,
            } => {
                if let Some(w) = window {
                    if *w > 0 {
                        self.inflight_window = *w;
                    }
                }
                // Wrap-safe sequence-number accounting: accept `last_batch_seq` only if it lies
                // strictly within `(last_acked_batch_seq, batch_seq]`. This both reclaims window
                // slots for batches superseded by a receiver-side `FULL_FRAME` and ignores stale
                // or out-of-range acks after `RequestFull` / `Visibility(true)`.
                let inflight = self.batch_seq.wrapping_sub(self.last_acked_batch_seq);
                if inflight > 0 {
                    let advance = last_batch_seq.wrapping_sub(self.last_acked_batch_seq);
                    if advance > 0 && advance <= inflight {
                        self.last_acked_batch_seq = *last_batch_seq;
                    }
                }
            }
            RemotePacket::Visibility { visible } => {
                if !*visible {
                    self.visible = false;
                    self.needs_full_on_reveal = true;
                } else if !self.visible {
                    self.visible = true;
                    // Reset window floor to current `batch_seq` so reveal can send immediately
                    // while any late pre-hide acks (<= old `batch_seq`) are ignored.
                    self.last_acked_batch_seq = self.batch_seq;
                    if self.needs_full_on_reveal {
                        self.damage.mark_full();
                        self.needs_full_on_reveal = false;
                    }
                }
            }
            RemotePacket::SetPace { hz } => {
                self.pace.set_hz(*hz, now);
            }
            RemotePacket::RequestFull { .. } => {
                self.damage.mark_full();
                // Reset window floor to current `batch_seq` so recovery `FULL_FRAME` can emit
                // immediately while late acks from discarded pre-recovery batches are ignored.
                self.last_acked_batch_seq = self.batch_seq;
            }
            RemotePacket::Configure { serial, .. } if *serial != 0 => {
                self.pending_ack_configure = *serial;
            }
            _ => {}
        }
    }

    #[must_use]
    pub fn can_emit(&mut self, now: Instant) -> bool {
        self.visible
            && !self.damage.is_empty()
            && self.in_flight() < u32::from(self.inflight_window)
            && self.pace.has_token(now)
    }

    /// Snapshot current pixels for the accumulated dirty region and emit one atomic [`TileBatch`]
    /// if `visible && !damage.is_empty() && in_flight() < inflight_window && pace.has_token(now)`.
    ///
    /// Returns `Ok(None)` when idle, hidden, sliding window is full, or paced (`0 bps`).
    pub fn emit_from_framebuffer(
        &mut self,
        framebuffer: &[u8],
        stride: usize,
        now: Instant,
    ) -> Result<Option<TileBatch>, String> {
        if !self.visible
            || self.damage.is_empty()
            || self.in_flight() >= u32::from(self.inflight_window)
        {
            return Ok(None);
        }
        let (surface_w, surface_h) = self.damage.surface_size();
        let min_stride = usize::from(surface_w) * 4;
        if stride < min_stride {
            return Err(format!(
                "framebuffer stride {stride} below surface_w*4 = {min_stride}"
            ));
        }
        let needed = stride
            .checked_mul(usize::from(surface_h))
            .ok_or_else(|| "framebuffer byte size overflow".to_owned())?;
        if framebuffer.len() < needed {
            return Err(format!(
                "framebuffer length {} smaller than required {needed}",
                framebuffer.len()
            ));
        }
        if !self.pace.try_consume(now) {
            return Ok(None);
        }
        let Some((full_frame, dirty_rects)) = self.damage.take() else {
            return Ok(None);
        };

        let mut encoded_rects = Vec::with_capacity(dirty_rects.len());
        let mut scratch = Vec::new();
        for r in dirty_rects {
            let row_bytes = usize::from(r.w) * 4;
            let rect_len = row_bytes * usize::from(r.h);
            scratch.clear();
            scratch.reserve(rect_len);
            for row in 0..usize::from(r.h) {
                let src_y = usize::from(r.y) + row;
                let start = src_y * stride + usize::from(r.x) * 4;
                scratch.extend_from_slice(&framebuffer[start..start + row_bytes]);
            }
            encoded_rects.push(encode_tile_rect(r.x, r.y, r.w, r.h, &scratch)?);
        }

        self.batch_seq = self.batch_seq.wrapping_add(1);
        let ack_configure = std::mem::take(&mut self.pending_ack_configure);
        Ok(Some(TileBatch {
            batch_seq: self.batch_seq,
            surface_gen: self.surface_gen,
            ack_configure,
            surface_w,
            surface_h,
            scale_fp8: self.scale_fp8,
            format: self.format,
            color_space: self.color_space,
            full_frame,
            premultiplied: self.premultiplied,
            rects: encoded_rects,
        }))
    }
}

/// Compress 4-byte pixel data using run-length encoding (`[count: u8 (1..=255), px: 4 bytes]`).
///
/// Any trailing bytes beyond an exact multiple of 4 are ignored.
#[must_use]
pub fn encode_rle4(pixels: &[u8]) -> Vec<u8> {
    let (chunks, _) = pixels.as_chunks::<4>();
    let Some((&first, rest)) = chunks.split_first() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(pixels.len().min(64 * 1024));
    let mut cur: [u8; 4] = first;
    let mut count: u8 = 1;

    for &px in rest {
        if px == cur && count < u8::MAX {
            count += 1;
        } else {
            out.push(count);
            out.extend_from_slice(&cur);
            cur = px;
            count = 1;
        }
    }
    out.push(count);
    out.extend_from_slice(&cur);
    out
}

/// Decompress an [`encode_rle4`] stream into an exact `expected_len`-byte RGBA/BGRA buffer.
///
/// Validates run counts, total decoded length, and stream framing before allocating the output
/// buffer so corrupt or malicious payloads cannot cause panics or OOM.
pub fn decode_rle4(encoded: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if !expected_len.is_multiple_of(4) {
        return Err(format!(
            "RLE4 expected_len {expected_len} is not a multiple of 4"
        ));
    }
    if expected_len > MAX_DECODED_FRAME_BYTES {
        return Err(format!(
            "RLE4 expected_len {expected_len} exceeds maximum {MAX_DECODED_FRAME_BYTES}"
        ));
    }
    if !encoded.len().is_multiple_of(5) {
        return Err(format!(
            "truncated RLE4 stream: length {} is not a multiple of 5",
            encoded.len()
        ));
    }

    // Pass 1: verify every run is valid and the exact total equals `expected_len` before allocating.
    let (runs, _) = encoded.as_chunks::<5>();
    let mut total: usize = 0;
    for chunk in runs {
        let count = chunk[0] as usize;
        if count == 0 {
            return Err("invalid RLE4 run with count 0".to_owned());
        }
        let run_bytes = count
            .checked_mul(4)
            .ok_or_else(|| "RLE4 run byte count overflow".to_owned())?;
        total = total
            .checked_add(run_bytes)
            .ok_or_else(|| "RLE4 decoded length overflow".to_owned())?;
        if total > expected_len {
            return Err(format!(
                "RLE4 decoded length exceeds expected_len ({total} > {expected_len})"
            ));
        }
    }
    if total != expected_len {
        return Err(format!(
            "RLE4 decoded length mismatch (got {total}, expected {expected_len})"
        ));
    }

    // Pass 2: materialize exact validated buffer.
    let mut out = Vec::with_capacity(expected_len);
    for chunk in runs {
        let count = chunk[0] as usize;
        let px = &chunk[1..5];
        for _ in 0..count {
            out.extend_from_slice(px);
        }
    }
    debug_assert_eq!(out.len(), expected_len);
    Ok(out)
}

/// Compress raw pixel bytes using raw RFC 1951 Deflate (`flate2`, `Compression::fast()` level 1).
pub fn encode_deflate(pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(pixels)
        .map_err(|e| format!("failed encoding raw Deflate payload: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("failed finishing raw Deflate payload: {e}"))
}

/// Decompress a raw RFC 1951 Deflate stream into an exact `expected_len`-byte RGBA/BGRA buffer.
///
/// Guards against zip-bombs and truncated streams via `take(expected_len + 1)` and validates
/// `expected_len <= MAX_DECODED_FRAME_BYTES` before reading.
pub fn decode_deflate(encoded: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if !expected_len.is_multiple_of(4) {
        return Err(format!(
            "Deflate expected_len {expected_len} is not a multiple of 4"
        ));
    }
    if expected_len > MAX_DECODED_FRAME_BYTES {
        return Err(format!(
            "Deflate expected_len {expected_len} exceeds maximum {MAX_DECODED_FRAME_BYTES}"
        ));
    }
    let decoder = DeflateDecoder::new(encoded);
    let mut limited = decoder.take((expected_len as u64).saturating_add(1));
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024));
    limited
        .read_to_end(&mut out)
        .map_err(|e| format!("invalid raw Deflate stream: {e}"))?;
    if out.len() > expected_len {
        return Err(format!(
            "Deflate decoded length exceeds expected_len (>{expected_len}; zip-bomb rejected)"
        ));
    }
    if out.len() != expected_len {
        return Err(format!(
            "Deflate decoded length mismatch (got {}, expected {expected_len})",
            out.len()
        ));
    }
    Ok(out)
}

/// Encode one tightly-packed 4-byte-per-pixel rectangle into a [`TileRect`], automatically
/// selecting `SOLID_FILL` (4 B), `Raw` (small rects or incompressible), `Rle4`, or raw `Deflate`
/// (level 1), falling back to `Raw` if compression saves less than 5%.
pub fn encode_tile_rect(x: u16, y: u16, w: u16, h: u16, pixels: &[u8]) -> Result<TileRect, String> {
    if w == 0 || h == 0 {
        return Err(format!("empty tile rect {w}x{h}"));
    }
    let expected = usize::from(w)
        .checked_mul(usize::from(h))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "tile rect pixel byte length overflow".to_owned())?;
    if pixels.len() != expected {
        return Err(format!(
            "tile rect {w}x{h} payload length {} != expected {expected}",
            pixels.len()
        ));
    }
    let (chunks, _) = pixels.as_chunks::<4>();
    if let Some((&first, rest)) = chunks.split_first() {
        if rest.iter().all(|&px| px == first) {
            return Ok(TileRect {
                x,
                y,
                w,
                h,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: first.to_vec(),
            });
        }
    }
    if usize::from(w) * usize::from(h) <= 64 {
        return Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: pixels.to_vec(),
        });
    }

    let rle = encode_rle4(pixels);
    let deflate = encode_deflate(pixels)?;
    let (best_codec, best_payload) = if deflate.len() < rle.len() {
        (FrameEncoding::Deflate, deflate)
    } else {
        (FrameEncoding::Rle4, rle)
    };
    if best_payload.len().saturating_mul(100) < expected.saturating_mul(95) {
        Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: best_codec,
            solid_fill: false,
            payload: best_payload,
        })
    } else {
        Ok(TileRect {
            x,
            y,
            w,
            h,
            codec: FrameEncoding::Raw,
            solid_fill: false,
            payload: pixels.to_vec(),
        })
    }
}

/// Generic scanline cover check over any rectangle slice that avoids allocating an intermediate
/// rect-bounds `Vec`.
///
/// Accepts either one full-surface rect (O(N) bounds check, zero heap allocation) or an
/// exact/overlapping multi-rect cover (e.g. 4 quadrants) via scanline interval merging,
/// rejecting any out-of-bounds/empty rect or partial-only `FULL_FRAME`.
#[must_use]
pub(crate) fn full_frame_rects_cover_surface<T>(
    surface_w: u32,
    surface_h: u32,
    rects: &[T],
    bounds: impl Fn(&T) -> (u32, u32, u32, u32),
) -> bool {
    if surface_w == 0 || surface_h == 0 || rects.is_empty() {
        return false;
    }
    let mut area_sum: u64 = 0;
    let mut has_full = false;
    for rect in rects {
        let (x, y, w, h) = bounds(rect);
        if w == 0 || h == 0 {
            return false;
        }
        let Some(x1) = x.checked_add(w) else {
            return false;
        };
        let Some(y1) = y.checked_add(h) else {
            return false;
        };
        if x1 > surface_w || y1 > surface_h {
            return false;
        }
        if x == 0 && y == 0 && w == surface_w && h == surface_h {
            has_full = true;
        }
        area_sum = area_sum.saturating_add(u64::from(w) * u64::from(h));
    }
    if has_full {
        return true;
    }
    let surface_area = u64::from(surface_w) * u64::from(surface_h);
    if area_sum < surface_area {
        return false;
    }

    let mut ys: Vec<u32> = Vec::with_capacity(rects.len() * 2);
    for rect in rects {
        let (_, y, _, h) = bounds(rect);
        ys.push(y);
        ys.push(y + h);
    }
    ys.sort_unstable();
    ys.dedup();
    if ys.first() != Some(&0) || ys.last() != Some(&surface_h) {
        return false;
    }

    let mut xs: Vec<(u32, u32)> = Vec::with_capacity(rects.len());
    for pair in ys.windows(2) {
        let (y0, y1) = (pair[0], pair[1]);
        if y0 == y1 {
            continue;
        }
        xs.clear();
        for rect in rects {
            let (rx, ry, rw, rh) = bounds(rect);
            if ry <= y0 && ry + rh >= y1 {
                xs.push((rx, rx + rw));
            }
        }
        xs.sort_unstable_by_key(|&(x0, _)| x0);
        let mut covered_x = 0u32;
        for &(x0, x1) in &xs {
            if x0 > covered_x {
                return false;
            }
            covered_x = covered_x.max(x1);
            if covered_x >= surface_w {
                break;
            }
        }
        if covered_x < surface_w {
            return false;
        }
    }
    true
}

/// Verify that a `FULL_FRAME` rect set completely covers every pixel of `(0, 0, surface_w, surface_h)`.
///
/// Accepts either one full-surface rect (O(1) fast path) or an exact/overlapping multi-rect
/// cover (e.g. 4 quadrants) via scanline interval merging, rejecting partial-only `FULL_FRAME`s
/// that would drop older queued patches or leave freshly allocated textures uninitialized.
#[must_use]
pub fn full_frame_covers_surface(
    surface_w: u32,
    surface_h: u32,
    rects: &[(u32, u32, u32, u32)],
) -> bool {
    full_frame_rects_cover_surface(surface_w, surface_h, rects, |&r| r)
}

/// Validate and decode a wire [`TileBatch`] into an atomic CPU [`PixelBatch`].
pub fn decode_tile_batch(batch: TileBatch, max_dim: u32) -> Result<PixelBatch, String> {
    let dim_cap = max_dim.clamp(1, MAX_RING_DIM);
    if batch.surface_w == 0
        || u32::from(batch.surface_w) > dim_cap
        || batch.surface_h == 0
        || u32::from(batch.surface_h) > dim_cap
    {
        return Err(format!(
            "remote TileBatch dimensions {}x{} out of range 1..={dim_cap}",
            batch.surface_w, batch.surface_h
        ));
    }
    if batch.scale_fp8 == 0 {
        return Err("remote TileBatch scale_fp8 must be non-zero".to_owned());
    }
    let scale_fp8 = batch.scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
    if batch.rects.is_empty() || batch.rects.len() > MAX_BATCH_RECTS {
        return Err(format!(
            "remote TileBatch rect_count {} out of range 1..={MAX_BATCH_RECTS}",
            batch.rects.len()
        ));
    }
    if batch.full_frame
        && !full_frame_rects_cover_surface(
            u32::from(batch.surface_w),
            u32::from(batch.surface_h),
            &batch.rects,
            |r| {
                (
                    u32::from(r.x),
                    u32::from(r.y),
                    u32::from(r.w),
                    u32::from(r.h),
                )
            },
        )
    {
        return Err(format!(
            "remote FULL_FRAME TileBatch rects do not cover full surface {}x{}",
            batch.surface_w, batch.surface_h
        ));
    }

    let mut total_decoded_bytes: usize = 0;
    let mut rects = Vec::with_capacity(batch.rects.len());
    for rect in batch.rects {
        if rect.w == 0 || rect.h == 0 {
            return Err(format!("empty TileRect {}x{}", rect.w, rect.h));
        }
        let end_x = u32::from(rect.x) + u32::from(rect.w);
        let end_y = u32::from(rect.y) + u32::from(rect.h);
        if end_x > u32::from(batch.surface_w) || end_y > u32::from(batch.surface_h) {
            return Err(format!(
                "TileRect ({}, {}, {}x{}) out of surface bounds {}x{}",
                rect.x, rect.y, rect.w, rect.h, batch.surface_w, batch.surface_h
            ));
        }
        let stride = u32::from(rect.w) * 4;
        let expected_len = (stride as usize)
            .checked_mul(usize::from(rect.h))
            .ok_or_else(|| "TileRect decoded byte length overflow".to_owned())?;
        total_decoded_bytes = total_decoded_bytes
            .checked_add(expected_len)
            .ok_or_else(|| "TileBatch decoded byte length overflow".to_owned())?;
        if total_decoded_bytes > MAX_DECODED_FRAME_BYTES {
            return Err(format!(
                "TileBatch total decoded bytes {total_decoded_bytes} exceeds limit {MAX_DECODED_FRAME_BYTES}"
            ));
        }

        let data = if rect.solid_fill {
            if rect.payload.len() != 4 {
                return Err(format!(
                    "SOLID_FILL TileRect payload length {} != 4",
                    rect.payload.len()
                ));
            }
            let px: [u8; 4] = [
                rect.payload[0],
                rect.payload[1],
                rect.payload[2],
                rect.payload[3],
            ];
            let mut out = vec![0u8; expected_len];
            for dst in out.as_chunks_mut::<4>().0 {
                *dst = px;
            }
            out
        } else {
            match rect.codec {
                FrameEncoding::Raw => {
                    if rect.payload.len() != expected_len {
                        return Err(format!(
                            "Raw TileRect payload length {} != expected {expected_len}",
                            rect.payload.len()
                        ));
                    }
                    rect.payload
                }
                FrameEncoding::Rle4 => decode_rle4(&rect.payload, expected_len)?,
                FrameEncoding::Deflate => decode_deflate(&rect.payload, expected_len)?,
            }
        };

        rects.push(PixelRectUpdate {
            x: u32::from(rect.x),
            y: u32::from(rect.y),
            width: u32::from(rect.w),
            height: u32::from(rect.h),
            stride,
            data,
        });
    }

    Ok(PixelBatch {
        batch_seq: batch.batch_seq,
        surface_gen: batch.surface_gen,
        width: u32::from(batch.surface_w),
        height: u32::from(batch.surface_h),
        scale_fp8,
        format: batch.format,
        color_space: batch.color_space,
        premultiplied: batch.premultiplied,
        full_frame: batch.full_frame,
        ack_configure: (batch.ack_configure != 0).then_some(batch.ack_configure),
        rects,
    })
}

fn encode_format_u8(format: PixelFormat) -> u8 {
    match format {
        PixelFormat::Rgba8 => 0,
        PixelFormat::Bgra8 => 1,
        PixelFormat::Xrgb8 => 2,
    }
}

fn decode_format_u8(raw: u8) -> Result<PixelFormat, String> {
    match raw {
        0 => Ok(PixelFormat::Rgba8),
        1 => Ok(PixelFormat::Bgra8),
        2 => Ok(PixelFormat::Xrgb8),
        other => Err(format!("invalid remote PixelFormat tag {other}")),
    }
}

fn encode_color_space_u8(cs: ColorSpace) -> u8 {
    match cs {
        ColorSpace::Srgb => 0,
        ColorSpace::DisplayP3 => 1,
        ColorSpace::Bt709Limited => 2,
        ColorSpace::Bt709Full => 3,
    }
}

fn decode_color_space_u8(raw: u8) -> Result<ColorSpace, String> {
    match raw {
        0 => Ok(ColorSpace::Srgb),
        1 => Ok(ColorSpace::DisplayP3),
        2 => Ok(ColorSpace::Bt709Limited),
        3 => Ok(ColorSpace::Bt709Full),
        other => Err(format!("invalid remote ColorSpace tag {other}")),
    }
}

fn encode_encoding_u8(encoding: FrameEncoding) -> u8 {
    match encoding {
        FrameEncoding::Raw => 0,
        FrameEncoding::Rle4 => 1,
        FrameEncoding::Deflate => 2,
    }
}

fn decode_encoding_u8(raw: u8) -> Result<FrameEncoding, String> {
    match raw {
        0 => Ok(FrameEncoding::Raw),
        1 => Ok(FrameEncoding::Rle4),
        2 => Ok(FrameEncoding::Deflate),
        3 => Err("unsupported reserved tile codec 3 (Lz4Reserved)".to_owned()),
        4 => Err("unsupported reserved tile codec 4 (ZstdReserved)".to_owned()),
        other => Err(format!("invalid remote tile codec tag {other}")),
    }
}

enum WritePacketError {
    /// Rejected before writing any bytes (e.g. control JSON > 64 KiB): non-fatal to the socket.
    DroppedPacket(String),
    /// Transport I/O failure during write/flush: fatal to the connection.
    Io(String),
}

impl WritePacketError {
    fn into_string(self) -> String {
        match self {
            Self::DroppedPacket(s) | Self::Io(s) => s,
        }
    }
}

/// Write one length-prefixed [`RemotePacket`] (`[len: u32 LE][kind: u8][body...]`) to `w`.
///
/// Rejects invalid/oversized packets before writing any bytes to `w`.
pub fn write_packet<W: Write>(w: &mut W, packet: &RemotePacket) -> Result<(), String> {
    write_packet_inner(w, packet).map_err(WritePacketError::into_string)
}

fn write_packet_inner<W: Write>(w: &mut W, packet: &RemotePacket) -> Result<(), WritePacketError> {
    match packet {
        RemotePacket::TileBatch(batch) => {
            if batch.rects.is_empty() || batch.rects.len() > MAX_BATCH_RECTS {
                return Err(WritePacketError::DroppedPacket(format!(
                    "TileBatch rect_count {} out of range 1..={MAX_BATCH_RECTS}",
                    batch.rects.len()
                )));
            }
            if batch.scale_fp8 == 0 {
                return Err(WritePacketError::DroppedPacket(
                    "TileBatch scale_fp8 must be non-zero".to_owned(),
                ));
            }
            let mut wire_len: usize = 1 + TILE_BATCH_HEADER_BYTES;
            for rect in &batch.rects {
                if rect.solid_fill && rect.payload.len() != 4 {
                    return Err(WritePacketError::DroppedPacket(format!(
                        "SOLID_FILL TileRect payload length {} != 4",
                        rect.payload.len()
                    )));
                }
                let _ = u32::try_from(rect.payload.len()).map_err(|_| {
                    WritePacketError::DroppedPacket(
                        "TileRect payload length exceeds u32".to_owned(),
                    )
                })?;
                wire_len = wire_len
                    .checked_add(TILE_RECT_HEADER_BYTES)
                    .and_then(|n| n.checked_add(rect.payload.len()))
                    .ok_or_else(|| {
                        WritePacketError::DroppedPacket("TileBatch wire length overflow".to_owned())
                    })?;
            }
            if wire_len > MAX_REMOTE_PACKET_BYTES {
                return Err(WritePacketError::DroppedPacket(format!(
                    "remote packet size {wire_len} exceeds limit {MAX_REMOTE_PACKET_BYTES}"
                )));
            }
            let len_u32 = u32::try_from(wire_len).map_err(|_| {
                WritePacketError::DroppedPacket("remote packet length exceeds u32".to_owned())
            })?;
            let mut batch_flags: u16 = 0;
            if batch.full_frame {
                batch_flags |= BATCH_FLAG_FULL_FRAME;
            }
            if batch.premultiplied {
                batch_flags |= BATCH_FLAG_PREMULTIPLIED;
            }
            let rect_count_u16 = batch.rects.len() as u16;

            let mut hdr = [0u8; 4 + 1 + TILE_BATCH_HEADER_BYTES];
            hdr[0..4].copy_from_slice(&len_u32.to_le_bytes());
            hdr[4] = WIRE_KIND_TILE_BATCH;
            hdr[5..9].copy_from_slice(&batch.batch_seq.to_le_bytes());
            hdr[9..13].copy_from_slice(&batch.surface_gen.to_le_bytes());
            hdr[13..21].copy_from_slice(&batch.ack_configure.to_le_bytes());
            hdr[21..23].copy_from_slice(&batch.surface_w.to_le_bytes());
            hdr[23..25].copy_from_slice(&batch.surface_h.to_le_bytes());
            hdr[25..27].copy_from_slice(&batch.scale_fp8.to_le_bytes());
            hdr[27] = encode_format_u8(batch.format);
            hdr[28] = encode_color_space_u8(batch.color_space);
            hdr[29..31].copy_from_slice(&batch_flags.to_le_bytes());
            hdr[31..33].copy_from_slice(&rect_count_u16.to_le_bytes());
            hdr[33..37].copy_from_slice(&0u32.to_le_bytes());

            w.write_all(&hdr).map_err(|e| {
                WritePacketError::Io(format!("failed writing TileBatch header: {e}"))
            })?;
            for rect in &batch.rects {
                let mut rh = [0u8; TILE_RECT_HEADER_BYTES];
                rh[0..2].copy_from_slice(&rect.x.to_le_bytes());
                rh[2..4].copy_from_slice(&rect.y.to_le_bytes());
                rh[4..6].copy_from_slice(&rect.w.to_le_bytes());
                rh[6..8].copy_from_slice(&rect.h.to_le_bytes());
                rh[8] = encode_encoding_u8(rect.codec);
                rh[9] = if rect.solid_fill {
                    RECT_FLAG_SOLID_FILL
                } else {
                    0
                };
                rh[10..12].copy_from_slice(&0u16.to_le_bytes());
                rh[12..16].copy_from_slice(&(rect.payload.len() as u32).to_le_bytes());
                w.write_all(&rh).map_err(|e| {
                    WritePacketError::Io(format!("failed writing TileRect header: {e}"))
                })?;
                w.write_all(&rect.payload).map_err(|e| {
                    WritePacketError::Io(format!("failed writing TileRect payload: {e}"))
                })?;
            }
            w.flush().map_err(|e| {
                WritePacketError::Io(format!("failed flushing TileBatch packet: {e}"))
            })?;
            Ok(())
        }
        _ => {
            let json = serde_json::to_vec(packet).map_err(|e| {
                WritePacketError::DroppedPacket(format!("failed serializing remote packet: {e}"))
            })?;
            let wire_len = 1usize.checked_add(json.len()).ok_or_else(|| {
                WritePacketError::DroppedPacket("remote packet size overflow".to_owned())
            })?;
            if wire_len > MAX_REMOTE_JSON_BYTES {
                return Err(WritePacketError::DroppedPacket(format!(
                    "remote JSON control packet size {wire_len} exceeds limit {MAX_REMOTE_JSON_BYTES}"
                )));
            }
            let len_u32 = u32::try_from(wire_len).map_err(|_| {
                WritePacketError::DroppedPacket("remote packet length exceeds u32".to_owned())
            })?;
            w.write_all(&len_u32.to_le_bytes()).map_err(|e| {
                WritePacketError::Io(format!("failed writing remote packet length: {e}"))
            })?;
            w.write_all(&[WIRE_KIND_JSON]).map_err(|e| {
                WritePacketError::Io(format!("failed writing remote packet tag: {e}"))
            })?;
            w.write_all(&json).map_err(|e| {
                WritePacketError::Io(format!("failed writing remote packet body: {e}"))
            })?;
            w.flush()
                .map_err(|e| WritePacketError::Io(format!("failed flushing remote packet: {e}")))?;
            Ok(())
        }
    }
}

/// Read one length-prefixed [`RemotePacket`] (`[len: u32 LE][kind: u8][body...]`) from `r`.
///
/// Validates lengths, header fields, rect bounds, and remaining wire bytes before allocating
/// payload buffers so corrupt or hostile inputs never panic or over-allocate.
pub fn read_packet<R: Read>(r: &mut R) -> Result<RemotePacket, String> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)
        .map_err(|e| format!("failed reading remote packet length: {e}"))?;
    let wire_len = u32::from_le_bytes(len_buf) as usize;
    if wire_len == 0 {
        return Err("empty remote packet (length 0)".to_owned());
    }
    if wire_len > MAX_REMOTE_PACKET_BYTES {
        return Err(format!(
            "remote packet size {wire_len} exceeds maximum {MAX_REMOTE_PACKET_BYTES}"
        ));
    }

    let mut kind = [0u8; 1];
    r.read_exact(&mut kind)
        .map_err(|e| format!("failed reading remote packet kind: {e}"))?;

    match kind[0] {
        WIRE_KIND_JSON => {
            if wire_len > MAX_REMOTE_JSON_BYTES {
                return Err(format!(
                    "remote JSON packet size {wire_len} exceeds maximum {MAX_REMOTE_JSON_BYTES}"
                ));
            }
            let mut body = vec![0u8; wire_len - 1];
            r.read_exact(&mut body)
                .map_err(|e| format!("failed reading remote JSON body: {e}"))?;
            let pkt: RemotePacket = serde_json::from_slice(&body)
                .map_err(|e| format!("invalid remote JSON packet: {e}"))?;
            Ok(pkt)
        }
        WIRE_KIND_TILE_BATCH => {
            let min_len = 1 + TILE_BATCH_HEADER_BYTES;
            if wire_len < min_len {
                return Err(format!(
                    "truncated TileBatch packet ({wire_len} < {min_len})"
                ));
            }
            let mut hdr = [0u8; TILE_BATCH_HEADER_BYTES];
            r.read_exact(&mut hdr)
                .map_err(|e| format!("failed reading TileBatch header: {e}"))?;
            let batch_seq = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let surface_gen = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let ack_configure = u64::from_le_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            let surface_w = u16::from_le_bytes([hdr[16], hdr[17]]);
            let surface_h = u16::from_le_bytes([hdr[18], hdr[19]]);
            let scale_fp8 = u16::from_le_bytes([hdr[20], hdr[21]]);
            let format = decode_format_u8(hdr[22])?;
            let color_space = decode_color_space_u8(hdr[23])?;
            let batch_flags = u16::from_le_bytes([hdr[24], hdr[25]]);
            let rect_count = u16::from_le_bytes([hdr[26], hdr[27]]) as usize;
            let reserved = u32::from_le_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);

            if batch_flags & !BATCH_FLAGS_KNOWN_MASK != 0 {
                return Err(format!("unknown TileBatch batch_flags 0x{batch_flags:04x}"));
            }
            if reserved != 0 {
                return Err(format!(
                    "non-zero TileBatch reserved field 0x{reserved:08x}"
                ));
            }
            if surface_w == 0
                || u32::from(surface_w) > MAX_RING_DIM
                || surface_h == 0
                || u32::from(surface_h) > MAX_RING_DIM
            {
                return Err(format!(
                    "TileBatch dimensions {surface_w}x{surface_h} out of range 1..={MAX_RING_DIM}"
                ));
            }
            if scale_fp8 == 0 {
                return Err("TileBatch scale_fp8 must be non-zero".to_owned());
            }
            if rect_count == 0 || rect_count > MAX_BATCH_RECTS {
                return Err(format!(
                    "TileBatch rect_count {rect_count} out of range 1..={MAX_BATCH_RECTS}"
                ));
            }

            let mut rem = wire_len - min_len;
            let min_rects_bytes = rect_count * TILE_RECT_HEADER_BYTES;
            if rem < min_rects_bytes {
                return Err(format!(
                    "TileBatch truncated before {rect_count} rect headers ({rem} < {min_rects_bytes})"
                ));
            }

            let mut rects = Vec::with_capacity(rect_count);
            for idx in 0..rect_count {
                let mut rh = [0u8; TILE_RECT_HEADER_BYTES];
                r.read_exact(&mut rh)
                    .map_err(|e| format!("failed reading TileRect[{idx}] header: {e}"))?;
                rem -= TILE_RECT_HEADER_BYTES;

                let x = u16::from_le_bytes([rh[0], rh[1]]);
                let y = u16::from_le_bytes([rh[2], rh[3]]);
                let w = u16::from_le_bytes([rh[4], rh[5]]);
                let h = u16::from_le_bytes([rh[6], rh[7]]);
                let codec = decode_encoding_u8(rh[8])?;
                let rect_flags = rh[9];
                let pad = u16::from_le_bytes([rh[10], rh[11]]);
                let payload_len = u32::from_le_bytes([rh[12], rh[13], rh[14], rh[15]]) as usize;

                if rect_flags & !RECT_FLAGS_KNOWN_MASK != 0 {
                    return Err(format!(
                        "unknown TileRect[{idx}] rect_flags 0x{rect_flags:02x}"
                    ));
                }
                if pad != 0 {
                    return Err(format!("non-zero TileRect[{idx}] pad 0x{pad:04x}"));
                }
                if w == 0
                    || h == 0
                    || u32::from(x) + u32::from(w) > u32::from(surface_w)
                    || u32::from(y) + u32::from(h) > u32::from(surface_h)
                {
                    return Err(format!(
                        "TileRect[{idx}] ({x},{y} {w}x{h}) out of surface bounds {surface_w}x{surface_h}"
                    ));
                }
                let solid_fill = (rect_flags & RECT_FLAG_SOLID_FILL) != 0;
                if solid_fill && payload_len != 4 {
                    return Err(format!(
                        "TileRect[{idx}] SOLID_FILL payload_len {payload_len} != 4"
                    ));
                }

                let remaining_hdrs = (rect_count - 1 - idx) * TILE_RECT_HEADER_BYTES;
                if payload_len > rem.saturating_sub(remaining_hdrs) {
                    return Err(format!(
                        "TileRect[{idx}] payload_len {payload_len} exceeds remaining batch bytes"
                    ));
                }
                let mut payload = vec![0u8; payload_len];
                r.read_exact(&mut payload).map_err(|e| {
                    format!("failed reading TileRect[{idx}] payload ({payload_len} bytes): {e}")
                })?;
                rem -= payload_len;

                rects.push(TileRect {
                    x,
                    y,
                    w,
                    h,
                    codec,
                    solid_fill,
                    payload,
                });
            }
            if rem != 0 {
                return Err(format!(
                    "TileBatch has {rem} unconsumed trailing bytes after {rect_count} rects"
                ));
            }

            Ok(RemotePacket::TileBatch(TileBatch {
                batch_seq,
                surface_gen,
                ack_configure,
                surface_w,
                surface_h,
                scale_fp8,
                format,
                color_space,
                full_frame: (batch_flags & BATCH_FLAG_FULL_FRAME) != 0,
                premultiplied: (batch_flags & BATCH_FLAG_PREMULTIPLIED) != 0,
                rects,
            }))
        }
        other => Err(format!("unknown remote wire packet kind 0x{other:02x}")),
    }
}

/// Attempt to decode one length-prefixed [`RemotePacket`] from the front of `buf`, draining
/// its exact wire bytes on success and returning `Ok(None)` when more bytes are needed.
///
/// Validates header length bounds immediately so corrupt frames fail fast without waiting for
/// oversized buffers, and delegates full frame parsing to [`read_packet`].
pub fn try_read_packet_from_buf(buf: &mut Vec<u8>) -> Result<Option<RemotePacket>, String> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let wire_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if wire_len == 0 {
        return Err("empty remote packet (length 0)".to_owned());
    }
    if wire_len > MAX_REMOTE_PACKET_BYTES {
        return Err(format!(
            "remote packet size {wire_len} exceeds maximum {MAX_REMOTE_PACKET_BYTES}"
        ));
    }
    if buf.len() >= 5 && buf[4] == WIRE_KIND_JSON && wire_len > MAX_REMOTE_JSON_BYTES {
        return Err(format!(
            "remote JSON packet size {wire_len} exceeds maximum {MAX_REMOTE_JSON_BYTES}"
        ));
    }
    let Some(total) = 4usize.checked_add(wire_len) else {
        return Err("remote packet size overflow".to_owned());
    };
    if buf.len() < total {
        return Ok(None);
    }
    let pkt = read_packet(&mut std::io::Cursor::new(&buf[..total]))?;
    buf.drain(..total);
    Ok(Some(pkt))
}

/// Validate a remote stream endpoint address (`host:port`, `unix:/path`, or `/path`).
///
/// Unauthenticated TCP endpoints are restricted to loopback hosts (`localhost`, `127.0.0.0/8`,
/// `[::1]` / `::1`) until authenticated bus transport lands.
pub fn validate_remote_addr(addr: &str) -> Result<(), String> {
    let addr = addr.trim();
    if let Some(path) = addr.strip_prefix("unix:") {
        if path.is_empty() {
            return Err("remote stream: empty unix socket path".to_owned());
        }
        return Ok(());
    }
    if addr.starts_with('/') || addr.starts_with("./") {
        return Ok(());
    }
    let Some((host, port)) = addr.rsplit_once(':') else {
        return Err(format!(
            "remote stream: {addr:?} is neither host:port, unix:/path nor /path"
        ));
    };
    if host.is_empty() || port.parse::<u16>().is_err() {
        return Err(format!(
            "remote stream: {addr:?} is neither host:port, unix:/path nor /path"
        ));
    }
    if is_loopback_tcp_host(host) {
        Ok(())
    } else {
        Err(format!(
            "remote stream: non-loopback TCP endpoint {addr:?} is rejected by loopback-only policy \
             (only localhost, 127.0.0.0/8, and [::1] are allowed until authenticated bus transport lands)"
        ))
    }
}

fn is_loopback_tcp_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.starts_with('[') || host.ends_with(']') {
        return host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inner| inner.parse::<Ipv6Addr>().ok())
            .is_some_and(|ip| ip.is_loopback());
    }
    host.parse::<IpAddr>()
        .ok()
        .is_some_and(|ip| ip.is_loopback())
}

fn verify_loopback_addrs(
    addr: &str,
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    let mut verified = Vec::new();
    for sa in addrs {
        if !sa.ip().is_loopback() {
            return Err(format!(
                "remote TCP endpoint {addr} resolved to non-loopback address {sa}; \
                 rejected by loopback-only policy until authenticated bus transport lands"
            ));
        }
        verified.push(sa);
    }
    if verified.is_empty() {
        return Err(format!("remote TCP endpoint {addr} resolved to no address"));
    }
    Ok(verified)
}

enum RemoteTransport {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl RemoteTransport {
    fn connect(addr: &str) -> Result<Self, String> {
        let addr = addr.trim();
        if let Some(unix_path) = addr.strip_prefix("unix:") {
            if unix_path.is_empty() {
                return Err("remote stream: empty unix socket path".to_owned());
            }
            let stream = UnixStream::connect(unix_path)
                .map_err(|e| format!("failed connecting to remote Unix socket {unix_path}: {e}"))?;
            local_sock::verify_peer_uid(&stream, local_sock::current_euid()).map_err(|e| {
                let _ = stream.shutdown(Shutdown::Both);
                format!("remote Unix socket {unix_path} peer UID verification failed: {e}")
            })?;
            Ok(Self::Unix(stream))
        } else if addr.starts_with('/') || addr.starts_with("./") {
            let stream = UnixStream::connect(addr)
                .map_err(|e| format!("failed connecting to remote Unix socket {addr}: {e}"))?;
            local_sock::verify_peer_uid(&stream, local_sock::current_euid()).map_err(|e| {
                let _ = stream.shutdown(Shutdown::Both);
                format!("remote Unix socket {addr} peer UID verification failed: {e}")
            })?;
            Ok(Self::Unix(stream))
        } else {
            validate_remote_addr(addr)?;
            let resolved: Vec<SocketAddr> = match addr.rsplit_once(':') {
                Some((host, port_str)) if !host.starts_with('[') && host.contains(':') => {
                    let ip = host
                        .parse::<Ipv6Addr>()
                        .map_err(|e| format!("invalid IPv6 address in {addr}: {e}"))?;
                    let port = port_str
                        .parse::<u16>()
                        .map_err(|e| format!("invalid port in {addr}: {e}"))?;
                    vec![SocketAddr::new(IpAddr::V6(ip), port)]
                }
                _ => addr
                    .to_socket_addrs()
                    .map_err(|e| format!("failed resolving remote TCP endpoint {addr}: {e}"))?
                    .collect(),
            };
            let addrs = verify_loopback_addrs(addr, resolved)?;
            let mut last_err = format!("remote TCP endpoint {addr} resolved to no address");
            for sa in addrs {
                match TcpStream::connect_timeout(&sa, TCP_CONNECT_TIMEOUT) {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        return Ok(Self::Tcp(stream));
                    }
                    Err(e) => {
                        last_err = format!("failed connecting to remote TCP endpoint {addr}: {e}");
                    }
                }
            }
            Err(last_err)
        }
    }

    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
            Self::Unix(s) => s.try_clone().map(Self::Unix),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }

    fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            Self::Unix(s) => s.shutdown(how),
        }
    }
}

impl Read for RemoteTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RemoteTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

struct ShutdownReader {
    inner: RemoteTransport,
    shutdown: Arc<AtomicBool>,
}

impl Read for ShutdownReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                // Never return ErrorKind::Interrupted here: Read::read_exact retries EINTR forever.
                return Err(std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "remote stream client shutting down",
                ));
            }
            match self.inner.read(buf) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

enum QueuedRemote {
    Event(RemoteStreamEvent),
    BatchSlot,
}

enum PushBatchOutcome {
    Queued,
    DroppedAwaitingFull,
    OverflowRequestFull,
}

struct RemoteEventQueue {
    items: VecDeque<QueuedRemote>,
    pending_batches: VecDeque<PixelBatch>,
    /// Decoded pixel bytes belonging strictly to queued delta (non-`FULL_FRAME`) patches.
    /// Kept separate from the single `FULL_FRAME` baseline so large Retina full frames (up to
    /// `MAX_DECODED_FRAME_BYTES`) never trip the delta cap on the very next small patch.
    queued_delta_bytes: usize,
    max_queued_batches: usize,
    max_queued_bytes: usize,
    awaiting_full: bool,
    /// Highest `ack_configure` observed on batches discarded during overflow or `awaiting_full`,
    /// preserved and re-attached to the next `FULL_FRAME` so configure acks are never lost.
    dropped_max_ack: Option<u64>,
}

impl Default for RemoteEventQueue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            pending_batches: VecDeque::new(),
            queued_delta_bytes: 0,
            max_queued_batches: MAX_QUEUED_TILE_BATCHES,
            max_queued_bytes: MAX_QUEUED_TILE_BYTES_DESKTOP,
            awaiting_full: false,
            dropped_max_ack: None,
        }
    }
}

fn batch_byte_len(batch: &PixelBatch) -> usize {
    batch.rects.iter().map(|r| r.data.len()).sum()
}

fn fold_max_ack(dst: &mut Option<u64>, incoming: Option<u64>) {
    if let Some(a) = incoming {
        *dst = Some(dst.map_or(a, |cur| cur.max(a)));
    }
}

impl RemoteEventQueue {
    fn push_event(&mut self, ev: RemoteStreamEvent) {
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            if let Some(pos) = self.items.iter().position(|i| {
                matches!(
                    i,
                    QueuedRemote::Event(
                        RemoteStreamEvent::Pong { .. } | RemoteStreamEvent::Hello { .. }
                    )
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedRemote::Event(ev));
    }

    /// Push a decoded [`PixelBatch`]:
    /// - A `FULL_FRAME` batch supersedes all older un-uploaded batches while preserving
    ///   `max(ack_configure)` (including acks from previously dropped overflow/awaiting-full
    ///   batches) and resetting `queued_delta_bytes` to `0`.
    /// - A patch batch never drops individual older delta rects: if the mailbox exceeds
    ///   `max_queued_batches` or cumulative follow-up delta bytes exceed `max_queued_bytes`, it
    ///   clears all queued batches (preserving their `max(ack_configure)`), enters
    ///   `awaiting_full = true`, and asks the caller to send `RequestFull`.
    fn push_batch(&mut self, mut batch: PixelBatch) -> PushBatchOutcome {
        let bytes = batch_byte_len(&batch);
        if batch.full_frame {
            let mut max_ack = batch.ack_configure;
            fold_max_ack(&mut max_ack, self.dropped_max_ack.take());
            for old in self.pending_batches.drain(..) {
                fold_max_ack(&mut max_ack, old.ack_configure);
            }
            batch.ack_configure = max_ack;
            self.queued_delta_bytes = 0;
            self.awaiting_full = false;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot));
            self.pending_batches.push_back(batch);
            self.items.push_back(QueuedRemote::BatchSlot);
            return PushBatchOutcome::Queued;
        }

        if self.awaiting_full {
            fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            return PushBatchOutcome::DroppedAwaitingFull;
        }

        if self.pending_batches.len() >= self.max_queued_batches
            || (self.queued_delta_bytes > 0
                && self.queued_delta_bytes.saturating_add(bytes) > self.max_queued_bytes)
        {
            for old in self.pending_batches.drain(..) {
                fold_max_ack(&mut self.dropped_max_ack, old.ack_configure);
            }
            fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            self.queued_delta_bytes = 0;
            self.awaiting_full = true;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot));
            return PushBatchOutcome::OverflowRequestFull;
        }

        self.queued_delta_bytes = self.queued_delta_bytes.saturating_add(bytes);
        self.pending_batches.push_back(batch);
        self.items.push_back(QueuedRemote::BatchSlot);
        PushBatchOutcome::Queued
    }

    fn pop_front(&mut self) -> Option<RemoteStreamEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedRemote::Event(ev) => return Some(ev),
                QueuedRemote::BatchSlot => {
                    if let Some(batch) = self.pending_batches.pop_front() {
                        if !batch.full_frame {
                            self.queued_delta_bytes = self
                                .queued_delta_bytes
                                .saturating_sub(batch_byte_len(&batch));
                        }
                        return Some(RemoteStreamEvent::Batch(batch));
                    }
                }
            }
        }
        None
    }

    fn drain(&mut self) -> Vec<RemoteStreamEvent> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(ev) = self.pop_front() {
            out.push(ev);
        }
        out
    }
}

/// Priority, coalescing, bounded-control outbound queue:
/// - `BatchAck` coalesces atomically in `pending_batch_ack` (always keeping the newest
///   `last_batch_seq` and any window update; never droppable, always drained first).
/// - Control messages (`Configure`, `Visibility`, `SetPace`, `RequestFull`, `Hello`, `Ping`,
///   `Pong`) live in a bounded FIFO queue (`OUTBOUND_CONTROL_CAP`, with latest-wins `Pong`
///   coalescing) drained before input.
/// - `Input` events live in a bounded queue (`OUTBOUND_INPUT_CAP`) that coalesces consecutive
///   `PointerMotion` events in place and evicts old `PointerMotion` before dropping discrete
///   input, never affecting `BatchAck` or control packets.
/// - `Close` sets `close_requested` and drains last after queued packets are flushed.
#[derive(Default)]
struct OutboundState {
    pending_batch_ack: Option<(u32, Option<u16>)>,
    control: VecDeque<RemotePacket>,
    input: VecDeque<SurfaceInput>,
    close_requested: bool,
    closed: bool,
}

impl OutboundState {
    fn push(&mut self, packet: RemotePacket) -> bool {
        match packet {
            RemotePacket::BatchAck {
                last_batch_seq,
                window,
            } => {
                if self.closed || self.close_requested {
                    return false;
                }
                let prev_window = self.pending_batch_ack.and_then(|(_, w)| w);
                self.pending_batch_ack = Some((last_batch_seq, window.or(prev_window)));
                true
            }
            RemotePacket::Input { event } => {
                if self.closed || self.close_requested {
                    return false;
                }
                if matches!(event, SurfaceInput::PointerMotion { .. }) {
                    if let Some(last) = self.input.back_mut() {
                        if matches!(last, SurfaceInput::PointerMotion { .. }) {
                            *last = event;
                            return true;
                        }
                    }
                }
                if self.input.len() >= OUTBOUND_INPUT_CAP {
                    // Never evict a queued key/button release while any non-release event can be
                    // dropped instead; otherwise a backpressured burst can drop the release for an
                    // already-sent press and permanently latch that key on the remote peer.
                    let evict = self
                        .input
                        .iter()
                        .position(|ev| matches!(ev, SurfaceInput::PointerMotion { .. }))
                        .or_else(|| {
                            self.input.iter().position(|ev| {
                                matches!(
                                    ev,
                                    SurfaceInput::Scroll { .. }
                                        | SurfaceInput::Key { repeat: true, .. }
                                )
                            })
                        })
                        .or_else(|| {
                            self.input.iter().position(|ev| {
                                !matches!(
                                    ev,
                                    SurfaceInput::Key { pressed: false, .. }
                                        | SurfaceInput::PointerButton { pressed: false, .. }
                                )
                            })
                        });
                    if let Some(pos) = evict {
                        self.input.remove(pos);
                    } else {
                        self.input.pop_front();
                    }
                }
                self.input.push_back(event);
                true
            }
            RemotePacket::Close => {
                if self.closed {
                    return false;
                }
                self.close_requested = true;
                true
            }
            RemotePacket::Pong { nonce } => {
                if self.closed || self.close_requested {
                    return false;
                }
                // Coalesce pending Pongs while pushing the latest nonce at the back so Ping
                // barrier ordering behind earlier control packets is preserved and a Ping flood
                // under a stalled writer stays O(1).
                self.control
                    .retain(|p| !matches!(p, RemotePacket::Pong { .. }));
                if self.control.len() >= OUTBOUND_CONTROL_CAP {
                    if let Some(pos) = self
                        .control
                        .iter()
                        .position(|p| matches!(p, RemotePacket::Ping { .. }))
                    {
                        self.control.remove(pos);
                    } else {
                        self.control.pop_front();
                    }
                }
                self.control.push_back(RemotePacket::Pong { nonce });
                true
            }
            other => {
                if self.closed || self.close_requested {
                    return false;
                }
                if self.control.len() >= OUTBOUND_CONTROL_CAP {
                    let evicted = match &other {
                        RemotePacket::Configure { .. } => self
                            .control
                            .iter()
                            .position(|p| matches!(p, RemotePacket::Configure { .. })),
                        RemotePacket::Visibility { .. } => self
                            .control
                            .iter()
                            .position(|p| matches!(p, RemotePacket::Visibility { .. })),
                        RemotePacket::SetPace { .. } => self
                            .control
                            .iter()
                            .position(|p| matches!(p, RemotePacket::SetPace { .. })),
                        RemotePacket::RequestFull { .. } => self
                            .control
                            .iter()
                            .position(|p| matches!(p, RemotePacket::RequestFull { .. })),
                        _ => None,
                    }
                    .or_else(|| {
                        self.control.iter().position(|p| {
                            matches!(p, RemotePacket::Pong { .. } | RemotePacket::Ping { .. })
                        })
                    });
                    if let Some(pos) = evicted {
                        self.control.remove(pos);
                    } else {
                        self.control.pop_front();
                    }
                }
                self.control.push_back(other);
                true
            }
        }
    }

    fn close(&mut self) {
        self.closed = true;
    }

    fn has_pending(&self) -> bool {
        self.pending_batch_ack.is_some()
            || !self.control.is_empty()
            || !self.input.is_empty()
            || self.close_requested
    }

    fn try_pop(&mut self) -> Option<RemotePacket> {
        if let Some((last_batch_seq, window)) = self.pending_batch_ack.take() {
            return Some(RemotePacket::BatchAck {
                last_batch_seq,
                window,
            });
        }
        if let Some(ctrl) = self.control.pop_front() {
            return Some(ctrl);
        }
        if let Some(ev) = self.input.pop_front() {
            return Some(RemotePacket::Input { event: ev });
        }
        if self.close_requested {
            self.close_requested = false;
            self.closed = true;
            return Some(RemotePacket::Close);
        }
        None
    }
}

#[derive(Default)]
struct OutboundChannel {
    state: Mutex<OutboundState>,
    ready: Condvar,
}

impl OutboundChannel {
    fn push(&self, packet: RemotePacket) -> bool {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accepted = q.push(packet);
        if accepted {
            self.ready.notify_one();
        }
        accepted
    }

    fn close(&self) {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.close();
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<RemotePacket> {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(pkt) = q.try_pop() {
                return Some(pkt);
            }
            if q.closed {
                return None;
            }
            q = self
                .ready
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    fn control_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control
            .len()
    }

    #[cfg(test)]
    fn try_pop(&self) -> Option<RemotePacket> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_pop()
    }
}

/// Transport half-close/full-close action requested by [`OutboundTxFramer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxShutdown {
    Write,
    Both,
}

/// Shared outbound close/shutdown side effects emitted by [`OutboundTxFramer`] for both
/// `writer_loop` and [`RemoteStreamEndpoint`].
#[derive(Debug, PartialEq, Eq)]
struct OutboundTxEffects {
    mark_closed: bool,
    close_outbound: bool,
    shutdown: Option<TxShutdown>,
    emit_closed: Option<String>,
}

/// Outcome of staging the next outbound packet in [`OutboundTxFramer`].
#[derive(Debug, PartialEq, Eq)]
enum OutboundTxStep {
    /// Framed bytes are staged and ready in [`OutboundTxFramer::buffered`].
    WriteReady,
    /// Outbound queue currently has no pending packets.
    Idle,
    /// Outbound transmission must stop after applying these state transitions.
    Stop(OutboundTxEffects),
}

/// Shared sans-IO outbound framing and close state machine used by both production `writer_loop`
/// and [`RemoteStreamEndpoint`].
///
/// Guarantees that packet framing, `DroppedPacket` handling (including dropped `Close`), `Close`
/// write half-close signaling, and transport I/O error close-and-emit-once decisions execute one
/// identical code path across threaded and sans-IO drivers.
#[derive(Default)]
struct OutboundTxFramer {
    buf: Vec<u8>,
    offset: usize,
    is_close: bool,
    shutdown_write_pending: bool,
}

impl OutboundTxFramer {
    fn has_buffered(&self) -> bool {
        self.offset < self.buf.len()
    }

    fn buffered(&self) -> Option<&[u8]> {
        (self.offset < self.buf.len()).then(|| &self.buf[self.offset..])
    }

    fn reset_frame(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > 256 * 1024 {
            self.buf.shrink_to(64 * 1024);
        }
        self.offset = 0;
        self.is_close = false;
    }

    fn prepare_tx<P, L>(&mut self, pop_next: P, on_dropped: L) -> OutboundTxStep
    where
        P: FnMut() -> Option<RemotePacket>,
        L: FnMut(&str),
    {
        self.prepare_tx_with(pop_next, write_packet_inner, on_dropped)
    }

    fn prepare_tx_with<P, E, L>(
        &mut self,
        mut pop_next: P,
        mut encode: E,
        mut on_dropped: L,
    ) -> OutboundTxStep
    where
        P: FnMut() -> Option<RemotePacket>,
        E: FnMut(&mut Vec<u8>, &RemotePacket) -> Result<(), WritePacketError>,
        L: FnMut(&str),
    {
        if self.has_buffered() {
            return OutboundTxStep::WriteReady;
        }
        self.reset_frame();
        while let Some(packet) = pop_next() {
            let is_close = matches!(packet, RemotePacket::Close);
            match encode(&mut self.buf, &packet) {
                Ok(()) => {
                    self.is_close = is_close;
                    return OutboundTxStep::WriteReady;
                }
                Err(WritePacketError::DroppedPacket(msg)) => {
                    self.reset_frame();
                    on_dropped(&msg);
                    if is_close {
                        self.shutdown_write_pending = true;
                        return OutboundTxStep::Stop(OutboundTxEffects {
                            mark_closed: true,
                            close_outbound: true,
                            shutdown: Some(TxShutdown::Write),
                            emit_closed: None,
                        });
                    }
                }
                Err(WritePacketError::Io(err)) => {
                    self.is_close = is_close;
                    return OutboundTxStep::Stop(self.on_io_error(err));
                }
            }
        }
        OutboundTxStep::Idle
    }

    fn advance(&mut self, written: usize) -> Option<OutboundTxEffects> {
        self.offset = self.offset.saturating_add(written).min(self.buf.len());
        if self.offset >= self.buf.len() {
            let finished_close = self.is_close;
            self.reset_frame();
            if finished_close {
                self.shutdown_write_pending = true;
                return Some(OutboundTxEffects {
                    mark_closed: false,
                    close_outbound: false,
                    shutdown: Some(TxShutdown::Write),
                    emit_closed: None,
                });
            }
        }
        None
    }

    fn on_io_error(&mut self, err: String) -> OutboundTxEffects {
        let was_close = self.is_close;
        self.reset_frame();
        OutboundTxEffects {
            mark_closed: true,
            close_outbound: true,
            shutdown: Some(TxShutdown::Both),
            emit_closed: (!was_close).then_some(err),
        }
    }

    fn take_shutdown_write(&mut self) -> bool {
        std::mem::take(&mut self.shutdown_write_pending)
    }
}

/// Sans-IO protocol driver sharing [`RemoteStreamClient`]'s production protocol components without
/// spawning OS threads or owning OS sockets.
///
/// Directly shares `OutboundState`, `OutboundTxFramer`, `RemoteEventQueue`, the wire codec
/// (`write_packet_inner` / `read_packet` / `decode_tile_batch`), `decode_inbound_packet`, and
/// `apply_decoded_inbound` with [`RemoteStreamClient`].
///
/// Used by deterministic `SimNet` verification suites to drive real `RemoteStreamProvider` and
/// real `glyph-port` wire framing through partial I/O, `WouldBlock`, partitions, half-close, and
/// abrupt resets.
pub struct RemoteStreamEndpoint {
    outbound: OutboundState,
    tx: OutboundTxFramer,
    events: RemoteEventQueue,
    rx_buf: Vec<u8>,
    max_dim: u32,
    closed: bool,
    closed_emitted: bool,
}

impl Default for RemoteStreamEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteStreamEndpoint {
    #[must_use]
    pub fn new() -> Self {
        Self {
            outbound: OutboundState::default(),
            tx: OutboundTxFramer::default(),
            events: RemoteEventQueue::default(),
            rx_buf: Vec::new(),
            max_dim: MAX_RING_DIM,
            closed: false,
            closed_emitted: false,
        }
    }

    /// Record transport connect completion, queueing [`RemoteStreamEvent::Connected`].
    pub fn on_connected(&mut self) {
        if !self.closed {
            self.events.push_event(RemoteStreamEvent::Connected);
        }
    }

    /// Queue any [`RemotePacket`] through the production outbound priority queue.
    pub fn send(&mut self, packet: RemotePacket) -> bool {
        self.outbound.push(packet)
    }

    /// Drain all decoded [`RemoteStreamEvent`]s received since the last drain.
    pub fn drain_events(&mut self) -> Vec<RemoteStreamEvent> {
        self.events.drain()
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    #[must_use]
    pub fn has_pending_tx(&self) -> bool {
        !self.closed && (self.tx.has_buffered() || self.outbound.has_pending())
    }

    fn apply_tx_effects(&mut self, effects: OutboundTxEffects) -> bool {
        if effects.mark_closed {
            self.closed = true;
        }
        if effects.close_outbound {
            self.outbound.close();
        }
        if let Some(reason) = effects.emit_closed {
            self.emit_closed_once(Some(reason));
        }
        matches!(effects.shutdown, Some(TxShutdown::Write))
    }

    /// Return the next unsent framed byte slice from the outbound queue via the shared
    /// `OutboundTxFramer` state machine.
    pub fn next_tx_bytes(&mut self) -> Option<&[u8]> {
        if self.closed {
            return None;
        }
        match self.tx.prepare_tx(|| self.outbound.try_pop(), |_| {}) {
            OutboundTxStep::WriteReady => self.tx.buffered(),
            OutboundTxStep::Idle => None,
            OutboundTxStep::Stop(effects) => {
                let _ = self.apply_tx_effects(effects);
                None
            }
        }
    }

    /// Consume any pending half-close (`Shutdown::Write`) request raised when a `Close` frame
    /// finishes transmitting or is dropped during framing.
    pub fn take_shutdown_write(&mut self) -> bool {
        self.tx.take_shutdown_write()
    }

    /// Advance outbound byte progress after a partial or full nonblocking write.
    ///
    /// Returns `true` when a [`RemotePacket::Close`] frame just finished transmitting so the
    /// transport driver can half-close its write side (`shutdown_write`).
    pub fn advance_tx(&mut self, written: usize) -> bool {
        if let Some(effects) = self.tx.advance(written) {
            let _ = self.tx.take_shutdown_write();
            return self.apply_tx_effects(effects);
        }
        false
    }

    /// Handle a fatal outbound transport I/O error (`ConnectionReset`, `BrokenPipe`, etc.).
    pub fn on_tx_io_error(&mut self, err: String) {
        let effects = self.tx.on_io_error(err);
        let _ = self.apply_tx_effects(effects);
    }

    /// Feed newly read raw wire bytes from the transport and advance protocol state.
    pub fn on_rx_bytes(&mut self, bytes: &[u8]) {
        if self.closed || bytes.is_empty() {
            return;
        }
        self.rx_buf.extend_from_slice(bytes);
        loop {
            match try_read_packet_from_buf(&mut self.rx_buf) {
                Ok(Some(packet)) => match decode_inbound_packet(packet, &mut self.max_dim) {
                    Ok(decoded) => {
                        let action = apply_decoded_inbound(decoded, &mut self.events);
                        if let Some(reply) = action.reply {
                            let _ = self.outbound.push(reply);
                        }
                        if action.close {
                            self.close_from_rx(None);
                            break;
                        }
                    }
                    Err(err) => {
                        self.close_from_rx(Some(err));
                        break;
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    self.close_from_rx(Some(err));
                    break;
                }
            }
        }
    }

    /// Handle clean peer EOF on the read side (`recv` returned 0 bytes).
    pub fn on_rx_eof(&mut self) {
        let reason =
            (!self.rx_buf.is_empty()).then(|| "unexpected EOF mid-remote-packet".to_owned());
        self.close_from_rx(reason);
    }

    /// Handle a fatal read-side transport error (`ConnectionReset`, etc.).
    pub fn on_rx_error(&mut self, err: String) {
        self.close_from_rx(Some(err));
    }

    fn close_from_rx(&mut self, reason: Option<String>) {
        self.closed = true;
        self.tx.reset_frame();
        self.outbound.close();
        self.emit_closed_once(reason);
    }

    fn emit_closed_once(&mut self, reason: Option<String>) {
        if !self.closed_emitted {
            self.closed_emitted = true;
            self.events.push_event(RemoteStreamEvent::Closed { reason });
        }
    }
}

/// Host-side client for a framed v2 `TileBatch` remote pixel stream over an injected `UnixStream`
/// (`data.sock`), a local Unix socket path, or loopback TCP.
///
/// Decodes incoming `Raw` / `Rle4` / `Deflate` / `SOLID_FILL` [`TileBatch`]es off the UI thread
/// into a FIFO [`PixelBatch`] mailbox (with `FULL_FRAME` superseding and overflow `RequestFull`)
/// and routes outbound `BatchAck` / control / coalesced `Input` packets through a priority queue.
pub struct RemoteStreamClient {
    addr: String,
    transport_ctl: Arc<Mutex<Option<RemoteTransport>>>,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    events: Arc<(Mutex<RemoteEventQueue>, Condvar)>,
    outbound: Arc<OutboundChannel>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl RemoteStreamClient {
    /// Attach directly to an already-connected [`UnixStream`] (for example an in-place upgraded
    /// `data.sock` channel opened by `glyph-host`) without adding bus or network dependencies to
    /// `glyph-port`.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] immediately once background I/O threads start.
    pub fn from_unix_stream(
        stream: UnixStream,
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let transport = RemoteTransport::Unix(stream);
        let read_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote Unix stream for read: {e}"))?;
        let mut write_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote Unix stream for write: {e}"))?;
        let _ = read_transport.set_read_timeout(None);
        let _ = write_transport.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));

        let transport_ctl = Arc::new(Mutex::new(Some(transport)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let closed_emitted = Arc::new(AtomicBool::new(false));
        let events = Arc::new((Mutex::new(RemoteEventQueue::default()), Condvar::new()));
        let outbound = Arc::new(OutboundChannel::default());

        // Queue `Connected` before spawning I/O threads so an immediate peer reset/EOF on the
        // writer or reader thread can never enqueue `Closed` ahead of `Connected`.
        {
            let mut q = events
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.push_event(RemoteStreamEvent::Connected);
        }

        let shutdown_w = Arc::clone(&shutdown);
        let closed_w = Arc::clone(&closed);
        let closed_emitted_w = Arc::clone(&closed_emitted);
        let events_w = Arc::clone(&events);
        let outbound_w = Arc::clone(&outbound);
        let wake_w = Arc::clone(&wake);
        let writer_thread = thread::Builder::new()
            .name("glyph-port-remote-writer".to_owned())
            .spawn(move || {
                writer_loop(
                    &mut write_transport,
                    &shutdown_w,
                    &closed_w,
                    &closed_emitted_w,
                    &events_w,
                    &outbound_w,
                    &*wake_w,
                );
            })
            .map_err(|e| format!("failed spawning remote stream writer thread: {e}"))?;

        wake();
        events.1.notify_one();

        let shutdown_r = Arc::clone(&shutdown);
        let closed_r = Arc::clone(&closed);
        let closed_emitted_r = Arc::clone(&closed_emitted);
        let events_r = Arc::clone(&events);
        let outbound_r = Arc::clone(&outbound);
        let reader_thread = match thread::Builder::new()
            .name("glyph-port-remote-reader".to_owned())
            .spawn(move || {
                reader_loop(
                    read_transport,
                    shutdown_r,
                    closed_r,
                    closed_emitted_r,
                    events_r,
                    Arc::clone(&outbound_r),
                    wake,
                );
                outbound_r.close();
            }) {
            Ok(t) => t,
            Err(e) => {
                shutdown.store(true, Ordering::Release);
                outbound.close();
                let _ = writer_thread.join();
                return Err(format!("failed spawning remote stream reader thread: {e}"));
            }
        };

        Ok(Self {
            addr: label,
            transport_ctl,
            shutdown,
            closed,
            events,
            outbound,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        })
    }

    /// Dial a Unix stream via `opener` on a background thread (for `<bus_dir>/data.sock`
    /// upgrades without blocking Stage's UI thread), then run the standard reader/writer loops.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] on success or [`RemoteStreamEvent::Closed`] on error.
    pub fn from_unix_opener_background<F>(
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<UnixStream, String> + Send + 'static,
    {
        Self::connect_background_inner(label, wake, move || opener().map(RemoteTransport::Unix))
    }

    /// Validate `addr` and connect on a background thread so UI threads never block on network I/O.
    ///
    /// Emits [`RemoteStreamEvent::Connected`] on success or [`RemoteStreamEvent::Closed`] on error.
    pub fn connect_background(
        addr: &str,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        validate_remote_addr(addr)?;
        let addr_owned = addr.trim().to_owned();
        let addr_bg = addr_owned.clone();
        Self::connect_background_inner(addr_owned, wake, move || RemoteTransport::connect(&addr_bg))
    }

    fn connect_background_inner<F>(
        label: String,
        wake: Arc<dyn Fn() + Send + Sync>,
        connect_fn: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<RemoteTransport, String> + Send + 'static,
    {
        let transport_ctl: Arc<Mutex<Option<RemoteTransport>>> = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let closed_emitted = Arc::new(AtomicBool::new(false));
        let events = Arc::new((Mutex::new(RemoteEventQueue::default()), Condvar::new()));
        let outbound = Arc::new(OutboundChannel::default());

        let transport_bg = Arc::clone(&transport_ctl);
        let shutdown_bg = Arc::clone(&shutdown);
        let closed_bg = Arc::clone(&closed);
        let closed_emitted_bg = Arc::clone(&closed_emitted);
        let events_bg = Arc::clone(&events);
        let outbound_bg = Arc::clone(&outbound);

        let reader_thread = thread::Builder::new()
            .name("glyph-port-remote-bg".to_owned())
            .spawn(move || {
                let transport = match connect_fn() {
                    Ok(t) => t,
                    Err(err) => {
                        closed_bg.store(true, Ordering::Release);
                        outbound_bg.close();
                        emit_closed_once(
                            &shutdown_bg,
                            &closed_emitted_bg,
                            &events_bg,
                            &*wake,
                            Some(err),
                        );
                        return;
                    }
                };
                if shutdown_bg.load(Ordering::Acquire) {
                    let _ = transport.shutdown(Shutdown::Both);
                    return;
                }
                let (read_transport, mut write_transport) =
                    match (transport.try_clone(), transport.try_clone()) {
                        (Ok(r), Ok(w)) => (r, w),
                        (Err(e), _) | (_, Err(e)) => {
                            closed_bg.store(true, Ordering::Release);
                            outbound_bg.close();
                            emit_closed_once(
                                &shutdown_bg,
                                &closed_emitted_bg,
                                &events_bg,
                                &*wake,
                                Some(format!("failed cloning remote stream: {e}")),
                            );
                            return;
                        }
                    };
                let _ = read_transport.set_read_timeout(None);
                let _ = write_transport.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));

                {
                    let mut guard = transport_bg
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if shutdown_bg.load(Ordering::Acquire) {
                        let _ = transport.shutdown(Shutdown::Both);
                        return;
                    }
                    *guard = Some(transport);
                }

                // Emit `Connected` before spawning the writer thread so an immediate write failure
                // can never enqueue `Closed` ahead of `Connected`.
                push_remote_event(&events_bg, RemoteStreamEvent::Connected, &*wake);

                let shutdown_w = Arc::clone(&shutdown_bg);
                let closed_w = Arc::clone(&closed_bg);
                let closed_emitted_w = Arc::clone(&closed_emitted_bg);
                let events_w = Arc::clone(&events_bg);
                let outbound_w = Arc::clone(&outbound_bg);
                let wake_w = Arc::clone(&wake);
                let writer_join = thread::Builder::new()
                    .name("glyph-port-remote-writer".to_owned())
                    .spawn(move || {
                        writer_loop(
                            &mut write_transport,
                            &shutdown_w,
                            &closed_w,
                            &closed_emitted_w,
                            &events_w,
                            &outbound_w,
                            &*wake_w,
                        );
                    })
                    .ok();

                reader_loop(
                    read_transport,
                    shutdown_bg,
                    closed_bg,
                    closed_emitted_bg,
                    events_bg,
                    Arc::clone(&outbound_bg),
                    wake,
                );
                outbound_bg.close();
                if let Some(j) = writer_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("failed spawning remote stream thread: {e}"))?;

        Ok(Self {
            addr: label,
            transport_ctl,
            shutdown,
            closed,
            events,
            outbound,
            reader_thread: Some(reader_thread),
            writer_thread: None,
        })
    }

    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Non-blockingly drain all decoded [`RemoteStreamEvent`]s received since the last drain.
    pub fn drain_events(&self) -> Vec<RemoteStreamEvent> {
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain()
    }

    /// Wait up to `timeout` for the next [`RemoteStreamEvent`].
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<RemoteStreamEvent> {
        let deadline = Instant::now() + timeout;
        let mut q = self
            .events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(ev) = q.pop_front() {
                return Some(ev);
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            let (guard, wait_res) = self
                .events
                .1
                .wait_timeout(q, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q = guard;
            if wait_res.timed_out() {
                return q.pop_front();
            }
        }
    }

    /// Queue any [`RemotePacket`] for non-blocking prioritized delivery to the remote peer.
    pub fn send(&self, packet: RemotePacket) -> bool {
        self.outbound.push(packet)
    }

    /// Ask the remote producer to configure its stream to logical `width x height` at `scale_fp8`.
    pub fn send_configure(&self, serial: u64, width: u32, height: u32, scale_fp8: u16) -> bool {
        self.send(RemotePacket::Configure {
            serial,
            width,
            height,
            scale_fp8: scale_fp8.max(1),
        })
    }

    /// Acknowledge uploaded batches up through `last_batch_seq` (with an optional receiver
    /// `window` update for sliding-window flow control).
    pub fn send_batch_ack(&self, last_batch_seq: u32, window: Option<u16>) -> bool {
        self.send(RemotePacket::BatchAck {
            last_batch_seq,
            window,
        })
    }

    /// Notify the remote producer whether this window is visible (`false` pauses at `0 bps`).
    pub fn send_visibility(&self, visible: bool) -> bool {
        self.send(RemotePacket::Visibility { visible })
    }

    /// Hint the remote producer's target presentation cadence in Hz.
    pub fn send_set_pace(&self, hz: u16) -> bool {
        self.send(RemotePacket::SetPace { hz })
    }

    /// Request a fresh `FULL_FRAME` batch from the remote producer (e.g. after `surface_gen` mismatch).
    pub fn send_request_full(&self, reason: impl Into<String>) -> bool {
        self.send(RemotePacket::RequestFull {
            reason: reason.into(),
        })
    }

    /// Forward a [`SurfaceInput`] event to the remote producer.
    pub fn send_input(&self, event: SurfaceInput) -> bool {
        self.send(RemotePacket::Input { event })
    }

    /// Send a graceful `Close` packet to the remote producer.
    pub fn send_close(&self) -> bool {
        self.send(RemotePacket::Close)
    }
}

impl Drop for RemoteStreamClient {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.closed.store(true, Ordering::Release);
        self.outbound.close();
        let connected = if let Ok(guard) = self.transport_ctl.lock() {
            if let Some(t) = guard.as_ref() {
                let _ = t.shutdown(Shutdown::Both);
                true
            } else {
                false
            }
        } else {
            false
        };
        // Only join the reader thread when the transport was already established so shutdown(Both)
        // unblocks read() immediately; if still mid-DNS/TCP connect_background, detach it so
        // closing a slow-connecting remote window never blocks the compositor UI thread.
        if let Some(handle) = self.reader_thread.take() {
            if connected {
                let _ = handle.join();
            }
        }
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }
}

fn emit_closed_once(
    shutdown: &AtomicBool,
    closed_emitted: &AtomicBool,
    events: &(Mutex<RemoteEventQueue>, Condvar),
    wake: &(dyn Fn() + Send + Sync),
    reason: Option<String>,
) {
    if !shutdown.load(Ordering::Acquire) && !closed_emitted.swap(true, Ordering::AcqRel) {
        push_remote_event(events, RemoteStreamEvent::Closed { reason }, wake);
    }
}

struct WriterIo<'a> {
    transport: &'a mut RemoteTransport,
    shutdown: &'a AtomicBool,
    closed: &'a AtomicBool,
    closed_emitted: &'a AtomicBool,
    events: &'a (Mutex<RemoteEventQueue>, Condvar),
    outbound: &'a OutboundChannel,
    wake: &'a (dyn Fn() + Send + Sync),
}

fn apply_writer_effects(io: &mut WriterIo<'_>, effects: OutboundTxEffects) {
    if effects.mark_closed {
        io.closed.store(true, Ordering::Release);
    }
    if effects.close_outbound {
        io.outbound.close();
    }
    if let Some(reason) = effects.emit_closed {
        emit_closed_once(
            io.shutdown,
            io.closed_emitted,
            io.events,
            io.wake,
            Some(reason),
        );
    }
    if let Some(how) = effects.shutdown {
        let how = match how {
            TxShutdown::Write => Shutdown::Write,
            TxShutdown::Both => Shutdown::Both,
        };
        let _ = io.transport.shutdown(how);
    }
}

fn writer_loop(
    write_transport: &mut RemoteTransport,
    shutdown: &AtomicBool,
    closed: &AtomicBool,
    closed_emitted: &AtomicBool,
    events: &(Mutex<RemoteEventQueue>, Condvar),
    outbound: &OutboundChannel,
    wake: &(dyn Fn() + Send + Sync),
) {
    let mut io = WriterIo {
        transport: write_transport,
        shutdown,
        closed,
        closed_emitted,
        events,
        outbound,
        wake,
    };
    let mut framer = OutboundTxFramer::default();
    loop {
        let step = framer.prepare_tx(
            || {
                let packet = io.outbound.pop()?;
                (!io.shutdown.load(Ordering::Acquire)).then_some(packet)
            },
            |msg| {
                // Oversized or unserializable outbound control packet (e.g. > 64 KiB paste):
                // no bytes were written, so drop & log without wedging or closing the stream.
                eprintln!("glyph-port: dropping outbound remote packet: {msg}");
            },
        );
        match step {
            OutboundTxStep::Idle => break,
            OutboundTxStep::Stop(effects) => {
                let _ = framer.take_shutdown_write();
                apply_writer_effects(&mut io, effects);
                break;
            }
            OutboundTxStep::WriteReady => {}
        }

        let write_res = {
            let bytes = framer.buffered().unwrap_or(&[]);
            io.transport
                .write_all(bytes)
                .and_then(|()| io.transport.flush())
                .map(|()| bytes.len())
        };
        match write_res {
            Ok(written) => {
                if let Some(effects) = framer.advance(written) {
                    let _ = framer.take_shutdown_write();
                    apply_writer_effects(&mut io, effects);
                    break;
                }
            }
            Err(e) => {
                let effects = framer.on_io_error(format!("failed writing remote packet: {e}"));
                apply_writer_effects(&mut io, effects);
                break;
            }
        }
    }
}

fn push_remote_event(
    events: &(Mutex<RemoteEventQueue>, Condvar),
    ev: RemoteStreamEvent,
    wake: &(dyn Fn() + Send + Sync),
) {
    {
        let mut q = events
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.push_event(ev);
    }
    wake();
    events.1.notify_one();
}

enum DecodedInbound {
    Hello {
        version: u32,
        meta: SurfaceMeta,
        inflight_window: u16,
        max_dim: u32,
    },
    Batch(PixelBatch),
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    Close,
    Ignore,
}

fn decode_inbound_packet(
    packet: RemotePacket,
    max_dim: &mut u32,
) -> Result<DecodedInbound, String> {
    match packet {
        RemotePacket::Hello {
            version,
            meta,
            inflight_window,
            max_dim: peer_max_dim,
        } => {
            if version != REMOTE_PROTOCOL_VERSION {
                return Err(format!(
                    "unsupported remote protocol version {version} (expected {REMOTE_PROTOCOL_VERSION})"
                ));
            }
            if peer_max_dim > 0 {
                *max_dim = peer_max_dim.min(MAX_RING_DIM);
            }
            Ok(DecodedInbound::Hello {
                version,
                meta,
                inflight_window,
                max_dim: *max_dim,
            })
        }
        RemotePacket::TileBatch(batch) => {
            decode_tile_batch(batch, *max_dim).map(DecodedInbound::Batch)
        }
        RemotePacket::Ping { nonce } => Ok(DecodedInbound::Ping { nonce }),
        RemotePacket::Pong { nonce } => Ok(DecodedInbound::Pong { nonce }),
        RemotePacket::Close => Ok(DecodedInbound::Close),
        RemotePacket::Configure { .. }
        | RemotePacket::BatchAck { .. }
        | RemotePacket::Visibility { .. }
        | RemotePacket::SetPace { .. }
        | RemotePacket::RequestFull { .. }
        | RemotePacket::Input { .. } => Ok(DecodedInbound::Ignore),
    }
}

struct InboundAction {
    wake: bool,
    reply: Option<RemotePacket>,
    close: bool,
}

fn apply_decoded_inbound(decoded: DecodedInbound, events: &mut RemoteEventQueue) -> InboundAction {
    match decoded {
        DecodedInbound::Hello {
            version,
            meta,
            inflight_window,
            max_dim,
        } => {
            events.push_event(RemoteStreamEvent::Hello {
                version,
                meta,
                inflight_window,
                max_dim,
            });
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::Batch(batch) => match events.push_batch(batch) {
            PushBatchOutcome::Queued => InboundAction {
                wake: true,
                reply: None,
                close: false,
            },
            PushBatchOutcome::DroppedAwaitingFull => InboundAction {
                wake: false,
                reply: None,
                close: false,
            },
            PushBatchOutcome::OverflowRequestFull => InboundAction {
                wake: false,
                reply: Some(RemotePacket::RequestFull {
                    reason: "mailbox_overflow".to_owned(),
                }),
                close: false,
            },
        },
        DecodedInbound::Ping { nonce } => InboundAction {
            wake: false,
            reply: Some(RemotePacket::Pong { nonce }),
            close: false,
        },
        DecodedInbound::Pong { nonce } => {
            events.push_event(RemoteStreamEvent::Pong { nonce });
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::Close => InboundAction {
            wake: false,
            reply: None,
            close: true,
        },
        DecodedInbound::Ignore => InboundAction {
            wake: false,
            reply: None,
            close: false,
        },
    }
}

fn reader_loop(
    transport: RemoteTransport,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    closed_emitted: Arc<AtomicBool>,
    events: Arc<(Mutex<RemoteEventQueue>, Condvar)>,
    outbound: Arc<OutboundChannel>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut reader = ShutdownReader {
        inner: transport,
        shutdown: Arc::clone(&shutdown),
    };
    let mut max_dim = MAX_RING_DIM;

    let close_reason: Option<String> = loop {
        if shutdown.load(Ordering::Acquire) {
            break None;
        }
        let packet = match read_packet(&mut reader) {
            Ok(p) => p,
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    break None;
                }
                break Some(err);
            }
        };
        let decoded = match decode_inbound_packet(packet, &mut max_dim) {
            Ok(d) => d,
            Err(err) => break Some(err),
        };
        let action = {
            let mut q = events
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            apply_decoded_inbound(decoded, &mut q)
        };
        if let Some(reply) = action.reply {
            let _ = outbound.push(reply);
        }
        if action.wake {
            wake();
            events.1.notify_one();
        }
        if action.close {
            break None;
        }
    };

    closed.store(true, Ordering::Release);
    emit_closed_once(&shutdown, &closed_emitted, &events, &*wake, close_reason);
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc;

    use crate::surface::{ContentKind, Modifiers, MouseButton};

    use super::*;

    /// Connect in the background and wait for the `Connected` event.
    fn connect_ready(addr: &str, wake: Arc<dyn Fn() + Send + Sync>) -> RemoteStreamClient {
        let client = RemoteStreamClient::connect_background(addr, wake).expect("connect");
        match client.recv_event_timeout(Duration::from_secs(2)) {
            Some(RemoteStreamEvent::Connected) => client,
            other => panic!("expected Connected, got {other:?}"),
        }
    }

    fn sample_batch_raw(
        batch_seq: u32,
        surface_gen: u32,
        w: u16,
        h: u16,
        pixels: Vec<u8>,
        full_frame: bool,
    ) -> TileBatch {
        TileBatch {
            batch_seq,
            surface_gen,
            ack_configure: 0,
            surface_w: w,
            surface_h: h,
            scale_fp8: DEFAULT_SCALE_FP8,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w,
                h,
                codec: FrameEncoding::Raw,
                solid_fill: false,
                payload: pixels,
            }],
        }
    }

    /// Every packet carries a kind byte; a bare JSON body without one is refused.
    #[test]
    fn remote_packet_without_a_kind_byte_is_rejected() {
        let json = serde_json::to_vec(&RemotePacket::Close).expect("serialize");
        let mut raw = Vec::new();
        raw.extend_from_slice(&(json.len() as u32).to_le_bytes());
        raw.extend_from_slice(&json);
        let err = read_packet(&mut Cursor::new(raw)).expect_err("untagged JSON");
        assert!(err.contains("unknown remote wire packet kind"), "{err}");
    }

    #[test]
    fn rle4_roundtrip_empty_long_runs_and_mixed_pixels() {
        assert!(encode_rle4(&[]).is_empty());
        assert_eq!(decode_rle4(&[], 0).expect("empty decode"), Vec::<u8>::new());

        let mut pixels = Vec::new();
        for _ in 0..600 {
            pixels.extend_from_slice(&[10, 20, 30, 255]);
        }
        for i in 0u8..17 {
            pixels.extend_from_slice(&[i, i.wrapping_mul(3), 255 - i, 255]);
        }
        for _ in 0..42 {
            pixels.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        }

        let encoded = encode_rle4(&pixels);
        assert!(encoded.len() < pixels.len() / 5);
        let decoded = decode_rle4(&encoded, pixels.len()).expect("decode RLE4");
        assert_eq!(decoded, pixels);
    }

    #[test]
    fn rle4_rejects_truncated_zero_count_and_oversized_corruption() {
        assert!(decode_rle4(&[1, 2, 3, 4], 4).is_err());
        assert!(decode_rle4(&[1, 2, 3, 4, 5, 6], 8).is_err());
        assert!(decode_rle4(&[0, 10, 20, 30, 40], 4).is_err());
        assert!(decode_rle4(&[10, 1, 2, 3, 4], 16).is_err());
        assert!(decode_rle4(&[2, 1, 2, 3, 4], 16).is_err());
        assert!(decode_rle4(&[1, 1, 2, 3, 4], 3).is_err());
        assert!(decode_rle4(&[], MAX_DECODED_FRAME_BYTES + 4).is_err());
    }

    /// Phase 2c Check (4) — `glyph-port` half:
    /// Roundtrips `Raw`, `Rle4`, `Deflate`, and 4-byte `SOLID_FILL` through the v2 `TileBatch`
    /// binary codec, and verifies zip-bomb, truncation, out-of-bounds rect, and oversized
    /// rejection before allocation.
    #[test]
    fn tile_batch_codecs_roundtrip_and_reject_zip_bomb_and_out_of_bounds() {
        // 1. Raw, Rle4, Deflate, and SOLID_FILL all inside one atomic 4-rect TileBatch.
        let mut raw_px = Vec::new();
        for i in 0u32..16 {
            raw_px.extend_from_slice(&[(i * 17) as u8, (i * 31) as u8, (i * 53) as u8, 255]);
        }
        let rle_px = [0x11, 0x22, 0x33, 0xff].repeat(64);
        let mut deflate_px = Vec::with_capacity(16 * 16 * 4);
        for y in 0u8..16 {
            for x in 0u8..16 {
                // Repeating text-like anti-aliased horizontal pattern where Deflate shines.
                let v = if (x % 4) == 0 {
                    240
                } else {
                    (x * 13).wrapping_add(y)
                };
                deflate_px.extend_from_slice(&[v, v.wrapping_add(10), 200, 255]);
            }
        }
        let deflate_wire = encode_deflate(&deflate_px).expect("encode deflate");
        assert!(
            deflate_wire.len() < deflate_px.len(),
            "Deflate should compress structured UI pixels"
        );
        let solid_px = [0xaa, 0xbb, 0xcc, 0xff];

        let batch = TileBatch {
            batch_seq: 42,
            surface_gen: 7,
            ack_configure: 0x1_0000_0009, // > u32::MAX proves full u64 ack_configure preservation
            surface_w: 64,
            surface_h: 64,
            scale_fp8: 512,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: true,
            rects: vec![
                TileRect {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 4,
                    codec: FrameEncoding::Raw,
                    solid_fill: false,
                    payload: raw_px.clone(),
                },
                TileRect {
                    x: 8,
                    y: 0,
                    w: 8,
                    h: 8,
                    codec: FrameEncoding::Rle4,
                    solid_fill: false,
                    payload: encode_rle4(&rle_px),
                },
                TileRect {
                    x: 0,
                    y: 16,
                    w: 16,
                    h: 16,
                    codec: FrameEncoding::Deflate,
                    solid_fill: false,
                    payload: deflate_wire,
                },
                TileRect {
                    x: 32,
                    y: 32,
                    w: 16,
                    h: 8,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: solid_px.to_vec(),
                },
            ],
        };

        let mut wire = Vec::new();
        write_packet(&mut wire, &RemotePacket::TileBatch(batch.clone())).expect("write TileBatch");
        let parsed = read_packet(&mut Cursor::new(&wire)).expect("read TileBatch");
        assert_eq!(parsed, RemotePacket::TileBatch(batch));

        let RemotePacket::TileBatch(parsed_batch) = parsed else {
            unreachable!()
        };
        let decoded = decode_tile_batch(parsed_batch, MAX_RING_DIM).expect("decode TileBatch");
        assert_eq!(decoded.batch_seq, 42);
        assert_eq!(decoded.surface_gen, 7);
        assert_eq!(decoded.ack_configure, Some(0x1_0000_0009));
        assert_eq!(decoded.scale_fp8, 512);
        assert!(decoded.premultiplied);
        assert!(!decoded.full_frame);
        assert_eq!(decoded.rects.len(), 4);
        assert_eq!(decoded.rects[0].data, raw_px);
        assert_eq!(decoded.rects[1].data, rle_px);
        assert_eq!(decoded.rects[2].data, deflate_px);
        assert_eq!(decoded.rects[3].data, solid_px.repeat(16 * 8));

        // 2. Deflate zip-bomb guard: a tiny compressed stream expanding to 1 MiB for a 4x4 (64 B)
        //    rect MUST be rejected immediately by `take(expected + 1)` without inflating 1 MiB.
        let bomb_raw = vec![0u8; 1024 * 1024];
        let mut bomb_enc = DeflateEncoder::new(Vec::new(), Compression::best());
        bomb_enc.write_all(&bomb_raw).expect("write bomb");
        let bomb_wire = bomb_enc.finish().expect("finish bomb");
        assert!(
            bomb_wire.len() < 4096,
            "bomb must be tiny on wire, got {} bytes",
            bomb_wire.len()
        );
        let bomb_err = decode_deflate(&bomb_wire, 64).expect_err("zip-bomb rejected");
        assert!(
            bomb_err.contains("zip-bomb") || bomb_err.contains("exceeds"),
            "{bomb_err}"
        );

        // Also rejected inside decode_tile_batch (all-or-nothing).
        let bomb_batch = TileBatch {
            batch_seq: 43,
            surface_gen: 7,
            ack_configure: 0,
            surface_w: 16,
            surface_h: 16,
            scale_fp8: 256,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Deflate,
                solid_fill: false,
                payload: bomb_wire,
            }],
        };
        assert!(decode_tile_batch(bomb_batch, MAX_RING_DIM).is_err());

        // 3. Truncated Deflate stream rejected.
        let valid_def = encode_deflate(&[1, 2, 3, 4].repeat(64)).expect("deflate");
        assert!(decode_deflate(&valid_def[..valid_def.len() / 2], 64 * 4).is_err());
        // Short decoded output rejected (expected 64*4, gave 16*4).
        let short_def = encode_deflate(&[1, 2, 3, 4].repeat(16)).expect("deflate");
        assert!(decode_deflate(&short_def, 64 * 4).is_err());

        // 4. Out-of-bounds rect rejected on wire AND in decode_tile_batch.
        let oob_batch = TileBatch {
            batch_seq: 44,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: 16,
            surface_h: 16,
            scale_fp8: 256,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: false,
            rects: vec![TileRect {
                x: 12,
                y: 0,
                w: 8, // 12 + 8 = 20 > 16!
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![1, 2, 3, 4],
            }],
        };
        let mut oob_wire = Vec::new();
        write_packet(&mut oob_wire, &RemotePacket::TileBatch(oob_batch.clone())).expect("write");
        assert!(
            read_packet(&mut Cursor::new(&oob_wire)).is_err(),
            "read_packet must reject out-of-bounds rect"
        );
        assert!(
            decode_tile_batch(oob_batch, MAX_RING_DIM).is_err(),
            "decode_tile_batch must reject out-of-bounds rect"
        );

        // 5. SOLID_FILL with wrong payload length rejected.
        let bad_solid = TileBatch {
            batch_seq: 45,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: 16,
            surface_h: 16,
            scale_fp8: 256,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![1, 2, 3], // != 4
            }],
        };
        assert!(
            write_packet(&mut Vec::new(), &RemotePacket::TileBatch(bad_solid.clone())).is_err()
        );
        assert!(decode_tile_batch(bad_solid, MAX_RING_DIM).is_err());
    }

    /// Phase 2c Check (1) — RFB dirty-region union under sliding-window backpressure (`I11`):
    /// 50 disjoint updates while `in_flight == inflight_window` coalesce into ONE complete
    /// `TileBatch` on `BatchAck` with current pixel values, `0` lost rects, and `0` bytes at idle.
    #[test]
    fn fifty_disjoint_updates_while_window_full_coalesce_into_one_complete_batch() {
        let t0 = Instant::now();
        let w: u16 = 640;
        let h: u16 = 480;
        let stride = usize::from(w) * 4;
        let mut fb = vec![0u8; stride * usize::from(h)];

        // Desktop window W = 2..3; E-Ink window W = 1 tested here.
        let mut sender = TileBatchSender::new(
            w,
            h,
            DEFAULT_SCALE_FP8,
            PixelFormat::Bgra8,
            ColorSpace::Srgb,
            true,
            1, // W = 1 so initial FULL_FRAME fills the sliding window -> available_window == 0
            DEFAULT_PACE_HZ,
            t0,
        );
        // Emit initial FULL_FRAME (in_flight: 0 -> 1 == W).
        let init = sender
            .emit_from_framebuffer(&fb, stride, t0)
            .expect("emit init")
            .expect("initial full frame");
        assert!(init.full_frame);
        assert_eq!(sender.available_window(), 0);
        assert_eq!(sender.in_flight(), 1);

        // Apply 50 strictly disjoint 8x8 updates on a 10x5 grid (spaced by 32px so non-adjacent)
        // while sliding window is full.
        let mut expected_rects = Vec::new();
        for idx in 0u16..50 {
            let col = idx % 10;
            let row = idx / 10;
            let rx = col * 48 + 4;
            let ry = row * 48 + 4;
            let rw = 8u16;
            let rh = 8u16;
            let color = [
                (idx * 5 + 1) as u8,
                (idx * 9 + 2) as u8,
                (idx * 13 + 3) as u8,
                255,
            ];
            for py in ry..ry + rh {
                for px in rx..rx + rw {
                    let off = usize::from(py) * stride + usize::from(px) * 4;
                    fb[off..off + 4].copy_from_slice(&color);
                }
            }
            let r = DirtyRect::new(rx, ry, rw, rh);
            sender.mark_dirty(r);
            expected_rects.push((r, color));

            // While window is full, sender MUST emit 0 bytes (zero lost rects, zero pixel copies).
            assert!(
                sender
                    .emit_from_framebuffer(&fb, stride, t0)
                    .expect("emit blocked")
                    .is_none(),
                "must emit 0 batches while sliding window is full"
            );
        }
        assert_eq!(sender.damage().rect_count(), 50);
        assert!(!sender.damage().is_full_frame());

        // Overwrite rect #0 with a newer pixel value before BatchAck arrives: the coalesced batch
        // must snapshot the CURRENT framebuffer pixels (never stale old pixels).
        let new_color_0 = [0xfe, 0xdc, 0xba, 0xff];
        let r0 = expected_rects[0].0;
        for py in r0.y..r0.y + r0.h {
            for px in r0.x..r0.x + r0.w {
                let off = usize::from(py) * stride + usize::from(px) * 4;
                fb[off..off + 4].copy_from_slice(&new_color_0);
            }
        }
        expected_rects[0].1 = new_color_0;
        sender.mark_dirty(r0);
        assert_eq!(
            sender.damage().rect_count(),
            50,
            "re-dirtying rect #0 must coalesce in place without adding a 51st rect"
        );

        // BatchAck arrives -> emits ONE complete TileBatch carrying all 50 disjoint rects!
        let t1 = t0 + Duration::from_millis(20);
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: init.batch_seq,
                window: None,
            },
            t1,
        );
        let coalesced = sender
            .emit_from_framebuffer(&fb, stride, t1)
            .expect("emit coalesced")
            .expect("one coalesced batch");
        assert!(!coalesced.full_frame);
        assert_eq!(coalesced.rects.len(), 50);

        // Decode over the wire and apply onto a shadow framebuffer to prove ZERO lost rects.
        let mut wire = Vec::new();
        write_packet(&mut wire, &RemotePacket::TileBatch(coalesced)).expect("write");
        let RemotePacket::TileBatch(wire_batch) =
            read_packet(&mut Cursor::new(&wire)).expect("read")
        else {
            panic!("expected TileBatch");
        };
        let decoded = decode_tile_batch(wire_batch, MAX_RING_DIM).expect("decode");
        let mut shadow = vec![0u8; stride * usize::from(h)];
        for rect in &decoded.rects {
            for row in 0..rect.height {
                let dst_y = (rect.y + row) as usize;
                let dst_off = dst_y * stride + (rect.x as usize) * 4;
                let src_off = (row as usize) * (rect.stride as usize);
                let row_len = (rect.width as usize) * 4;
                shadow[dst_off..dst_off + row_len]
                    .copy_from_slice(&rect.data[src_off..src_off + row_len]);
            }
        }
        assert_eq!(
            shadow, fb,
            "all 50 disjoint rects must arrive intact with current pixels"
        );

        // At idle (even with open window and advancing time), sender emits 0 bytes!
        let t2 = t1 + Duration::from_secs(1);
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: decoded.batch_seq,
                window: None,
            },
            t2,
        );
        assert!(
            sender
                .emit_from_framebuffer(&fb, stride, t2)
                .expect("idle emit")
                .is_none(),
            "0 bps idle must emit zero batches"
        );
    }

    #[test]
    fn dirty_accumulator_collapses_over_60_percent_area_or_over_64_rects_to_full_frame() {
        // > 60% area collapse (e.g. 61% of 100x100 = 6100 px)
        let mut acc = DirtyRectAccumulator::new(100, 100);
        acc.push(DirtyRect::new(0, 0, 100, 60)); // exactly 60% -> stays patch
        assert!(!acc.is_full_frame());
        assert_eq!(acc.rect_count(), 1);
        acc.push(DirtyRect::new(0, 62, 100, 1)); // now 61% -> collapses to FULL_FRAME
        assert!(acc.is_full_frame());
        let (full, rects) = acc.take().expect("full");
        assert!(full);
        assert_eq!(rects, vec![DirtyRect::new(0, 0, 100, 100)]);

        // > 64 disjoint rects collapse
        let mut acc2 = DirtyRectAccumulator::new(1000, 1000);
        for i in 0u16..64 {
            let x = (i % 16) * 10;
            let y = (i / 16) * 10;
            acc2.push(DirtyRect::new(x, y, 2, 2));
        }
        assert!(!acc2.is_full_frame());
        assert_eq!(acc2.rect_count(), 64);
        // 65th disjoint rect collapses to 1 FULL_FRAME rect.
        acc2.push(DirtyRect::new(500, 500, 2, 2));
        assert!(acc2.is_full_frame());
        let (full, rects) = acc2.take().expect("full");
        assert!(full);
        assert_eq!(rects, vec![DirtyRect::new(0, 0, 1000, 1000)]);
    }

    #[test]
    fn pace_bucket_leading_edge_and_visibility_zero_bps() {
        let t0 = Instant::now();
        let mut bucket = PaceBucket::new(60, t0);
        // Leading edge: burst 2.0 fires immediately at t0 without waiting!
        assert!(bucket.try_consume(t0));
        assert!(bucket.try_consume(t0));
        assert!(!bucket.try_consume(t0));
        assert!(bucket.time_until_token(t0).unwrap() > Duration::ZERO);
        // After 1/60s (~17ms), 1 token refilled.
        let t1 = t0 + Duration::from_millis(17);
        assert!(bucket.try_consume(t1));
        assert!(!bucket.try_consume(t1));
        // 0 Hz pauses completely.
        bucket.set_hz(0, t1);
        assert!(!bucket.has_token(t1 + Duration::from_secs(10)));
        assert_eq!(bucket.time_until_token(t1 + Duration::from_secs(10)), None);

        // Visibility(false) pauses sender at 0 bps; Visibility(true) resets window + FULL_FRAME.
        let fb = vec![7u8; 16 * 16 * 4];
        let mut sender = TileBatchSender::new(
            16,
            16,
            256,
            PixelFormat::Rgba8,
            ColorSpace::Srgb,
            false,
            DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            60,
            t0,
        );
        sender.handle_control(&RemotePacket::Visibility { visible: false }, t0);
        sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
        assert!(sender
            .emit_from_framebuffer(&fb, 16 * 4, t0)
            .unwrap()
            .is_none());
        sender.handle_control(&RemotePacket::Visibility { visible: true }, t1);
        assert_eq!(sender.available_window(), DEFAULT_INFLIGHT_WINDOW_DESKTOP);
        let reveal = sender
            .emit_from_framebuffer(&fb, 16 * 4, t1)
            .unwrap()
            .expect("reveal full frame");
        assert!(reveal.full_frame);
    }

    /// Phase 2c Check (5) — Control starvation immunity + mutation-killing input coalescing/cap:
    /// Flooding 1,000 `PointerMotion` events while `OutboundChannel` is backed up MUST drop
    /// ZERO `BatchAck`, `Configure`, `Visibility`, or `Close` packets, MUST coalesce consecutive
    /// `PointerMotion`s, and MUST strictly enforce `OUTBOUND_INPUT_CAP` (256) evicting motions
    /// before discrete buttons.
    #[test]
    fn pointer_motion_flood_drops_zero_batch_ack_configure_visibility_or_close() {
        let out = OutboundChannel::default();

        // Interleave 1,000 PointerMotion events (including non-consecutive bursts separated by
        // discrete PointerButton events to force queue saturation past OUTBOUND_INPUT_CAP = 256)
        // alongside BatchAck, Configure, Visibility, and finally Close — with no reader draining yet!
        let mut expected_configures = Vec::new();
        let mut expected_visibilities = Vec::new();

        for i in 0u32..1_000 {
            assert!(out.push(RemotePacket::Input {
                event: SurfaceInput::PointerMotion {
                    x: i as f32,
                    y: (i * 2) as f32,
                    mods: Modifiers::default(),
                },
            }));
            if i % 10 == 0 {
                // Break consecutive-motion coalescing periodically so input queue hits capacity.
                assert!(out.push(RemotePacket::Input {
                    event: SurfaceInput::PointerButton {
                        button: MouseButton::Left,
                        pressed: (i % 20) == 0,
                        x: i as f32,
                        y: 0.0,
                        mods: Modifiers::default(),
                    },
                }));
            }
            if i % 100 == 0 {
                assert!(out.push(RemotePacket::BatchAck {
                    last_batch_seq: i + 1,
                    window: None,
                }));
            }
            if i == 250 || i == 750 {
                let pkt = RemotePacket::Configure {
                    serial: u64::from(i),
                    width: 800 + i,
                    height: 600,
                    scale_fp8: 512,
                };
                expected_configures.push(pkt.clone());
                assert!(out.push(pkt));
            }
            if i == 300 || i == 900 {
                let pkt = RemotePacket::Visibility { visible: i == 900 };
                expected_visibilities.push(pkt.clone());
                assert!(out.push(pkt));
            }
        }
        assert!(out.push(RemotePacket::Close));

        let mut drained = Vec::new();
        while let Some(pkt) = out.try_pop() {
            drained.push(pkt);
        }

        // BatchAck coalesces atomically and drains FIRST with the latest sequence number.
        assert_eq!(
            drained.first(),
            Some(&RemotePacket::BatchAck {
                last_batch_seq: 901,
                window: None,
            }),
            "atomic BatchAck must drain first with latest batch_seq: {:?}",
            drained.first()
        );

        let got_configures: Vec<_> = drained
            .iter()
            .filter(|p| matches!(p, RemotePacket::Configure { .. }))
            .cloned()
            .collect();
        assert_eq!(got_configures, expected_configures);

        let got_visibilities: Vec<_> = drained
            .iter()
            .filter(|p| matches!(p, RemotePacket::Visibility { .. }))
            .cloned()
            .collect();
        assert_eq!(got_visibilities, expected_visibilities);

        assert_eq!(
            drained.last(),
            Some(&RemotePacket::Close),
            "Close must never be dropped and must drain last"
        );

        // Mutation-killing checks for PointerMotion coalescing + OUTBOUND_INPUT_CAP (256) +
        // motion-first eviction:
        let drained_inputs: Vec<&SurfaceInput> = drained
            .iter()
            .filter_map(|p| match p {
                RemotePacket::Input { event } => Some(event),
                _ => None,
            })
            .collect();
        assert!(
            drained_inputs.len() <= OUTBOUND_INPUT_CAP,
            "queued inputs {} must never exceed OUTBOUND_INPUT_CAP ({OUTBOUND_INPUT_CAP})",
            drained_inputs.len()
        );
        let drained_buttons = drained_inputs
            .iter()
            .filter(|e| matches!(e, SurfaceInput::PointerButton { .. }))
            .count();
        assert_eq!(
            drained_buttons, 100,
            "all 100 discrete PointerButton events must survive motion flood"
        );

        // 50 consecutive PointerMotions MUST coalesce into exactly 1 with the final coordinates.
        let coalesce_ch = OutboundChannel::default();
        for i in 0u32..50 {
            assert!(coalesce_ch.push(RemotePacket::Input {
                event: SurfaceInput::PointerMotion {
                    x: i as f32,
                    y: (i * 3) as f32,
                    mods: Modifiers::default(),
                },
            }));
        }
        let mut coalesced = Vec::new();
        while let Some(pkt) = coalesce_ch.try_pop() {
            coalesced.push(pkt);
        }
        assert_eq!(
            coalesced.len(),
            1,
            "50 consecutive PointerMotions must coalesce to 1"
        );
        assert!(matches!(
            coalesced[0],
            RemotePacket::Input {
                event: SurfaceInput::PointerMotion { x, y, .. }
            } if (x - 49.0).abs() < f32::EPSILON && (y - 147.0).abs() < f32::EPSILON
        ));

        // 200 interleaved (PointerMotion, PointerButton) pairs (= 400 events > 256 cap) MUST
        // cap at exact OUTBOUND_INPUT_CAP = 256 while preserving ALL 200 discrete buttons!
        let cap_ch = OutboundChannel::default();
        for i in 0u32..200 {
            assert!(cap_ch.push(RemotePacket::Input {
                event: SurfaceInput::PointerMotion {
                    x: i as f32,
                    y: 0.0,
                    mods: Modifiers::default(),
                },
            }));
            assert!(cap_ch.push(RemotePacket::Input {
                event: SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: (i % 2) == 0,
                    x: i as f32,
                    y: 0.0,
                    mods: Modifiers::default(),
                },
            }));
        }
        let mut capped = Vec::new();
        while let Some(pkt) = cap_ch.try_pop() {
            capped.push(pkt);
        }
        assert_eq!(
            capped.len(),
            OUTBOUND_INPUT_CAP,
            "400 interleaved inputs must cap at OUTBOUND_INPUT_CAP = {OUTBOUND_INPUT_CAP}"
        );
        let kept_buttons = capped
            .iter()
            .filter(|p| {
                matches!(
                    p,
                    RemotePacket::Input {
                        event: SurfaceInput::PointerButton { .. }
                    }
                )
            })
            .count();
        assert_eq!(
            kept_buttons, 200,
            "PointerMotion eviction must preserve all 200 discrete PointerButton events"
        );
    }

    #[test]
    fn packet_codec_roundtrips_all_variants_and_rejects_oversized_packets() {
        let packets = vec![
            RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "Remote App".to_owned(),
                    app_id: "rex.remote".to_owned(),
                    kind: ContentKind::ExternalTexture,
                    ..SurfaceMeta::default()
                },
                inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                max_dim: MAX_RING_DIM,
            },
            RemotePacket::TileBatch(sample_batch_raw(1, 1, 4, 2, vec![42u8; 32], true)),
            RemotePacket::Configure {
                serial: 7,
                width: 1280,
                height: 720,
                scale_fp8: 512,
            },
            RemotePacket::BatchAck {
                last_batch_seq: 1,
                window: Some(DEFAULT_INFLIGHT_WINDOW_DESKTOP),
            },
            RemotePacket::BatchAck {
                last_batch_seq: 2,
                window: None,
            },
            RemotePacket::Visibility { visible: false },
            RemotePacket::SetPace { hz: 120 },
            RemotePacket::RequestFull {
                reason: "surface_gen_mismatch".to_owned(),
            },
            RemotePacket::Input {
                event: SurfaceInput::Key {
                    key: "Enter".to_owned(),
                    code: Some("Enter".to_owned()),
                    text: Some("\r".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            },
            RemotePacket::Ping { nonce: 0x1234 },
            RemotePacket::Pong { nonce: 0x1234 },
            RemotePacket::Close,
        ];

        let mut buf = Vec::new();
        for pkt in &packets {
            write_packet(&mut buf, pkt).expect("write packet");
        }
        let mut cursor = Cursor::new(buf);
        for expected in &packets {
            let decoded = read_packet(&mut cursor).expect("read packet");
            assert_eq!(&decoded, expected);
        }

        // Reject oversized length prefix immediately without OOM.
        let oversized_len = ((MAX_REMOTE_PACKET_BYTES as u32) + 1).to_le_bytes();
        assert!(read_packet(&mut Cursor::new(oversized_len)).is_err());

        // Reject zero-length packet.
        assert!(read_packet(&mut Cursor::new(0u32.to_le_bytes())).is_err());

        // Reject oversized packet on write_packet before emitting bytes.
        let huge_pkt = RemotePacket::TileBatch(TileBatch {
            batch_seq: 1,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: 1,
            surface_h: 1,
            scale_fp8: 256,
            format: PixelFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
                codec: FrameEncoding::Raw,
                solid_fill: false,
                payload: vec![0u8; MAX_REMOTE_PACKET_BYTES],
            }],
        });
        let mut sink = Vec::new();
        assert!(write_packet(&mut sink, &huge_pkt).is_err());
        assert!(sink.is_empty());
    }

    #[test]
    fn remote_stream_client_from_unix_stream_and_tcp_end_to_end() {
        // Test from_unix_stream with an in-process UnixStream::pair (simulating data.sock handoff).
        let (client_sock, mut server_sock) = UnixStream::pair().expect("unix pair");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_bg = Arc::clone(&wakes);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_bg.fetch_add(1, Ordering::SeqCst);
        });
        let client = RemoteStreamClient::from_unix_stream(
            client_sock,
            "data.sock:node-1/stage.tiles".to_owned(),
            wake,
        )
        .expect("from_unix_stream");
        assert_eq!(
            client.recv_event_timeout(Duration::from_secs(2)),
            Some(RemoteStreamEvent::Connected)
        );

        let full_px = [0xaa, 0xbb, 0xcc, 0xff].repeat(16); // 4x4
        let patch_px = [0x11, 0x22, 0x33, 0xff].repeat(4); // 2x2
        let full_expected = full_px.clone();
        let patch_expected = patch_px.clone();

        let server = thread::spawn(move || {
            server_sock
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("timeout");
            write_packet(
                &mut server_sock,
                &RemotePacket::Hello {
                    version: REMOTE_PROTOCOL_VERSION,
                    meta: SurfaceMeta {
                        title: "Remote Desktop".to_owned(),
                        app_id: "stage.tiles".to_owned(),
                        ..SurfaceMeta::default()
                    },
                    inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                    max_dim: MAX_RING_DIM,
                },
            )
            .expect("hello");
            write_packet(
                &mut server_sock,
                &RemotePacket::TileBatch(sample_batch_raw(1, 1, 4, 4, full_px, true)),
            )
            .expect("full batch");
            write_packet(
                &mut server_sock,
                &RemotePacket::TileBatch(TileBatch {
                    batch_seq: 2,
                    surface_gen: 1,
                    ack_configure: 9,
                    surface_w: 4,
                    surface_h: 4,
                    scale_fp8: 512,
                    format: PixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    full_frame: false,
                    premultiplied: true,
                    rects: vec![TileRect {
                        x: 2,
                        y: 2,
                        w: 2,
                        h: 2,
                        codec: FrameEncoding::Deflate,
                        solid_fill: false,
                        payload: encode_deflate(&patch_px).expect("deflate"),
                    }],
                }),
            )
            .expect("patch batch");

            let mut received = Vec::new();
            while let Ok(pkt) = read_packet(&mut server_sock) {
                let done = matches!(pkt, RemotePacket::Close);
                received.push(pkt);
                if done {
                    break;
                }
            }
            received
        });

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Hello")
        {
            RemoteStreamEvent::Hello {
                version,
                meta,
                inflight_window,
                ..
            } => {
                assert_eq!(version, REMOTE_PROTOCOL_VERSION);
                assert_eq!(meta.title, "Remote Desktop");
                assert_eq!(inflight_window, DEFAULT_INFLIGHT_WINDOW_DESKTOP);
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("batch 1")
        {
            RemoteStreamEvent::Batch(b) => {
                assert_eq!(b.batch_seq, 1);
                assert!(b.full_frame);
                assert_eq!(b.rects[0].data, full_expected);
            }
            other => panic!("expected Batch 1, got {other:?}"),
        }
        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("batch 2")
        {
            RemoteStreamEvent::Batch(b) => {
                assert_eq!(b.batch_seq, 2);
                assert!(!b.full_frame);
                assert_eq!(b.ack_configure, Some(9));
                assert_eq!(b.scale_fp8, 512);
                assert_eq!(b.rects[0].data, patch_expected);
            }
            other => panic!("expected Batch 2, got {other:?}"),
        }

        assert!(client.send_batch_ack(2, None));
        assert!(client.send_configure(9, 800, 600, 512));
        assert!(client.send_visibility(false));
        assert!(client.send_set_pace(60));
        assert!(client.send_input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 10.0,
            y: 20.0,
            mods: Modifiers::default(),
        }));
        assert!(client.send_close());

        let got = server.join().expect("server");
        assert!(got.contains(&RemotePacket::BatchAck {
            last_batch_seq: 2,
            window: None,
        }));
        assert!(got.contains(&RemotePacket::Configure {
            serial: 9,
            width: 800,
            height: 600,
            scale_fp8: 512
        }));
        assert!(got.contains(&RemotePacket::Visibility { visible: false }));
        assert!(got.contains(&RemotePacket::SetPace { hz: 60 }));
        assert!(got.contains(&RemotePacket::Close));
        assert!(wakes.load(Ordering::SeqCst) >= 3);
        drop(client);
    }

    #[test]
    fn remote_stream_client_unix_socket_roundtrip() {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let sock = PathBuf::from(format!(
            "/tmp/glyph-port-remote-unix-{}-{}.sock",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind unix");

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept unix");
            let px = [1, 2, 3, 255].repeat(4); // 2x2
            write_packet(
                &mut stream,
                &RemotePacket::TileBatch(TileBatch {
                    batch_seq: 7,
                    surface_gen: 1,
                    ack_configure: 0,
                    surface_w: 2,
                    surface_h: 2,
                    scale_fp8: 256,
                    format: PixelFormat::Xrgb8,
                    color_space: ColorSpace::Srgb,
                    full_frame: true,
                    premultiplied: false,
                    rects: vec![TileRect {
                        x: 0,
                        y: 0,
                        w: 2,
                        h: 2,
                        codec: FrameEncoding::Rle4,
                        solid_fill: false,
                        payload: encode_rle4(&px),
                    }],
                }),
            )
            .expect("write batch");
            write_packet(&mut stream, &RemotePacket::Close).expect("write close");
        });

        let addr = format!("unix:{}", sock.display());
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let client = connect_ready(&addr, wake);

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("batch")
        {
            RemoteStreamEvent::Batch(batch) => {
                assert_eq!(batch.batch_seq, 7);
                assert_eq!(batch.width, 2);
                assert_eq!(batch.height, 2);
                assert_eq!(batch.format, PixelFormat::Xrgb8);
                assert_eq!(batch.rects[0].data, [1, 2, 3, 255].repeat(4));
            }
            other => panic!("expected Batch, got {other:?}"),
        }
        assert_eq!(
            client
                .recv_event_timeout(Duration::from_secs(2))
                .expect("closed"),
            RemoteStreamEvent::Closed { reason: None }
        );

        drop(client);
        server_thread.join().expect("server join");
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn remote_stream_client_drop_does_not_deadlock_while_peer_stays_open() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr").to_string();

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let client = connect_ready(&addr, wake);
        let t0 = Instant::now();
        drop(client);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "RemoteStreamClient::drop must return promptly even when peer stays open"
        );
        let _ = done_tx.send(());
        server_thread.join().expect("join server");
    }

    #[test]
    fn remote_packet_rejects_oversized_json_and_json_encoded_tile_batch() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&((MAX_REMOTE_JSON_BYTES as u32) + 1).to_le_bytes());
        raw.push(WIRE_KIND_JSON);
        assert!(read_packet(&mut Cursor::new(raw)).is_err());

        // JSON body trying to carry a TileBatch variant must be refused.
        let fake_json = br#"{"TileBatch":{}}"#;
        let mut framed = Vec::new();
        framed.extend_from_slice(&((1 + fake_json.len()) as u32).to_le_bytes());
        framed.push(WIRE_KIND_JSON);
        framed.extend_from_slice(fake_json);
        assert!(read_packet(&mut Cursor::new(framed)).is_err());
    }

    #[test]
    fn remote_event_queue_full_frame_supersedes_preserving_max_ack_and_overflow_requests_full() {
        let mut q = RemoteEventQueue::default();

        // Patch 1..=3 stay in strict FIFO order (never dropping disjoint deltas).
        for seq in 1u32..=3 {
            let b = decode_tile_batch(
                TileBatch {
                    batch_seq: seq,
                    surface_gen: 1,
                    ack_configure: u64::from(seq * 10),
                    surface_w: 4,
                    surface_h: 4,
                    scale_fp8: 256,
                    format: PixelFormat::Rgba8,
                    color_space: ColorSpace::Srgb,
                    full_frame: false,
                    premultiplied: false,
                    rects: vec![TileRect {
                        x: seq as u16 - 1,
                        y: 0,
                        w: 1,
                        h: 1,
                        codec: FrameEncoding::Raw,
                        solid_fill: true,
                        payload: vec![seq as u8, 0, 0, 255],
                    }],
                },
                MAX_RING_DIM,
            )
            .unwrap();
            assert!(matches!(q.push_batch(b), PushBatchOutcome::Queued));
        }

        // A FULL_FRAME supersedes all 3 older patches while preserving max(ack_configure) = 30.
        let full = decode_tile_batch(
            TileBatch {
                batch_seq: 4,
                surface_gen: 2,
                ack_configure: 0,
                surface_w: 4,
                surface_h: 4,
                scale_fp8: 256,
                format: PixelFormat::Rgba8,
                color_space: ColorSpace::Srgb,
                full_frame: true,
                premultiplied: false,
                rects: vec![TileRect {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 4,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![9, 9, 9, 255],
                }],
            },
            MAX_RING_DIM,
        )
        .unwrap();
        assert!(matches!(q.push_batch(full), PushBatchOutcome::Queued));
        let drained = q.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            RemoteStreamEvent::Batch(b) => {
                assert_eq!(b.batch_seq, 4);
                assert!(b.full_frame);
                assert_eq!(b.ack_configure, Some(30));
            }
            other => panic!("expected Batch, got {other:?}"),
        }

        // Pushing > MAX_QUEUED_TILE_BATCHES patches triggers OverflowRequestFull (never drops 1 rect).
        for seq in 10u32..10 + (MAX_QUEUED_TILE_BATCHES as u32) {
            let p = decode_tile_batch(
                sample_batch_raw(seq, 2, 2, 2, vec![1; 16], false),
                MAX_RING_DIM,
            )
            .unwrap();
            assert!(matches!(q.push_batch(p), PushBatchOutcome::Queued));
        }
        let overflow_p = decode_tile_batch(
            sample_batch_raw(99, 2, 2, 2, vec![2; 16], false),
            MAX_RING_DIM,
        )
        .unwrap();
        assert!(matches!(
            q.push_batch(overflow_p),
            PushBatchOutcome::OverflowRequestFull
        ));
        // Further patches stay dropped while awaiting_full until a FULL_FRAME lands.
        let ignored_p = decode_tile_batch(
            sample_batch_raw(100, 2, 2, 2, vec![3; 16], false),
            MAX_RING_DIM,
        )
        .unwrap();
        assert!(matches!(
            q.push_batch(ignored_p),
            PushBatchOutcome::DroppedAwaitingFull
        ));
        assert!(q.drain().is_empty());
    }

    #[test]
    fn tcp_remote_addr_enforces_loopback_only_policy_and_preserves_unix() {
        for ok_addr in [
            "127.0.0.1:9000",
            "127.0.0.2:9000",
            "[::1]:9000",
            "::1:9000",
            "localhost:9000",
            "LOCALHOST:9000",
            "unix:/tmp/remote.sock",
            "/tmp/remote.sock",
            "./remote.sock",
        ] {
            assert!(
                validate_remote_addr(ok_addr).is_ok(),
                "expected {ok_addr:?} to be accepted"
            );
        }

        for bad_addr in [
            "203.0.113.5:9000",
            "example.com:9000",
            "0.0.0.0:9000",
            "[::]:9000",
            "[fe80::1]:9000",
            "localhost.example.com:9000",
        ] {
            let err = validate_remote_addr(bad_addr)
                .expect_err(&format!("expected {bad_addr:?} to be rejected"));
            assert!(
                err.contains("loopback"),
                "rejection for {bad_addr:?} should mention loopback policy: {err:?}"
            );
        }

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let conn_err = match RemoteStreamClient::connect_background("203.0.113.5:9000", wake) {
            Ok(_) => panic!("non-loopback connect must fail"),
            Err(err) => err,
        };
        assert!(conn_err.contains("loopback"), "got {conn_err:?}");

        let loop_sa = SocketAddr::from(([127, 0, 0, 1], 9000));
        let lan_sa = SocketAddr::from(([203, 0, 113, 5], 9000));
        assert_eq!(
            verify_loopback_addrs("localhost:9000", [loop_sa]).unwrap(),
            vec![loop_sa]
        );
        let mixed_err = verify_loopback_addrs("localhost:9000", [loop_sa, lan_sa])
            .expect_err("mixed loopback + non-loopback resolution must fail");
        assert!(mixed_err.contains("loopback"), "got {mixed_err:?}");
    }

    /// `B2` regression test: pasting > 64 KiB (70 KiB) MUST drop & log the oversized control
    /// packet without killing `writer_loop` or freezing the stream, while a genuine fatal writer
    /// I/O error MUST emit `RemoteStreamEvent::Closed` and wake the host.
    #[test]
    fn oversized_control_paste_keeps_stream_alive_and_real_writer_eof_emits_closed() {
        let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
        server_sock
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let client = RemoteStreamClient::from_unix_stream(
            client_sock,
            "b2-test".to_owned(),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .expect("client");
        assert_eq!(
            client.recv_event_timeout(Duration::from_secs(2)),
            Some(RemoteStreamEvent::Connected)
        );

        // Send a 70 KiB Paste (exceeds MAX_REMOTE_JSON_BYTES = 64 KiB) followed by valid packets.
        assert!(client.send_input(SurfaceInput::Paste("x".repeat(70 * 1024))));
        assert!(client.send_batch_ack(5, None));
        assert!(client.send_visibility(true));

        let pkt1 = read_packet(&mut server_sock).expect("BatchAck after 70 KiB paste");
        let pkt2 = read_packet(&mut server_sock).expect("Visibility after 70 KiB paste");
        assert_eq!(
            pkt1,
            RemotePacket::BatchAck {
                last_batch_seq: 5,
                window: None,
            }
        );
        assert_eq!(pkt2, RemotePacket::Visibility { visible: true });
        assert!(
            !client.is_closed(),
            "70 KiB paste must NOT mark RemoteStreamClient closed"
        );

        // Real fatal writer failure: drop server socket and write -> client MUST emit Closed + wake!
        let wakes_before_drop = wakes.load(Ordering::SeqCst);
        drop(server_sock);
        let _ = client.send_visibility(false);
        let closed_ev = client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("Closed event on fatal writer/peer disconnect");
        assert!(
            matches!(closed_ev, RemoteStreamEvent::Closed { .. }),
            "expected Closed event, got {closed_ev:?}"
        );
        assert!(client.is_closed());
        assert!(
            wakes.load(Ordering::SeqCst) > wakes_before_drop,
            "Closed event must wake host"
        );
    }

    /// `I1` regression test: queuing patch P1 then FULL_FRAME F2 under `W = 3` (where F2
    /// supersedes P1 so receiver only sends `BatchAck(F2)`) MUST return the full sliding window
    /// `W = 3` cleanly with zero leak, ignore stale acks after `RequestFull`, and wrap cleanly
    /// across `u32::MAX -> 0 -> 1`.
    #[test]
    fn full_frame_supersede_returns_full_window_and_ignores_stale_acks_across_wrap() {
        let t0 = Instant::now();
        let w = 16u16;
        let h = 16u16;
        let stride = usize::from(w) * 4;
        let fb = vec![0x55u8; stride * usize::from(h)];
        let mut sender = TileBatchSender::new(
            w,
            h,
            DEFAULT_SCALE_FP8,
            PixelFormat::Bgra8,
            ColorSpace::Srgb,
            true,
            DEFAULT_INFLIGHT_WINDOW_DESKTOP, // W = 3
            1000,
            t0,
        );
        let mut t = t0;
        // Emit initial FULL_FRAME (seq 1) and ack it.
        let init = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .unwrap();
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: init.batch_seq,
                window: None,
            },
            t,
        );
        assert_eq!(sender.available_window(), 3);

        // Repeat 10 cycles of (P1 then F2) where receiver supersedes P1 with F2 and emits only
        // one BatchAck(F2): available_window MUST ALWAYS return to W = 3!
        let mut queue = RemoteEventQueue::default();
        for _ in 0..10 {
            t += Duration::from_millis(5);
            sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
            let p1 = sender
                .emit_from_framebuffer(&fb, stride, t)
                .unwrap()
                .expect("P1");
            assert!(!p1.full_frame);
            assert_eq!(sender.available_window(), 2);

            t += Duration::from_millis(5);
            sender.mark_full();
            let f2 = sender
                .emit_from_framebuffer(&fb, stride, t)
                .unwrap()
                .expect("F2");
            assert!(f2.full_frame);
            assert_eq!(sender.available_window(), 1);

            // Receiver queues P1 then F2: F2 supersedes P1, so receiver uploads ONLY F2 and sends
            // a single BatchAck { last_batch_seq: f2.batch_seq }.
            assert!(matches!(
                queue.push_batch(decode_tile_batch(p1, MAX_RING_DIM).unwrap()),
                PushBatchOutcome::Queued
            ));
            assert!(matches!(
                queue.push_batch(decode_tile_batch(f2.clone(), MAX_RING_DIM).unwrap()),
                PushBatchOutcome::Queued
            ));
            let drained = queue.drain();
            assert_eq!(drained.len(), 1);
            sender.handle_control(
                &RemotePacket::BatchAck {
                    last_batch_seq: f2.batch_seq,
                    window: None,
                },
                t,
            );
            assert_eq!(
                sender.available_window(),
                3,
                "FULL_FRAME supersede must reclaim all W=3 slots cleanly"
            );
            assert_eq!(sender.in_flight(), 0);
        }

        // RequestFull while batches are in flight: stale BatchAck for pre-recovery seq MUST NOT
        // over-commit window!
        t += Duration::from_millis(5);
        sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
        let pre = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .unwrap();
        let pre_seq = pre.batch_seq;
        sender.handle_control(
            &RemotePacket::RequestFull {
                reason: "test".to_owned(),
            },
            t,
        );
        assert_eq!(sender.available_window(), 3);
        t += Duration::from_millis(5);
        let rec = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .unwrap();
        assert!(rec.full_frame);
        assert_eq!(sender.in_flight(), 1);
        assert_eq!(sender.available_window(), 2);
        // Late ack for pre_seq arrives -> MUST be ignored!
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: pre_seq,
                window: None,
            },
            t,
        );
        assert_eq!(sender.in_flight(), 1);
        assert_eq!(sender.available_window(), 2);

        // Wrap-safe u32::MAX -> 0 -> 1 accounting.
        sender.set_seq_for_test(u32::MAX, u32::MAX);
        t += Duration::from_millis(5);
        sender.mark_dirty(DirtyRect::new(0, 0, 4, 4));
        let b0 = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .unwrap();
        assert_eq!(b0.batch_seq, 0);
        assert_eq!(sender.in_flight(), 1);
        t += Duration::from_millis(5);
        sender.mark_full();
        let b1 = sender
            .emit_from_framebuffer(&fb, stride, t)
            .unwrap()
            .unwrap();
        assert_eq!(b1.batch_seq, 1);
        assert_eq!(sender.in_flight(), 2);
        sender.handle_control(
            &RemotePacket::BatchAck {
                last_batch_seq: 1,
                window: None,
            },
            t,
        );
        assert_eq!(sender.in_flight(), 0);
        assert_eq!(sender.available_window(), 3);
    }

    /// `I2` + `I9` tests:
    /// 1. 3840x2160 FULL_FRAME + 400x240 follow-up patch BOTH queue & drain cleanly (no livelock!).
    /// 2. 4096x4096 FULL_FRAME + 1x1 patch AND lone 4096x2100 patch BOTH succeed.
    /// 3. Runaway multi-patch delta cap (4 × 9 MiB = 36 MiB > 32 MiB while count 4 < 8) trips
    ///    `OverflowRequestFull` (fails if the 32 MiB delta cap is removed!).
    /// 4. `ack_configure` from dropped overflow & awaiting_full batches is preserved on recovery.
    #[test]
    fn retina_full_frame_plus_patch_succeeds_and_runaway_patch_cap_preserves_ack_configure() {
        let make_batch =
            |seq: u32, w: u32, h: u32, rw: u32, rh: u32, full: bool, ack: Option<u64>| PixelBatch {
                batch_seq: seq,
                surface_gen: 1,
                width: w,
                height: h,
                scale_fp8: 512,
                format: PixelFormat::Bgra8,
                color_space: ColorSpace::Srgb,
                premultiplied: true,
                full_frame: full,
                ack_configure: ack,
                rects: vec![PixelRectUpdate {
                    x: 0,
                    y: 0,
                    width: rw,
                    height: rh,
                    stride: rw * 4,
                    data: vec![0u8; (rw as usize) * (rh as usize) * 4],
                }],
            };

        // 1. 3840x2160 FULL (~31.6 MiB) + 400x240 patch (~384 KiB) MUST both succeed!
        let mut q = RemoteEventQueue::default();
        assert!(matches!(
            q.push_batch(make_batch(1, 3840, 2160, 3840, 2160, true, Some(10))),
            PushBatchOutcome::Queued
        ));
        assert!(matches!(
            q.push_batch(make_batch(2, 3840, 2160, 400, 240, false, None)),
            PushBatchOutcome::Queued
        ));
        let drained = q.drain();
        assert_eq!(drained.len(), 2, "FULL + follow-up patch must both survive");

        // 2. 4096x4096 FULL (64 MiB) + 1x1 patch AND lone 4096x2100 patch (32.8 MiB) succeed!
        assert!(matches!(
            q.push_batch(make_batch(3, 4096, 4096, 4096, 4096, true, None)),
            PushBatchOutcome::Queued
        ));
        assert!(matches!(
            q.push_batch(make_batch(4, 4096, 4096, 1, 1, false, None)),
            PushBatchOutcome::Queued
        ));
        assert_eq!(q.drain().len(), 2);
        assert!(matches!(
            q.push_batch(make_batch(5, 4096, 4096, 4096, 2100, false, None)),
            PushBatchOutcome::Queued
        ));
        assert_eq!(q.drain().len(), 1);

        // 3. Mutation-killing 32 MiB runaway delta cap: 4 patches of 9 MiB (1536x1536x4 = 9 MiB)
        //    total 36 MiB > MAX_QUEUED_TILE_BYTES_DESKTOP (32 MiB) while count 4 < 8!
        let mut q2 = RemoteEventQueue::default();
        assert!(matches!(
            q2.push_batch(make_batch(10, 4096, 4096, 1536, 1536, false, Some(50))),
            PushBatchOutcome::Queued
        ));
        assert!(matches!(
            q2.push_batch(make_batch(11, 4096, 4096, 1536, 1536, false, Some(77))),
            PushBatchOutcome::Queued
        ));
        assert!(matches!(
            q2.push_batch(make_batch(12, 4096, 4096, 1536, 1536, false, None)),
            PushBatchOutcome::Queued
        ));
        assert!(
            matches!(
                q2.push_batch(make_batch(13, 4096, 4096, 1536, 1536, false, Some(88))),
                PushBatchOutcome::OverflowRequestFull
            ),
            "4th 9 MiB patch (36 MiB > 32 MiB cap, count 4 < 8) MUST trigger OverflowRequestFull"
        );
        // Dropped patch while awaiting_full carries ack 99 -> must ALSO be preserved!
        assert!(matches!(
            q2.push_batch(make_batch(14, 4096, 4096, 4, 4, false, Some(99))),
            PushBatchOutcome::DroppedAwaitingFull
        ));
        // Recovery FULL_FRAME with ack None MUST inherit max dropped ack_configure = Some(99)!
        assert!(matches!(
            q2.push_batch(make_batch(15, 16, 16, 16, 16, true, None)),
            PushBatchOutcome::Queued
        ));
        let rec = q2.drain();
        assert_eq!(rec.len(), 1);
        match &rec[0] {
            RemoteStreamEvent::Batch(b) => {
                assert_eq!(b.batch_seq, 15);
                assert_eq!(
                    b.ack_configure,
                    Some(99),
                    "recovery FULL_FRAME must preserve max(ack_configure) across overflow/awaiting_full drops"
                );
            }
            other => panic!("expected Batch, got {other:?}"),
        }
    }

    /// `I6` regression test: 10,000 Pings (yielding 10,000 Pongs) + control flood stay strictly
    /// bounded while preserving Ping-barrier ordering behind earlier control packets.
    #[test]
    fn outbound_control_queue_bounds_ten_thousand_pongs_and_preserves_barrier_order() {
        let ch = OutboundChannel::default();
        assert!(ch.push(RemotePacket::Visibility { visible: false }));
        assert!(ch.push(RemotePacket::SetPace { hz: 30 }));
        for nonce in 1u64..=10_000 {
            assert!(ch.push(RemotePacket::Pong { nonce }));
        }
        assert_eq!(
            ch.control_len(),
            3,
            "10,000 Pongs must coalesce to 1 slot behind Visibility and SetPace"
        );
        assert_eq!(
            ch.try_pop(),
            Some(RemotePacket::Visibility { visible: false })
        );
        assert_eq!(ch.try_pop(), Some(RemotePacket::SetPace { hz: 30 }));
        assert_eq!(ch.try_pop(), Some(RemotePacket::Pong { nonce: 10_000 }));
        assert_eq!(ch.try_pop(), None);

        // Flooding > OUTBOUND_CONTROL_CAP general control packets stays strictly bounded.
        for nonce in 1u64..=5_000 {
            assert!(ch.push(RemotePacket::Ping { nonce }));
        }
        assert!(
            ch.control_len() <= OUTBOUND_CONTROL_CAP,
            "control queue {} must stay <= OUTBOUND_CONTROL_CAP ({OUTBOUND_CONTROL_CAP})",
            ch.control_len()
        );
    }

    /// `I9` mutation-killing zip-bomb guard test: proves `decode_deflate` uses `take(expected + 1)`
    /// and stops reading BEFORE decoding subsequent corrupt blocks past `expected + 1`.
    #[test]
    fn deflate_zip_bomb_take_guard_stops_before_reading_past_expected_plus_one() {
        // Two valid RFC 1951 §3.2.4 non-final stored blocks of 32 KiB each (64 KiB total, larger
        // than miniz_oxide's 32 KiB internal ring buffer), immediately followed by an illegal
        // reserved block header (BFINAL=1, BTYPE=11 -> 0x07).
        let block_len: u16 = 32 * 1024;
        let mut crafted = Vec::with_capacity(2 * (5 + usize::from(block_len)) + 1);
        for _ in 0..2 {
            crafted.push(0x00); // BFINAL=0, BTYPE=00 (stored)
            crafted.extend_from_slice(&block_len.to_le_bytes());
            crafted.extend_from_slice(&(!block_len).to_le_bytes());
            crafted.extend_from_slice(&vec![0u8; usize::from(block_len)]);
        }
        crafted.push(0x07); // illegal reserved BTYPE=11

        // Counterfactual check: an unbounded DeflateDecoder reaches 0x07 and fails with I/O error.
        let mut raw_dec = DeflateDecoder::new(&crafted[..]);
        assert!(
            raw_dec.read_to_end(&mut Vec::new()).is_err(),
            "unbounded inflate must hit trailing illegal block 0x07"
        );

        // With `take(64 + 1)`, decode_deflate stops after reading 65 bytes of Block 1 and rejects
        // as zip-bomb WITHOUT ever reaching the illegal 0x07 byte! Removing `.take(expected + 1)`
        // reads past 64 KiB into 0x07 and fails with "invalid raw Deflate stream" instead.
        let err = decode_deflate(&crafted, 64).expect_err("must reject as zip-bomb");
        assert!(
            err.contains("zip-bomb"),
            "take(expected+1) guard must stop before corrupt trailing block, got: {err}"
        );
    }

    /// Minor regression tests: partial-only `FULL_FRAME` is rejected while multi-rect full covers
    /// pass, and peer `scale_fp8` is clamped into `MIN_SCALE_FP8..=MAX_SCALE_FP8` (`64..=4096`).
    #[test]
    fn partial_full_frame_rejected_and_peer_scale_fp8_clamped() {
        // Partial-only FULL_FRAME (only covers top-left 4x4 of an 8x8 surface) MUST be rejected.
        let partial_full = TileBatch {
            batch_seq: 1,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: 8,
            surface_h: 8,
            scale_fp8: 256,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: 4,
                h: 4,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![1, 2, 3, 255],
            }],
        };
        let err = decode_tile_batch(partial_full, MAX_RING_DIM).expect_err("partial FULL_FRAME");
        assert!(err.contains("do not cover full surface"), "{err}");

        // Two overlapping half-rects that miss the right half despite area == W*H MUST fail!
        assert!(!full_frame_covers_surface(
            8,
            8,
            &[(0, 0, 4, 8), (0, 0, 4, 8)]
        ));
        // Four exact quadrants covering 8x8 MUST pass!
        assert!(full_frame_covers_surface(
            8,
            8,
            &[(0, 0, 4, 4), (4, 0, 4, 4), (0, 4, 4, 4), (4, 4, 4, 4)]
        ));

        // Peer scale_fp8 below MIN_SCALE_FP8 (1) clamps to 64; above MAX_SCALE_FP8 clamps to 4096.
        let tiny_scale = decode_tile_batch(
            TileBatch {
                scale_fp8: 1,
                ..sample_batch_raw(1, 1, 2, 2, vec![0; 16], true)
            },
            MAX_RING_DIM,
        )
        .expect("tiny scale clamped");
        assert_eq!(tiny_scale.scale_fp8, MIN_SCALE_FP8);

        let huge_scale = decode_tile_batch(
            TileBatch {
                scale_fp8: u16::MAX,
                ..sample_batch_raw(2, 1, 2, 2, vec![0; 16], true)
            },
            MAX_RING_DIM,
        )
        .expect("huge scale clamped");
        assert_eq!(huge_scale.scale_fp8, MAX_SCALE_FP8);
    }

    /// Promise: queued `Key { pressed: false }` releases are never evicted when `OutboundChannel`
    /// saturates past `OUTBOUND_INPUT_CAP` with `Scroll`, key repeats, or non-repeat key presses.
    #[test]
    fn outbound_input_queue_preserves_key_releases_under_saturation() {
        let release_a = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: None,
            pressed: false,
            repeat: false,
            mods: Modifiers::default(),
        };

        let ch = OutboundChannel::default();
        assert!(ch.push(RemotePacket::Input {
            event: release_a.clone(),
        }));
        for i in 0..OUTBOUND_INPUT_CAP + 40 {
            let ev = match i % 3 {
                0 => SurfaceInput::Scroll {
                    dx: 0.0,
                    dy: i as f32,
                    x: 1.0,
                    y: 1.0,
                    mods: Modifiers::default(),
                },
                1 => SurfaceInput::Key {
                    key: "b".to_owned(),
                    code: Some("KeyB".to_owned()),
                    text: Some("b".to_owned()),
                    pressed: true,
                    repeat: true,
                    mods: Modifiers::default(),
                },
                _ => SurfaceInput::Key {
                    key: "c".to_owned(),
                    code: Some("KeyC".to_owned()),
                    text: Some("c".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            };
            assert!(ch.push(RemotePacket::Input { event: ev }));
        }

        let mut drained = Vec::new();
        while let Some(pkt) = ch.try_pop() {
            drained.push(pkt);
        }
        assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
        assert!(
            drained.contains(&RemotePacket::Input { event: release_a }),
            "KeyA release must survive > OUTBOUND_INPUT_CAP discrete input saturation"
        );
    }

    /// Promise: sans-IO [`RemoteStreamEndpoint`] handles 1-byte-at-a-time wire framing,
    /// `Ping -> Pong` replies, `Close` flush ordering, and clean EOF identically to the threaded
    /// client.
    #[test]
    fn remote_stream_endpoint_roundtrips_byte_by_byte_framing_ping_pong_and_close() {
        let mut ep = RemoteStreamEndpoint::new();
        ep.on_connected();

        let mut incoming = Vec::new();
        write_packet(
            &mut incoming,
            &RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "sans-io".to_owned(),
                    ..SurfaceMeta::default()
                },
                inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                max_dim: MAX_RING_DIM,
            },
        )
        .expect("encode Hello");
        write_packet(&mut incoming, &RemotePacket::Ping { nonce: 77 }).expect("encode Ping");
        for byte in incoming {
            ep.on_rx_bytes(&[byte]);
        }

        let events = ep.drain_events();
        assert!(matches!(events.first(), Some(RemoteStreamEvent::Connected)));
        assert!(events.iter().any(
            |ev| matches!(ev, RemoteStreamEvent::Hello { meta, .. } if meta.title == "sans-io")
        ));

        assert!(ep.send(RemotePacket::Close));
        let mut wire_out = Vec::new();
        let mut saw_close_done = false;
        while let Some(chunk) = ep.next_tx_bytes() {
            let b = chunk[0];
            wire_out.push(b);
            if ep.advance_tx(1) {
                saw_close_done = true;
            }
        }
        assert!(
            saw_close_done,
            "advancing past Close must signal shutdown_write"
        );

        let mut decoded = Vec::new();
        while let Some(pkt) = try_read_packet_from_buf(&mut wire_out).expect("decode outbound") {
            decoded.push(pkt);
        }
        assert_eq!(
            decoded,
            vec![RemotePacket::Pong { nonce: 77 }, RemotePacket::Close]
        );

        ep.on_rx_eof();
        assert!(ep.is_closed());
        assert_eq!(
            ep.drain_events(),
            vec![RemoteStreamEvent::Closed { reason: None }]
        );
    }

    /// Promise (tier 3): saturating `OutboundState` past `OUTBOUND_INPUT_CAP` with ONLY plain
    /// non-repeat key presses (`pressed: true, repeat: false`; no `PointerMotion`, `Scroll`, or
    /// repeats) evicts an older plain press and NEVER evicts a queued key release.
    #[test]
    fn outbound_input_queue_tier3_evicts_plain_key_press_before_key_release() {
        let release_a = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: None,
            pressed: false,
            repeat: false,
            mods: Modifiers::default(),
        };

        let ch = OutboundChannel::default();
        assert!(ch.push(RemotePacket::Input {
            event: release_a.clone(),
        }));
        for i in 0..(OUTBOUND_INPUT_CAP + 40) {
            assert!(ch.push(RemotePacket::Input {
                event: SurfaceInput::Key {
                    key: format!("k{i}"),
                    code: Some(format!("Key{i}")),
                    text: Some("x".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                },
            }));
        }

        let mut drained = Vec::new();
        while let Some(pkt) = ch.try_pop() {
            drained.push(pkt);
        }
        assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
        assert_eq!(
            drained.first(),
            Some(&RemotePacket::Input { event: release_a }),
            "tier-3 eviction must preserve queued KeyA release ahead of plain key presses"
        );
        // Earliest plain press (`Key0`) must have been evicted to make room while `KeyA` release stayed.
        assert!(
            !drained.iter().any(|p| matches!(
                p,
                RemotePacket::Input {
                    event: SurfaceInput::Key {
                        code: Some(c),
                        pressed: true,
                        ..
                    }
                } if c == "Key0"
            )),
            "tier-3 eviction must evict the oldest plain key press"
        );
    }

    /// Promise (tier 3 pointer-button release protection): saturating `OutboundState` with ONLY
    /// plain non-repeat presses preserves a queued `PointerButton { pressed: false }` release.
    #[test]
    fn outbound_input_queue_tier3_preserves_pointer_button_release_under_plain_press_saturation() {
        let button_release = SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: false,
            x: 12.0,
            y: 34.0,
            mods: Modifiers::default(),
        };

        let ch = OutboundChannel::default();
        assert!(ch.push(RemotePacket::Input {
            event: button_release.clone(),
        }));
        for i in 0..(OUTBOUND_INPUT_CAP + 40) {
            let ev = if i % 2 == 0 {
                SurfaceInput::Key {
                    key: format!("k{i}"),
                    code: Some(format!("Key{i}")),
                    text: None,
                    pressed: true,
                    repeat: false,
                    mods: Modifiers::default(),
                }
            } else {
                SurfaceInput::PointerButton {
                    button: MouseButton::Right,
                    pressed: true,
                    x: i as f32,
                    y: 0.0,
                    mods: Modifiers::default(),
                }
            };
            assert!(ch.push(RemotePacket::Input { event: ev }));
        }

        let mut drained = Vec::new();
        while let Some(pkt) = ch.try_pop() {
            drained.push(pkt);
        }
        assert_eq!(drained.len(), OUTBOUND_INPUT_CAP);
        assert_eq!(
            drained.first(),
            Some(&RemotePacket::Input {
                event: button_release
            }),
            "tier-3 eviction must never evict a queued PointerButton release"
        );
    }

    /// Promise: `on_tx_io_error` suppresses `RemoteStreamEvent::Closed` during a `Close` drain
    /// and emits `Closed { reason: Some(_) }` once on a non-`Close` transmit I/O error.
    #[test]
    fn remote_stream_endpoint_tx_io_error_suppresses_closed_only_during_close_drain() {
        // Branch A: fatal tx I/O error while draining `RemotePacket::Close` -> marks closed and
        // closes outbound, but emits NO `Closed` error event.
        let mut ep_close = RemoteStreamEndpoint::new();
        ep_close.on_connected();
        let _ = ep_close.drain_events();
        assert!(ep_close.send(RemotePacket::Close));
        let close_bytes = ep_close.next_tx_bytes().expect("Close bytes");
        assert!(!close_bytes.is_empty());
        assert!(!ep_close.advance_tx(1));
        ep_close.on_tx_io_error("broken pipe during close".to_owned());
        assert!(ep_close.is_closed());
        assert!(!ep_close.send(RemotePacket::Visibility { visible: true }));
        assert!(
            ep_close.drain_events().is_empty(),
            "tx I/O error while draining Close must not emit RemoteStreamEvent::Closed"
        );

        // Branch B: fatal tx I/O error while draining a non-`Close` packet -> emits `Closed`
        // once with the error reason, marks closed, and closes outbound.
        let mut ep_data = RemoteStreamEndpoint::new();
        ep_data.on_connected();
        let _ = ep_data.drain_events();
        assert!(ep_data.send(RemotePacket::Visibility { visible: false }));
        let _ = ep_data.next_tx_bytes().expect("Visibility bytes");
        ep_data.on_tx_io_error("connection reset".to_owned());
        assert!(ep_data.is_closed());
        assert!(!ep_data.send(RemotePacket::Visibility { visible: true }));
        assert_eq!(
            ep_data.drain_events(),
            vec![RemoteStreamEvent::Closed {
                reason: Some("connection reset".to_owned()),
            }]
        );
        ep_data.on_tx_io_error("second reset".to_owned());
        assert!(ep_data.drain_events().is_empty());
    }

    /// Promise: every read-side close path (`on_rx_eof`, `on_rx_error`, peer `Close`) closes the
    /// outbound queue so subsequent `send()` calls return `false`.
    #[test]
    fn remote_stream_endpoint_rx_close_rejects_subsequent_outbound_sends() {
        // 1. Clean peer EOF
        let mut ep_eof = RemoteStreamEndpoint::new();
        ep_eof.on_connected();
        ep_eof.on_rx_eof();
        assert!(ep_eof.is_closed());
        assert!(!ep_eof.send(RemotePacket::Visibility { visible: true }));
        assert!(!ep_eof.send(RemotePacket::Close));

        // 2. Fatal read-side transport error
        let mut ep_err = RemoteStreamEndpoint::new();
        ep_err.on_connected();
        ep_err.on_rx_error("peer reset".to_owned());
        assert!(ep_err.is_closed());
        assert!(!ep_err.send(RemotePacket::Visibility { visible: true }));
        assert!(!ep_err.send(RemotePacket::Close));

        // 3. Protocol `RemotePacket::Close` from peer
        let mut ep_peer_close = RemoteStreamEndpoint::new();
        ep_peer_close.on_connected();
        let mut wire = Vec::new();
        write_packet(&mut wire, &RemotePacket::Close).expect("encode Close");
        ep_peer_close.on_rx_bytes(&wire);
        assert!(ep_peer_close.is_closed());
        assert!(!ep_peer_close.send(RemotePacket::Visibility { visible: true }));
        assert!(!ep_peer_close.send(RemotePacket::Close));
    }

    /// Promise: `RemoteStreamEndpoint` emits `RemoteStreamEvent::Closed` at most once even when
    /// both rx EOF/error and tx I/O error trigger in either order.
    #[test]
    fn remote_stream_endpoint_emits_closed_at_most_once_across_rx_and_tx_errors() {
        // Order 1: rx EOF -> tx I/O error -> rx error
        let mut ep1 = RemoteStreamEndpoint::new();
        ep1.on_connected();
        let _ = ep1.drain_events();
        assert!(ep1.send(RemotePacket::Visibility { visible: false }));
        let _ = ep1.next_tx_bytes().expect("staged Visibility");
        ep1.on_rx_eof();
        ep1.on_tx_io_error("tx broken pipe".to_owned());
        ep1.on_rx_error("late rx error".to_owned());
        assert_eq!(
            ep1.drain_events(),
            vec![RemoteStreamEvent::Closed { reason: None }],
            "must emit exactly one Closed across rx EOF + tx error + rx error"
        );

        // Order 2: tx I/O error -> rx EOF -> rx error
        let mut ep2 = RemoteStreamEndpoint::new();
        ep2.on_connected();
        let _ = ep2.drain_events();
        assert!(ep2.send(RemotePacket::Visibility { visible: false }));
        let _ = ep2.next_tx_bytes().expect("staged Visibility");
        ep2.on_tx_io_error("tx broken pipe".to_owned());
        ep2.on_rx_eof();
        ep2.on_rx_error("rx reset".to_owned());
        assert_eq!(
            ep2.drain_events(),
            vec![RemoteStreamEvent::Closed {
                reason: Some("tx broken pipe".to_owned()),
            }],
            "must emit exactly one Closed across tx error + rx EOF + rx error"
        );
    }

    /// Promise: a dropped `RemotePacket::Close` in the shared `OutboundTxFramer` marks `closed`,
    /// closes `outbound`, and requests `Shutdown::Write` identically across both
    /// `RemoteStreamEndpoint` and `writer_loop`'s `apply_writer_effects`.
    #[test]
    fn outbound_tx_framer_dropped_close_marks_closed_closes_outbound_and_requests_shutdown_write() {
        let mut framer = OutboundTxFramer::default();
        let mut packets = VecDeque::from([RemotePacket::Close]);
        let mut dropped_msg = String::new();
        let step = framer.prepare_tx_with(
            || packets.pop_front(),
            |_, _| {
                Err(WritePacketError::DroppedPacket(
                    "injected close drop".to_owned(),
                ))
            },
            |msg| dropped_msg = msg.to_owned(),
        );
        assert_eq!(dropped_msg, "injected close drop");
        assert!(framer.take_shutdown_write());
        assert!(!framer.take_shutdown_write());
        assert_eq!(
            step,
            OutboundTxStep::Stop(OutboundTxEffects {
                mark_closed: true,
                close_outbound: true,
                shutdown: Some(TxShutdown::Write),
                emit_closed: None,
            })
        );

        // Verify `RemoteStreamEndpoint::apply_tx_effects` matches the contract.
        let mut ep = RemoteStreamEndpoint::new();
        assert!(ep.apply_tx_effects(OutboundTxEffects {
            mark_closed: true,
            close_outbound: true,
            shutdown: Some(TxShutdown::Write),
            emit_closed: None,
        }));
        assert!(ep.is_closed());
        assert!(!ep.send(RemotePacket::Visibility { visible: true }));
        assert!(ep.drain_events().is_empty());

        // Verify `apply_writer_effects` matches the exact same contract on a real Unix socketpair.
        let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
        server_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let mut transport = RemoteTransport::Unix(client_sock);
        let shutdown = AtomicBool::new(false);
        let closed = AtomicBool::new(false);
        let closed_emitted = AtomicBool::new(false);
        let events = (Mutex::new(RemoteEventQueue::default()), Condvar::new());
        let outbound = OutboundChannel::default();
        let wake = || {};
        let mut io = WriterIo {
            transport: &mut transport,
            shutdown: &shutdown,
            closed: &closed,
            closed_emitted: &closed_emitted,
            events: &events,
            outbound: &outbound,
            wake: &wake,
        };
        apply_writer_effects(
            &mut io,
            OutboundTxEffects {
                mark_closed: true,
                close_outbound: true,
                shutdown: Some(TxShutdown::Write),
                emit_closed: None,
            },
        );
        assert!(closed.load(Ordering::Acquire));
        assert!(!outbound.push(RemotePacket::Visibility { visible: true }));
        assert!(events.0.lock().expect("events").drain().is_empty());
        // Peer observes clean EOF from `Shutdown::Write`.
        let mut buf = [0u8; 8];
        assert_eq!(server_sock.read(&mut buf).expect("peer read"), 0);
    }

    /// Promise: once `shutdown` is set to `true`, `writer_loop` exits immediately without
    /// transmitting a queued outbound packet onto the transport.
    #[test]
    fn writer_loop_exits_without_transmitting_queued_packet_after_shutdown() {
        let (client_sock, mut server_sock) = UnixStream::pair().expect("unix socketpair");
        let mut transport = RemoteTransport::Unix(client_sock);
        let shutdown = AtomicBool::new(true);
        let closed = AtomicBool::new(false);
        let closed_emitted = AtomicBool::new(false);
        let events = (Mutex::new(RemoteEventQueue::default()), Condvar::new());
        let outbound = OutboundChannel::default();
        let wake = || {};

        assert!(outbound.push(RemotePacket::Visibility { visible: true }));
        // Close outbound so even a broken writer that ignores `shutdown` terminates after popping
        // the queued packet instead of blocking forever on a second `pop()`.
        outbound.close();

        writer_loop(
            &mut transport,
            &shutdown,
            &closed,
            &closed_emitted,
            &events,
            &outbound,
            &wake,
        );
        // Drop the writer side so `server_sock` reaches EOF immediately after any leaked bytes.
        drop(transport);
        server_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set_read_timeout");
        let mut received = Vec::new();
        server_sock
            .read_to_end(&mut received)
            .expect("read server_sock to EOF");
        assert!(
            received.is_empty(),
            "writer_loop must not transmit queued packets after shutdown is set (sent {} bytes)",
            received.len()
        );
    }

    /// Promise: a real OS write error in `writer_loop` (with the peer's write half kept open so
    /// `reader_loop` stays blocked) deterministically emits `RemoteStreamEvent::Closed { reason: Some(_) }`
    /// originating from `writer_loop`, wakes the host, closes outbound, and marks `client.is_closed()`.
    #[test]
    fn writer_loop_real_unix_write_error_emits_closed_and_marks_client_closed() {
        let (client_sock, server_sock) = UnixStream::pair().expect("unix socketpair");
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let client = RemoteStreamClient::from_unix_stream(
            client_sock,
            "writer-epipe-test".to_owned(),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .expect("from_unix_stream");
        assert_eq!(
            client.recv_event_timeout(Duration::from_secs(2)),
            Some(RemoteStreamEvent::Connected)
        );

        // Half-close ONLY the peer's read end while keeping `server_sock` alive so `reader_loop`
        // cannot see EOF; writing from `writer_loop` hits real OS `EPIPE` immediately.
        server_sock
            .shutdown(Shutdown::Read)
            .expect("shutdown server read half");
        let wakes_before = wakes.load(Ordering::SeqCst);
        assert!(client.send_visibility(false));

        match client
            .recv_event_timeout(Duration::from_secs(3))
            .expect("Closed event from writer_loop")
        {
            RemoteStreamEvent::Closed {
                reason: Some(reason),
            } => {
                assert!(
                    reason.contains("failed writing"),
                    "expected Closed reason from writer_loop write error, got: {reason}"
                );
            }
            other => panic!("expected Closed with write error reason, got {other:?}"),
        }
        assert!(client.is_closed());
        assert!(!client.send_visibility(true));
        assert!(wakes.load(Ordering::SeqCst) > wakes_before);

        drop(server_sock);
        drop(client);
    }

    /// Promise: when the peer is already closed or read-shutdown at connect time (including with
    /// queued outbound packets ready for `writer_loop`), `RemoteStreamClient` always emits
    /// `Connected` strictly before `Closed` on both `from_unix_stream` and background openers.
    #[test]
    fn remote_stream_client_always_emits_connected_before_closed_on_immediate_peer_drop() {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        // 1. Direct `from_unix_stream` with an already-dropped peer socket.
        for iter in 0..16 {
            let (client_sock, server_sock) = UnixStream::pair().expect("pair");
            drop(server_sock);
            let client = RemoteStreamClient::from_unix_stream(
                client_sock,
                format!("immediate-drop-{iter}"),
                Arc::clone(&wake),
            )
            .expect("from_unix_stream");
            let _ = client.send_visibility(false);

            let first = client
                .recv_event_timeout(Duration::from_secs(3))
                .expect("first event");
            let second = client
                .recv_event_timeout(Duration::from_secs(3))
                .expect("second event");
            assert_eq!(
                first,
                RemoteStreamEvent::Connected,
                "iter {iter}: Connected must precede Closed (got {first:?}, then {second:?})"
            );
            assert!(
                matches!(second, RemoteStreamEvent::Closed { .. }),
                "iter {iter}: expected Closed after Connected, got {second:?}"
            );
            assert!(client.is_closed());
            drop(client);
        }

        // 2. Background opener (`connect_background_inner`) with an outbound packet already
        // queued BEFORE connect completes and a peer socket that immediately fails writes/reads.
        for iter in 0..16 {
            let (client_sock, server_sock) = UnixStream::pair().expect("pair");
            let keep_server = if iter % 2 == 0 {
                server_sock
                    .shutdown(Shutdown::Read)
                    .expect("shutdown server read");
                Some(server_sock)
            } else {
                drop(server_sock);
                None
            };
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let client = RemoteStreamClient::from_unix_opener_background(
                format!("bg-immediate-drop-{iter}"),
                Arc::clone(&wake),
                move || {
                    go_rx.recv().map_err(|e| format!("gate canceled: {e}"))?;
                    Ok(client_sock)
                },
            )
            .expect("from_unix_opener_background");
            // Queue a packet BEFORE the opener returns so `writer_thread` immediately hits EPIPE
            // the moment it starts.
            assert!(client.send_visibility(false));
            go_tx.send(()).expect("release opener");

            let first = client
                .recv_event_timeout(Duration::from_secs(3))
                .expect("first bg event");
            let second = client
                .recv_event_timeout(Duration::from_secs(3))
                .expect("second bg event");
            assert_eq!(
                first,
                RemoteStreamEvent::Connected,
                "bg iter {iter}: Connected must precede Closed (got {first:?}, then {second:?})"
            );
            assert!(
                matches!(second, RemoteStreamEvent::Closed { .. }),
                "bg iter {iter}: expected Closed after Connected, got {second:?}"
            );
            assert!(client.is_closed());
            drop(keep_server);
            drop(client);
        }
    }
}
