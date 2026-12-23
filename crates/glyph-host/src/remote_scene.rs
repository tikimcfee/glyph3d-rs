//! Profile 3A — 3D / Game Authoritative State Streams (`PLAN.md §4.4A`, Phase 3b).
//!
//! Synchronizes authoritative 3D scene / camera / node-transform state over split `(ctrl_fd,
//! data_fd)` channels from `<bus_dir>/data.sock` so rendering runs locally inside Stage at native
//! DPI and display refresh rate (`10–400 Kbps` instead of `10 Mbps` video):
//!
//! - **Small deltas (`14 + payload.len() <= max_datagram_payload`):** `0x01 DATAGRAM` carrying a
//!   14-byte little-endian header:
//!   `[generation: u16][tick: u32][base_tick: u32][flags: u16 (KEYFRAME | LZ4)][payload_len: u16]`
//! - **Multi-KB keyframes / large deltas:** `0x02 STREAM_NEW` (`latest_wins` uni-stream) carrying
//!   a 16-byte little-endian header:
//!   `[generation: u16][tick: u32][base_tick: u32][flags: u16 (KEYFRAME | LZ4)][payload_len: u32 LE]`
//! - **Paired reliable `ctrl_fd`:** `[len: u32 LE][json]` carrying [`SceneControlMsg`] (`Input`,
//!   `AckBaseline`, `RequestBaseline`, `Close`).
//! - **Confirmed-Baseline Delta Ring (`StateAuthorityRing`, `K = 16..=32`):** diffs tick `T`
//!   against `last_acked.tick` (never unconfirmed `T-1`), so losing datagram `T` self-heals on
//!   `T+1` in `0 RTT`; burst loss `> K` or a `generation` bump automatically emits `KEYFRAME`
//!   via `0x02 STREAM_NEW` until `AckBaseline` re-anchors datagrams.
//! - **1-Slot Overwrite Mailbox + Cadence Adaptation (`60 -> 30 -> 15 Hz`):** zero queue buildup,
//!   driven by piggybacked `0x05 PATH_TELEMETRY` (zero polling timers).

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use agent_dp_wire::{read_data_frame, write_data_frame, DataFrame, PathTelemetry};
use glyph_port::SurfaceInput;
use serde::{Deserialize, Serialize};

use crate::providers::Scene3DProvider;

/// Exact Profile 3A app datagram header length in bytes (`PLAN.md §4.4A`: 14 B).
pub const STATE_DATAGRAM_HEADER_LEN: usize = 14;
/// Exact Profile 3A `latest_wins` stream header length in bytes (`PLAN.md §4.4A`: 16 B).
pub const STATE_STREAM_HEADER_LEN: usize = 16;
/// Default safe initial datagram payload budget (`min_mtu 1200` -> `1162` usable - 2 B busd channel ID).
pub const DEFAULT_MAX_DATAGRAM_PAYLOAD: u16 = 1_160;
/// Hard cap on a single state stream payload (`2 MiB`).
pub const MAX_STATE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// Maximum JSON control message size on `ctrl_fd` (`64 KiB`).
pub const MAX_SCENE_CTRL_BYTES: usize = 64 * 1024;

/// State flag bit 0: full authoritative keyframe (`base_tick == 0`).
pub const STATE_FLAG_KEYFRAME: u16 = 1 << 0;
/// State flag bit 1: payload is LZ4-block compressed (`[uncompressed_len: u32 LE][lz4_block]`).
pub const STATE_FLAG_LZ4: u16 = 1 << 1;

/// Minimum supported confirmed-baseline delta ring depth (`K`).
pub const MIN_BASELINE_RING_K: usize = 16;
/// Maximum supported confirmed-baseline delta ring depth (`K`).
pub const MAX_BASELINE_RING_K: usize = 32;
/// Default confirmed-baseline delta ring depth (`K = 32`).
pub const DEFAULT_BASELINE_RING_K: usize = 32;

/// Bounded write timeout on paired `ctrl_fd`/`data_fd` background writer threads.
const SCENE_SOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum queued outbound control messages on `ctrl_fd`.
const SCENE_CTRL_QUEUE_CAP: usize = 256;
/// Maximum queued outbound `SurfaceInput` events on `ctrl_fd`.
const SCENE_INPUT_QUEUE_CAP: usize = 256;

/// RFC 1982 modular strictly-greater comparison for wrapping `u32` simulation ticks.
#[inline]
const fn u32_gt(a: u32, b: u32) -> bool {
    a != b && (a.wrapping_sub(b) as i32) > 0
}

/// RFC 1982 modular strictly-less comparison for wrapping `u16` authority generations.
#[inline]
const fn u16_lt(a: u16, b: u16) -> bool {
    a != b && (a.wrapping_sub(b) as i16) < 0
}

/// Authoritative 3D scene node transform replicated to Stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneNodeTransform {
    pub translation: [f32; 3],
    pub rotation_xyzw: [f32; 4],
    pub scale: [f32; 3],
    pub visible: bool,
    pub flags: u32,
}

impl Default for SceneNodeTransform {
    fn default() -> Self {
        Self {
            translation: [0.0, 0.0, 0.0],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 1.0, 1.0],
            visible: true,
            flags: 0,
        }
    }
}

impl SceneNodeTransform {
    const WIRE_LEN: usize = 3 * 4 + 4 * 4 + 3 * 4 + 1 + 4; // 45 bytes

    fn write_to(&self, out: &mut Vec<u8>) {
        for v in self.translation {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in self.rotation_xyzw {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in self.scale {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.push(u8::from(self.visible));
        out.extend_from_slice(&self.flags.to_le_bytes());
    }

    fn read_from(src: &[u8]) -> Result<Self, String> {
        if src.len() < Self::WIRE_LEN {
            return Err("SceneNodeTransform truncated".to_owned());
        }
        let f = |off: usize| f32::from_le_bytes(src[off..off + 4].try_into().expect("4 bytes"));
        Ok(Self {
            translation: [f(0), f(4), f(8)],
            rotation_xyzw: [f(12), f(16), f(20), f(24)],
            scale: [f(28), f(32), f(36)],
            visible: src[40] != 0,
            flags: u32::from_le_bytes(src[41..45].try_into().expect("4 bytes")),
        })
    }

    fn bit_eq(&self, other: &Self) -> bool {
        self.translation.map(f32::to_bits) == other.translation.map(f32::to_bits)
            && self.rotation_xyzw.map(f32::to_bits) == other.rotation_xyzw.map(f32::to_bits)
            && self.scale.map(f32::to_bits) == other.scale.map(f32::to_bits)
            && self.visible == other.visible
            && self.flags == other.flags
    }
}

/// Complete authoritative 3D scene snapshot at simulation `tick`.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneStateSnapshot {
    pub tick: u32,
    pub camera_eye: [f32; 3],
    pub camera_yaw: f32,
    pub camera_pitch: f32,
    pub nodes: BTreeMap<u32, SceneNodeTransform>,
}

impl Default for SceneStateSnapshot {
    fn default() -> Self {
        Self {
            tick: 0,
            camera_eye: [0.0, 0.0, 10.0],
            camera_yaw: 0.0,
            camera_pitch: 0.0,
            nodes: BTreeMap::new(),
        }
    }
}

impl SceneStateSnapshot {
    /// Encode a complete snapshot (`KEYFRAME` payload).
    #[must_use]
    pub fn encode_keyframe(&self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(24 + self.nodes.len() * (4 + SceneNodeTransform::WIRE_LEN));
        for v in self.camera_eye {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.camera_yaw.to_le_bytes());
        out.extend_from_slice(&self.camera_pitch.to_le_bytes());
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for (&id, node) in &self.nodes {
            out.extend_from_slice(&id.to_le_bytes());
            node.write_to(&mut out);
        }
        out
    }

    /// Decode a complete snapshot (`KEYFRAME` payload) at `tick`.
    ///
    /// # Errors
    /// Returns an error if the payload is truncated or has trailing bytes.
    pub fn decode_keyframe(tick: u32, src: &[u8]) -> Result<Self, String> {
        if src.len() < 24 {
            return Err("keyframe snapshot truncated".to_owned());
        }
        let f = |off: usize| f32::from_le_bytes(src[off..off + 4].try_into().expect("4 bytes"));
        let camera_eye = [f(0), f(4), f(8)];
        let camera_yaw = f(12);
        let camera_pitch = f(16);
        let count = u32::from_le_bytes(src[20..24].try_into().expect("4 bytes")) as usize;
        let entry_len = 4 + SceneNodeTransform::WIRE_LEN;
        let expected = 24usize
            .checked_add(
                count
                    .checked_mul(entry_len)
                    .ok_or_else(|| "keyframe node count overflow".to_owned())?,
            )
            .ok_or_else(|| "keyframe length overflow".to_owned())?;
        if src.len() != expected {
            return Err(format!(
                "keyframe len {} != expected {expected} ({count} nodes)",
                src.len()
            ));
        }
        let mut nodes = BTreeMap::new();
        let mut pos = 24;
        for _ in 0..count {
            let id = u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes"));
            pos += 4;
            let node =
                SceneNodeTransform::read_from(&src[pos..pos + SceneNodeTransform::WIRE_LEN])?;
            pos += SceneNodeTransform::WIRE_LEN;
            nodes.insert(id, node);
        }
        Ok(Self {
            tick,
            camera_eye,
            camera_yaw,
            camera_pitch,
            nodes,
        })
    }

    /// Encode a compact delta against `base`: only changed camera fields, added/updated nodes,
    /// and removed node IDs.
    #[must_use]
    pub fn encode_delta_from(&self, base: &Self) -> Vec<u8> {
        let cam_changed = self.camera_eye.map(f32::to_bits) != base.camera_eye.map(f32::to_bits)
            || self.camera_yaw.to_bits() != base.camera_yaw.to_bits()
            || self.camera_pitch.to_bits() != base.camera_pitch.to_bits();

        let mut upserts: Vec<(u32, &SceneNodeTransform)> = Vec::new();
        for (&id, node) in &self.nodes {
            if !base.nodes.get(&id).is_some_and(|prev| prev.bit_eq(node)) {
                upserts.push((id, node));
            }
        }
        let mut removes: Vec<u32> = Vec::new();
        for &id in base.nodes.keys() {
            if !self.nodes.contains_key(&id) {
                removes.push(id);
            }
        }

        let mut out = Vec::with_capacity(
            9 + usize::from(cam_changed) * 20
                + upserts.len() * (4 + SceneNodeTransform::WIRE_LEN)
                + removes.len() * 4,
        );
        out.push(u8::from(cam_changed));
        if cam_changed {
            for v in self.camera_eye {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&self.camera_yaw.to_le_bytes());
            out.extend_from_slice(&self.camera_pitch.to_le_bytes());
        }
        out.extend_from_slice(&(upserts.len() as u32).to_le_bytes());
        for (id, node) in upserts {
            out.extend_from_slice(&id.to_le_bytes());
            node.write_to(&mut out);
        }
        out.extend_from_slice(&(removes.len() as u32).to_le_bytes());
        for id in removes {
            out.extend_from_slice(&id.to_le_bytes());
        }
        out
    }

    /// Apply a delta payload onto `self` (the confirmed `base_tick` baseline) to construct tick `tick`.
    ///
    /// # Errors
    /// Returns an error if the delta payload is malformed or truncated.
    pub fn apply_delta(&self, tick: u32, src: &[u8]) -> Result<Self, String> {
        if src.is_empty() {
            return Err("empty delta payload".to_owned());
        }
        let mut next = self.clone();
        next.tick = tick;
        let mut pos = 0usize;
        let cam_changed = src[pos] != 0;
        pos += 1;
        if cam_changed {
            if pos + 20 > src.len() {
                return Err("delta camera truncated".to_owned());
            }
            let f = |off: usize| f32::from_le_bytes(src[off..off + 4].try_into().expect("4 bytes"));
            next.camera_eye = [f(pos), f(pos + 4), f(pos + 8)];
            next.camera_yaw = f(pos + 12);
            next.camera_pitch = f(pos + 16);
            pos += 20;
        }
        if pos + 4 > src.len() {
            return Err("delta upsert count truncated".to_owned());
        }
        let upsert_count =
            u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes")) as usize;
        pos += 4;
        let entry_len = 4 + SceneNodeTransform::WIRE_LEN;
        let upserts_bytes = upsert_count
            .checked_mul(entry_len)
            .ok_or_else(|| "delta upsert overflow".to_owned())?;
        if pos.checked_add(upserts_bytes).is_none_or(|e| e > src.len()) {
            return Err("delta upserts truncated".to_owned());
        }
        for _ in 0..upsert_count {
            let id = u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes"));
            pos += 4;
            let node =
                SceneNodeTransform::read_from(&src[pos..pos + SceneNodeTransform::WIRE_LEN])?;
            pos += SceneNodeTransform::WIRE_LEN;
            next.nodes.insert(id, node);
        }
        if pos + 4 > src.len() {
            return Err("delta remove count truncated".to_owned());
        }
        let remove_count =
            u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes")) as usize;
        pos += 4;
        let removes_bytes = remove_count
            .checked_mul(4)
            .ok_or_else(|| "delta remove overflow".to_owned())?;
        if pos.checked_add(removes_bytes) != Some(src.len()) {
            return Err("delta remove list length mismatch".to_owned());
        }
        for _ in 0..remove_count {
            let id = u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes"));
            pos += 4;
            next.nodes.remove(&id);
        }
        Ok(next)
    }
}

/// Decoded Profile 3A state packet (from either a 14 B datagram or a 16 B `latest_wins` stream).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatePacket {
    pub generation: u16,
    pub tick: u32,
    pub base_tick: u32,
    pub flags: u16,
    pub payload: Vec<u8>,
}

impl StatePacket {
    /// Whether this packet carries a full keyframe (`STATE_FLAG_KEYFRAME`).
    #[must_use]
    pub const fn is_keyframe(&self) -> bool {
        (self.flags & STATE_FLAG_KEYFRAME) != 0
    }

    /// Whether `payload` is LZ4-block compressed (`STATE_FLAG_LZ4`).
    #[must_use]
    pub const fn is_lz4(&self) -> bool {
        (self.flags & STATE_FLAG_LZ4) != 0
    }

    /// Encode into the exact 14-byte app datagram header + payload (`0x01 DATAGRAM`).
    ///
    /// # Errors
    /// Returns an error if `payload.len() > u16::MAX` or exceeds `max_datagram_payload - 14`.
    pub fn encode_datagram(&self, max_datagram_payload: u16) -> Result<Vec<u8>, String> {
        let cap = usize::from(max_datagram_payload).saturating_sub(STATE_DATAGRAM_HEADER_LEN);
        if self.payload.len() > cap || self.payload.len() > usize::from(u16::MAX) {
            return Err(format!(
                "state payload {} B exceeds datagram capacity {cap} B",
                self.payload.len()
            ));
        }
        let mut out = Vec::with_capacity(STATE_DATAGRAM_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.tick.to_le_bytes());
        out.extend_from_slice(&self.base_tick.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode a 14-byte app datagram packet (`0x01 DATAGRAM`).
    ///
    /// # Errors
    /// Returns an error on truncation or length mismatch.
    pub fn decode_datagram(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < STATE_DATAGRAM_HEADER_LEN {
            return Err(format!(
                "state datagram truncated: {} < {STATE_DATAGRAM_HEADER_LEN}",
                bytes.len()
            ));
        }
        let payload_len = usize::from(u16::from_le_bytes([bytes[12], bytes[13]]));
        if bytes.len() != STATE_DATAGRAM_HEADER_LEN + payload_len {
            return Err(format!(
                "state datagram len {} != 14 + {payload_len}",
                bytes.len()
            ));
        }
        Ok(Self {
            generation: u16::from_le_bytes([bytes[0], bytes[1]]),
            tick: u32::from_le_bytes(bytes[2..6].try_into().expect("4 bytes")),
            base_tick: u32::from_le_bytes(bytes[6..10].try_into().expect("4 bytes")),
            flags: u16::from_le_bytes([bytes[10], bytes[11]]),
            payload: bytes[STATE_DATAGRAM_HEADER_LEN..].to_vec(),
        })
    }

    /// Encode into the exact 16-byte `latest_wins` stream header + payload (`0x02 STREAM_NEW`).
    ///
    /// # Errors
    /// Returns an error if `payload.len() > MAX_STATE_PAYLOAD_BYTES`.
    pub fn encode_stream(&self) -> Result<Vec<u8>, String> {
        if self.payload.len() > MAX_STATE_PAYLOAD_BYTES {
            return Err(format!(
                "state stream payload {} B exceeds cap {MAX_STATE_PAYLOAD_BYTES} B",
                self.payload.len()
            ));
        }
        let mut out = Vec::with_capacity(STATE_STREAM_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.tick.to_le_bytes());
        out.extend_from_slice(&self.base_tick.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    /// Decode a 16-byte `latest_wins` stream state packet (`0x02 STREAM_NEW`).
    ///
    /// # Errors
    /// Returns an error on truncation, oversize payload, or length mismatch.
    pub fn decode_stream(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < STATE_STREAM_HEADER_LEN {
            return Err(format!(
                "state stream truncated: {} < {STATE_STREAM_HEADER_LEN}",
                bytes.len()
            ));
        }
        let payload_len = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")) as usize;
        if payload_len > MAX_STATE_PAYLOAD_BYTES {
            return Err(format!(
                "state stream payload {payload_len} exceeds cap {MAX_STATE_PAYLOAD_BYTES}"
            ));
        }
        if bytes.len() != STATE_STREAM_HEADER_LEN + payload_len {
            return Err(format!(
                "state stream len {} != 16 + {payload_len}",
                bytes.len()
            ));
        }
        Ok(Self {
            generation: u16::from_le_bytes([bytes[0], bytes[1]]),
            tick: u32::from_le_bytes(bytes[2..6].try_into().expect("4 bytes")),
            base_tick: u32::from_le_bytes(bytes[6..10].try_into().expect("4 bytes")),
            flags: u16::from_le_bytes([bytes[10], bytes[11]]),
            payload: bytes[STATE_STREAM_HEADER_LEN..].to_vec(),
        })
    }
}

/// Reliable paired control messages carried over `ctrl_fd` for Profile 3A (`Priority +20`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SceneControlMsg {
    Input { event: SurfaceInput },
    AckBaseline { generation: u16, tick: u32 },
    RequestBaseline { generation: u16, reason: String },
    Close,
}

/// Write one length-prefixed JSON [`SceneControlMsg`] to `ctrl_fd`.
pub fn write_scene_ctrl<W: Write>(writer: &mut W, msg: &SceneControlMsg) -> io::Result<()> {
    let json = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode ctrl: {e}")))?;
    if json.len() > MAX_SCENE_CTRL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("scene ctrl {} exceeds {MAX_SCENE_CTRL_BYTES}", json.len()),
        ));
    }
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(&json)?;
    writer.flush()
}

/// Read one length-prefixed JSON [`SceneControlMsg`] from `ctrl_fd`.
pub fn read_scene_ctrl<R: Read>(reader: &mut R) -> io::Result<SceneControlMsg> {
    let mut len_buf = [0u8; 4];
    read_exact_eintr(reader, &mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_SCENE_CTRL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid scene ctrl len {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    read_exact_eintr(reader, &mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad scene ctrl: {e}")))
}

fn read_exact_eintr<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "scene ctrl_fd closed",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Pacing cadence step controller adapting state broadcast rate (`60 -> 30 -> 15 Hz`) from
/// piggybacked `0x05 PATH_TELEMETRY` (`PLAN.md §4.4A`, zero timers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CadenceController {
    hz: u16,
    healthy_streak: u8,
    prev_lost_packets: Option<u32>,
}

impl Default for CadenceController {
    fn default() -> Self {
        Self::new()
    }
}

impl CadenceController {
    /// Start at the full interactive `60 Hz` cadence.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hz: 60,
            healthy_streak: 0,
            prev_lost_packets: None,
        }
    }

    /// Current target cadence (`60`, `30`, or `15` Hz).
    #[must_use]
    pub const fn cadence_hz(&self) -> u16 {
        self.hz
    }

    /// Update target cadence from piggybacked [`PathTelemetry`] and return the new Hz.
    pub fn on_telemetry(&mut self, t: PathTelemetry) -> u16 {
        // Initialize cumulative loss baseline on the first sample so pre-existing QUIC connection
        // losses do not falsely step 60 -> 30 Hz on sample 1.
        let new_loss = match self.prev_lost_packets {
            Some(prev) => t.lost_packets.saturating_sub(prev),
            None => 0,
        };
        self.prev_lost_packets = Some(t.lost_packets);
        let stressed =
            t.is_stalled_50ms() || t.is_congested() || t.srtt_us >= 80_000 || new_loss >= 4;
        if stressed {
            self.healthy_streak = 0;
            self.hz = match self.hz {
                60 => 30,
                _ => 15,
            };
        } else if t.srtt_us < 40_000 && new_loss == 0 {
            self.healthy_streak = self.healthy_streak.saturating_add(1);
            if self.healthy_streak >= 3 {
                self.healthy_streak = 0;
                self.hz = match self.hz {
                    15 => 30,
                    _ => 60,
                };
            }
        } else {
            // Neutral band: do not accumulate recovery streak across elevated RTT / minor loss.
            self.healthy_streak = 0;
        }
        self.hz
    }
}

/// Confirmed-Baseline Delta Ring (`K = 16..=32`) for Profile 3A state authorities.
///
/// Retains the last `K` published snapshots and diffs tick `T` against `last_acked.tick`
/// (NEVER unconfirmed `T-1`):
/// - Dropping datagram `T` self-heals on `T+1` in **0 RTT** (zero baseline resync).
/// - Burst loss `> K` (where `last_acked.tick` ages out of the ring) or a `generation` bump
///   emits a `KEYFRAME` (`base_tick = 0`) over `0x02 STREAM_NEW` until `AckBaseline` re-anchors
///   datagram deltas.
pub struct StateAuthorityRing {
    generation: u16,
    ring_capacity: usize,
    ring: VecDeque<SceneStateSnapshot>,
    last_acked: Option<(u16, u32)>,
    max_datagram_payload: u16,
    cadence: CadenceController,
    compress_lz4: bool,
    keyframes_sent: u64,
    datagram_deltas_sent: u64,
    stream_deltas_sent: u64,
}

impl StateAuthorityRing {
    /// Construct an authority ring with depth `ring_k` (clamped into `16..=32`).
    #[must_use]
    pub fn new(ring_k: usize) -> Self {
        Self {
            generation: 1,
            ring_capacity: ring_k.clamp(MIN_BASELINE_RING_K, MAX_BASELINE_RING_K),
            ring: VecDeque::with_capacity(MAX_BASELINE_RING_K),
            last_acked: None,
            max_datagram_payload: DEFAULT_MAX_DATAGRAM_PAYLOAD,
            cadence: CadenceController::new(),
            compress_lz4: true,
            keyframes_sent: 0,
            datagram_deltas_sent: 0,
            stream_deltas_sent: 0,
        }
    }

    /// Current authority generation.
    #[must_use]
    pub const fn generation(&self) -> u16 {
        self.generation
    }

    /// Ring retention depth `K` (`16..=32`).
    #[must_use]
    pub const fn ring_capacity(&self) -> usize {
        self.ring_capacity
    }

    /// Current pacing cadence (`60`, `30`, or `15` Hz).
    #[must_use]
    pub const fn cadence_hz(&self) -> u16 {
        self.cadence.cadence_hz()
    }

    /// Current usable datagram payload budget (`<= max_datagram_size - 2`).
    #[must_use]
    pub const fn max_datagram_payload(&self) -> u16 {
        self.max_datagram_payload
    }

    /// Number of `KEYFRAME` stream frames emitted so far.
    #[must_use]
    pub const fn keyframes_sent(&self) -> u64 {
        self.keyframes_sent
    }

    /// Number of small delta datagrams emitted so far.
    #[must_use]
    pub const fn datagram_deltas_sent(&self) -> u64 {
        self.datagram_deltas_sent
    }

    /// Number of oversized deltas spilled to `0x02 STREAM_NEW`.
    #[must_use]
    pub const fn stream_deltas_sent(&self) -> u64 {
        self.stream_deltas_sent
    }

    /// Increment `generation`, clearing the snapshot ring and forcing a `KEYFRAME` over
    /// `0x02 STREAM_NEW` on the next tick until `AckBaseline` re-anchors datagrams.
    pub fn bump_generation(&mut self) -> u16 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.ring.clear();
        self.last_acked = None;
        self.generation
    }

    /// Process reliable control messages (`AckBaseline`, `RequestBaseline`).
    pub fn on_control(&mut self, msg: &SceneControlMsg) {
        match msg {
            SceneControlMsg::AckBaseline { generation, tick } => {
                if *generation == self.generation {
                    let advance = self
                        .last_acked
                        .is_none_or(|(g, t)| g != *generation || u32_gt(*tick, t));
                    if advance {
                        self.last_acked = Some((*generation, *tick));
                    }
                }
            }
            SceneControlMsg::RequestBaseline { generation, .. } => {
                if *generation == self.generation || *generation == 0 {
                    self.last_acked = None;
                }
            }
            SceneControlMsg::Input { .. } | SceneControlMsg::Close => {}
        }
    }

    /// Process piggybacked `0x05 PATH_TELEMETRY`: updates `max_datagram_payload` and adapts
    /// pacing cadence (`60 -> 30 -> 15 Hz`).
    pub fn on_telemetry(&mut self, telemetry: PathTelemetry) -> u16 {
        if telemetry.max_datagram_payload >= (STATE_DATAGRAM_HEADER_LEN as u16) + 64 {
            self.max_datagram_payload = telemetry.max_datagram_payload;
        }
        self.cadence.on_telemetry(telemetry)
    }

    /// Record `snapshot` in the `K`-entry ring and emit either a small `0x01 DATAGRAM` delta
    /// against `last_acked.tick` or a `0x02 STREAM_NEW` `KEYFRAME` / large delta.
    ///
    /// # Errors
    /// Returns an error if payload exceeds `MAX_STATE_PAYLOAD_BYTES`.
    pub fn publish_tick(&mut self, snapshot: SceneStateSnapshot) -> Result<DataFrame, String> {
        let confirmed_base = self.last_acked.and_then(|(gen_id, ack_tick)| {
            if gen_id != self.generation {
                return None;
            }
            self.ring.iter().find(|s| s.tick == ack_tick).cloned()
        });

        // Push snapshot into bounded K-entry ring (evicting oldest beyond K).
        if self.ring.len() == self.ring_capacity {
            self.ring.pop_front();
        }
        self.ring.push_back(snapshot.clone());

        if let Some(base) = confirmed_base {
            let raw_delta = snapshot.encode_delta_from(&base);
            let (payload, lz4_flag) = maybe_compress_lz4(&raw_delta, self.compress_lz4);
            let pkt = StatePacket {
                generation: self.generation,
                tick: snapshot.tick,
                base_tick: base.tick,
                flags: lz4_flag,
                payload,
            };
            let dgram_cap =
                usize::from(self.max_datagram_payload).saturating_sub(STATE_DATAGRAM_HEADER_LEN);
            if pkt.payload.len() <= dgram_cap {
                self.datagram_deltas_sent += 1;
                Ok(DataFrame::Datagram(
                    pkt.encode_datagram(self.max_datagram_payload)?,
                ))
            } else {
                self.stream_deltas_sent += 1;
                Ok(DataFrame::StreamNew(pkt.encode_stream()?))
            }
        } else {
            let raw_kf = snapshot.encode_keyframe();
            let (payload, lz4_flag) = maybe_compress_lz4(&raw_kf, self.compress_lz4);
            let pkt = StatePacket {
                generation: self.generation,
                tick: snapshot.tick,
                base_tick: 0,
                flags: STATE_FLAG_KEYFRAME | lz4_flag,
                payload,
            };
            self.keyframes_sent += 1;
            Ok(DataFrame::StreamNew(pkt.encode_stream()?))
        }
    }
}

/// Output produced by [`RemoteSceneClient::on_data_frame`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneReceiveOutcome {
    /// Newly applied snapshot (also written into the 1-slot overwrite mailbox).
    pub snapshot: Option<SceneStateSnapshot>,
    /// Control message to send back on `ctrl_fd` (`AckBaseline` or `RequestBaseline`).
    pub control_msg: Option<SceneControlMsg>,
}

/// Receiver state machine applying incoming Profile 3A datagrams and keyframe streams into a
/// 1-slot overwrite mailbox.
pub struct RemoteSceneClient {
    generation: u16,
    latest_tick: u32,
    has_synced: bool,
    baselines: VecDeque<SceneStateSnapshot>,
    max_baselines: usize,
    mailbox: Arc<Mutex<Option<SceneStateSnapshot>>>,
    baseline_requested_for: Option<(u16, u32)>,
    packets_applied: u64,
    stale_packets_dropped: u64,
    baseline_requests_sent: u64,
}

impl Default for RemoteSceneClient {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSceneClient {
    /// Construct a fresh Profile 3A receiver client with an empty 1-slot overwrite mailbox.
    #[must_use]
    pub fn new() -> Self {
        Self::with_mailbox(Arc::new(Mutex::new(None)))
    }

    /// Construct a client sharing `mailbox` (used by [`RemoteSceneBridge`]).
    #[must_use]
    pub fn with_mailbox(mailbox: Arc<Mutex<Option<SceneStateSnapshot>>>) -> Self {
        Self {
            generation: 0,
            latest_tick: 0,
            has_synced: false,
            baselines: VecDeque::with_capacity(MAX_BASELINE_RING_K),
            max_baselines: MAX_BASELINE_RING_K,
            mailbox,
            baseline_requested_for: None,
            packets_applied: 0,
            stale_packets_dropped: 0,
            baseline_requests_sent: 0,
        }
    }

    /// Active generation currently synchronized with the authority.
    #[must_use]
    pub const fn generation(&self) -> u16 {
        self.generation
    }

    /// Highest applied simulation tick in [`Self::generation`].
    #[must_use]
    pub const fn latest_tick(&self) -> u32 {
        self.latest_tick
    }

    /// Total applied state updates (keyframes + deltas).
    #[must_use]
    pub const fn packets_applied(&self) -> u64 {
        self.packets_applied
    }

    /// Total out-of-order / stale packets silently discarded.
    #[must_use]
    pub const fn stale_packets_dropped(&self) -> u64 {
        self.stale_packets_dropped
    }

    /// Total `RequestBaseline` messages emitted (must stay `0` under 0-RTT single-packet loss!).
    #[must_use]
    pub const fn baseline_requests_sent(&self) -> u64 {
        self.baseline_requests_sent
    }

    /// Take the newest snapshot from the 1-slot overwrite mailbox (`None` if unchanged).
    pub fn take_latest(&self) -> Option<SceneStateSnapshot> {
        self.mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Process one incoming [`DataFrame`] from `data_fd`.
    pub fn on_data_frame(&mut self, frame: &DataFrame) -> Result<SceneReceiveOutcome, String> {
        let pkt = match frame {
            DataFrame::Datagram(bytes) => StatePacket::decode_datagram(bytes)?,
            DataFrame::StreamNew(bytes) => StatePacket::decode_stream(bytes)?,
            DataFrame::StreamAppend(_)
            | DataFrame::StreamReset { .. }
            | DataFrame::PathTelemetry(_) => return Ok(SceneReceiveOutcome::default()),
        };

        let raw = if pkt.is_lz4() {
            decompress_lz4_framed(&pkt.payload)?
        } else {
            pkt.payload.clone()
        };

        if pkt.is_keyframe() {
            if self.has_synced
                && (u16_lt(pkt.generation, self.generation)
                    || (pkt.generation == self.generation && !u32_gt(pkt.tick, self.latest_tick)))
            {
                self.stale_packets_dropped += 1;
                return Ok(SceneReceiveOutcome::default());
            }
            let snap = SceneStateSnapshot::decode_keyframe(pkt.tick, &raw)?;
            if !self.has_synced || pkt.generation != self.generation {
                self.baselines.clear();
                self.generation = pkt.generation;
            }
            self.has_synced = true;
            self.latest_tick = snap.tick;
            self.baseline_requested_for = None;
            self.push_baseline(snap.clone());
            self.packets_applied += 1;
            *self.mailbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
            return Ok(SceneReceiveOutcome {
                snapshot: Some(snap),
                control_msg: Some(SceneControlMsg::AckBaseline {
                    generation: pkt.generation,
                    tick: pkt.tick,
                }),
            });
        }

        // Delta packet: reject stale generation or older/duplicate tick (RFC 1982 wrap-safe).
        if self.has_synced && u16_lt(pkt.generation, self.generation) {
            self.stale_packets_dropped += 1;
            return Ok(SceneReceiveOutcome::default());
        }
        if self.has_synced
            && pkt.generation == self.generation
            && !u32_gt(pkt.tick, self.latest_tick)
        {
            self.stale_packets_dropped += 1;
            return Ok(SceneReceiveOutcome::default());
        }

        // Find confirmed baseline matching `(pkt.generation, pkt.base_tick)`.
        let base = (self.has_synced && pkt.generation == self.generation)
            .then(|| self.baselines.iter().find(|b| b.tick == pkt.base_tick))
            .flatten()
            .cloned();

        let Some(base_snap) = base else {
            let key = (pkt.generation, pkt.base_tick);
            if self.baseline_requested_for != Some(key) {
                self.baseline_requested_for = Some(key);
                self.baseline_requests_sent += 1;
                return Ok(SceneReceiveOutcome {
                    snapshot: None,
                    control_msg: Some(SceneControlMsg::RequestBaseline {
                        generation: pkt.generation,
                        reason: format!(
                            "missing baseline gen={} base_tick={}",
                            pkt.generation, pkt.base_tick
                        ),
                    }),
                });
            }
            return Ok(SceneReceiveOutcome::default());
        };

        let snap = base_snap.apply_delta(pkt.tick, &raw)?;
        self.latest_tick = snap.tick;
        self.baseline_requested_for = None;
        self.push_baseline(snap.clone());
        self.packets_applied += 1;
        *self.mailbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
        Ok(SceneReceiveOutcome {
            snapshot: Some(snap),
            control_msg: Some(SceneControlMsg::AckBaseline {
                generation: pkt.generation,
                tick: pkt.tick,
            }),
        })
    }

    fn push_baseline(&mut self, snap: SceneStateSnapshot) {
        if self.baselines.len() == self.max_baselines {
            self.baselines.pop_front();
        }
        self.baselines.push_back(snap);
    }
}

#[derive(Default)]
struct SceneCtrlQueueState {
    control: VecDeque<SceneControlMsg>,
    input: VecDeque<SurfaceInput>,
    close_requested: bool,
    closed: bool,
}

/// Bounded non-blocking outbound channel for Profile 3A `ctrl_fd` messages, drained solely by a
/// dedicated background writer thread so Stage's UI thread and `Drop` never block on peer I/O.
#[derive(Default)]
struct SceneCtrlChannel {
    state: Mutex<SceneCtrlQueueState>,
    ready: Condvar,
}

impl SceneCtrlChannel {
    fn push(&self, msg: SceneControlMsg) -> bool {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed || q.close_requested {
            return false;
        }
        match msg {
            SceneControlMsg::Close => {
                q.close_requested = true;
            }
            SceneControlMsg::Input { event } => {
                if matches!(event, SurfaceInput::PointerMotion { .. }) {
                    if let Some(last) = q.input.back_mut() {
                        if matches!(last, SurfaceInput::PointerMotion { .. }) {
                            *last = event;
                            self.ready.notify_one();
                            return true;
                        }
                    }
                }
                if q.input.len() >= SCENE_INPUT_QUEUE_CAP {
                    if let Some(pos) = q
                        .input
                        .iter()
                        .position(|ev| matches!(ev, SurfaceInput::PointerMotion { .. }))
                    {
                        q.input.remove(pos);
                    } else {
                        q.input.pop_front();
                    }
                }
                q.input.push_back(event);
            }
            other => {
                if q.control.len() >= SCENE_CTRL_QUEUE_CAP {
                    let evicted = match &other {
                        SceneControlMsg::AckBaseline { .. } => q
                            .control
                            .iter()
                            .position(|m| matches!(m, SceneControlMsg::AckBaseline { .. })),
                        SceneControlMsg::RequestBaseline { .. } => q
                            .control
                            .iter()
                            .position(|m| matches!(m, SceneControlMsg::RequestBaseline { .. })),
                        _ => None,
                    };
                    if let Some(pos) = evicted {
                        q.control.remove(pos);
                    } else {
                        q.control.pop_front();
                    }
                }
                q.control.push_back(other);
            }
        }
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<SceneControlMsg> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(msg) = q.control.pop_front() {
                return Some(msg);
            }
            if let Some(event) = q.input.pop_front() {
                return Some(SceneControlMsg::Input { event });
            }
            if q.close_requested {
                q.close_requested = false;
                q.closed = true;
                return Some(SceneControlMsg::Close);
            }
            if q.closed {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn shutdown_scene_transport_ctl(ctl: &Mutex<Option<(UnixStream, UnixStream)>>) {
    if let Ok(guard) = ctl.lock() {
        if let Some((ctrl, data)) = guard.as_ref() {
            let _ = ctrl.shutdown(Shutdown::Both);
            let _ = data.shutdown(Shutdown::Both);
        }
    }
}

/// Async off-UI-thread bridge connecting split `(ctrl_fd, data_fd)` sockets to Stage's
/// 1-slot overwrite mailbox and `Scene3DProvider` camera/transform updates.
pub struct RemoteSceneBridge {
    mailbox: Arc<Mutex<Option<SceneStateSnapshot>>>,
    latest_nodes: BTreeMap<u32, SceneNodeTransform>,
    ctrl_outbound: Arc<SceneCtrlChannel>,
    data_writer: Arc<Mutex<Option<UnixStream>>>,
    transport_ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>>,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    _reader: Option<thread::JoinHandle<()>>,
}

impl RemoteSceneBridge {
    /// Spawn background reader & `ctrl_fd` writer threads on `(ctrl_fd, data_fd)` feeding a
    /// 1-slot overwrite mailbox and waking Stage via `wake` whenever a newer authoritative
    /// snapshot arrives.
    ///
    /// # Errors
    /// Returns an error if spawning the session thread fails.
    pub fn from_split_streams(
        ctrl_fd: UnixStream,
        data_fd: UnixStream,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::connect_split_background(wake, move || Ok((ctrl_fd, data_fd)))
    }

    /// Dial a split `(ctrl_fd, data_fd)` pair via `opener` off Stage's UI thread (`I5`) and run
    /// the Profile 3A reader & dedicated `ctrl_fd` writer loops in the background.
    ///
    /// # Errors
    /// Returns an error if spawning the background thread fails.
    pub fn connect_split_background<F>(
        wake: Arc<dyn Fn() + Send + Sync>,
        opener: F,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<(UnixStream, UnixStream), String> + Send + 'static,
    {
        let mailbox = Arc::new(Mutex::new(None));
        let ctrl_outbound = Arc::new(SceneCtrlChannel::default());
        let data_writer: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let transport_ctl: Arc<Mutex<Option<(UnixStream, UnixStream)>>> =
            Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_mailbox = Arc::clone(&mailbox);
        let reader_ctrl_out = Arc::clone(&ctrl_outbound);
        let reader_data_w = Arc::clone(&data_writer);
        let reader_ctl = Arc::clone(&transport_ctl);
        let reader_shutdown = Arc::clone(&shutdown);
        let reader_closed = Arc::clone(&closed);
        let handle = thread::Builder::new()
            .name("stage-scene-3a".to_owned())
            .spawn(move || {
                let (ctrl_fd, data_fd) = match opener() {
                    Ok(pair) => pair,
                    Err(err) => {
                        log::warn!("glyph-host: Profile 3A scene dial failed: {err}");
                        reader_closed.store(true, Ordering::Release);
                        reader_ctrl_out.close();
                        wake();
                        return;
                    }
                };
                if reader_shutdown.load(Ordering::Acquire) {
                    let _ = ctrl_fd.shutdown(Shutdown::Both);
                    let _ = data_fd.shutdown(Shutdown::Both);
                    return;
                }
                let (mut ctrl_writer, ctrl_ctl) = match (ctrl_fd.try_clone(), ctrl_fd.try_clone()) {
                    (Ok(w), Ok(c)) => (w, c),
                    (Err(e), _) | (_, Err(e)) => {
                        log::warn!("glyph-host: clone scene ctrl_fd failed: {e}");
                        reader_closed.store(true, Ordering::Release);
                        reader_ctrl_out.close();
                        wake();
                        return;
                    }
                };
                let (mut data_reader, data_w, data_ctl) = match (
                    data_fd.try_clone(),
                    data_fd.try_clone(),
                    data_fd.try_clone(),
                ) {
                    (Ok(r), Ok(w), Ok(c)) => (r, w, c),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                        log::warn!("glyph-host: clone scene data_fd failed: {e}");
                        reader_closed.store(true, Ordering::Release);
                        reader_ctrl_out.close();
                        wake();
                        return;
                    }
                };
                let _ = ctrl_writer.set_write_timeout(Some(SCENE_SOCK_WRITE_TIMEOUT));
                let _ = data_w.set_write_timeout(Some(SCENE_SOCK_WRITE_TIMEOUT));
                let _ = data_reader.set_read_timeout(None);

                {
                    let mut guard = reader_ctl.lock().unwrap_or_else(|e| e.into_inner());
                    if reader_shutdown.load(Ordering::Acquire) {
                        let _ = ctrl_ctl.shutdown(Shutdown::Both);
                        let _ = data_ctl.shutdown(Shutdown::Both);
                        return;
                    }
                    *guard = Some((ctrl_ctl, data_ctl));
                }
                *reader_data_w.lock().unwrap_or_else(|e| e.into_inner()) = Some(data_w);

                // Dedicated ctrl_fd writer thread: sole writer to `ctrl_fd`; any write error or
                // timeout immediately closes the stream so `[len][json]` framing is never torn.
                let cw_out = Arc::clone(&reader_ctrl_out);
                let cw_ctl = Arc::clone(&reader_ctl);
                let cw_shutdown = Arc::clone(&reader_shutdown);
                let cw_closed = Arc::clone(&reader_closed);
                let cw_wake = Arc::clone(&wake);
                let ctrl_w_join = thread::Builder::new()
                    .name("stage-scene-3a-cw".to_owned())
                    .spawn(move || {
                        while let Some(msg) = cw_out.pop() {
                            if cw_shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            let is_close = matches!(msg, SceneControlMsg::Close);
                            if let Err(err) = write_scene_ctrl(&mut ctrl_writer, &msg) {
                                if !is_close && !cw_shutdown.load(Ordering::Acquire) {
                                    log::warn!("glyph-host: scene ctrl_fd write failed: {err}");
                                    cw_closed.store(true, Ordering::Release);
                                    cw_out.close();
                                    shutdown_scene_transport_ctl(&cw_ctl);
                                    cw_wake();
                                }
                                break;
                            }
                            if is_close {
                                let _ = ctrl_writer.shutdown(Shutdown::Write);
                                break;
                            }
                        }
                    })
                    .ok();

                let mut client = RemoteSceneClient::with_mailbox(reader_mailbox);
                loop {
                    let frame = match read_data_frame(&mut data_reader) {
                        Ok(f) => f,
                        Err(_) => {
                            reader_closed.store(true, Ordering::Release);
                            wake();
                            break;
                        }
                    };
                    match client.on_data_frame(&frame) {
                        Ok(outcome) => {
                            if let Some(ctrl) = outcome.control_msg {
                                let _ = reader_ctrl_out.push(ctrl);
                            }
                            if outcome.snapshot.is_some() {
                                wake();
                            }
                        }
                        Err(err) => {
                            log::warn!("glyph-host: Profile 3A state decode error: {err}");
                        }
                    }
                }

                reader_ctrl_out.close();
                shutdown_scene_transport_ctl(&reader_ctl);
                if let Some(j) = ctrl_w_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("spawn scene state thread: {e}"))?;

        Ok(Self {
            mailbox,
            latest_nodes: BTreeMap::new(),
            ctrl_outbound,
            data_writer,
            transport_ctl,
            shutdown,
            closed,
            _reader: Some(handle),
        })
    }

    /// Forward an interactive input event non-blockingly over the reliable paired `ctrl_fd`.
    pub fn send_input(&self, event: SurfaceInput) -> io::Result<()> {
        if self.ctrl_outbound.push(SceneControlMsg::Input { event }) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "scene ctrl_fd closed",
            ))
        }
    }

    /// Write a `DataFrame` directly (for tests or symmetric authority peers).
    pub fn send_data_frame(&self, frame: &DataFrame) -> io::Result<()> {
        let mut guard = self.data_writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = guard.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "scene data_fd not connected yet",
            ));
        };
        write_data_frame(w, frame)
    }

    /// Whether the underlying `data_fd` has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Drain the 1-slot overwrite mailbox and update local replicated transforms.
    pub fn drain_latest(&mut self) -> Option<SceneStateSnapshot> {
        let snap = self
            .mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        self.latest_nodes = snap.nodes.clone();
        Some(snap)
    }

    /// Drain the 1-slot overwrite mailbox and apply the latest authoritative camera pose directly
    /// onto Stage's `Scene3DProvider`, returning the applied snapshot.
    pub(crate) fn apply_latest_to_scene(
        &mut self,
        scene: &mut Scene3DProvider,
    ) -> Option<SceneStateSnapshot> {
        let snap = self.drain_latest()?;
        scene.set_cam_pose(snap.camera_eye, snap.camera_yaw, snap.camera_pitch);
        Some(snap)
    }

    /// Latest replicated 3D node transforms applied from the authority.
    #[must_use]
    pub fn latest_nodes(&self) -> &BTreeMap<u32, SceneNodeTransform> {
        &self.latest_nodes
    }
}

impl Drop for RemoteSceneBridge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.ctrl_outbound.close();
        // `transport_ctl` is NEVER held across blocking I/O, so Drop returns immediately.
        shutdown_scene_transport_ctl(&self.transport_ctl);
    }
}

// ── Zero-dependency pure-Rust LZ4 block codec (`+0` Cargo crates) ────────────

fn maybe_compress_lz4(raw: &[u8], enabled: bool) -> (Vec<u8>, u16) {
    if !enabled || raw.len() < 48 {
        return (raw.to_vec(), 0);
    }
    let compressed = lz4_compress_block(raw);
    // Framed with 4-byte LE uncompressed length; only keep if genuinely smaller.
    if 4 + compressed.len() < raw.len() {
        let mut out = Vec::with_capacity(4 + compressed.len());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
        (out, STATE_FLAG_LZ4)
    } else {
        (raw.to_vec(), 0)
    }
}

fn decompress_lz4_framed(framed: &[u8]) -> Result<Vec<u8>, String> {
    if framed.len() < 4 {
        return Err("LZ4 framed payload truncated".to_owned());
    }
    let expected = u32::from_le_bytes(framed[0..4].try_into().expect("4 bytes")) as usize;
    if expected > MAX_STATE_PAYLOAD_BYTES {
        return Err(format!(
            "LZ4 uncompressed size {expected} exceeds cap {MAX_STATE_PAYLOAD_BYTES}"
        ));
    }
    lz4_decompress_block(&framed[4..], expected)
}

/// Pure-Rust spec-compliant LZ4 block compressor (4-byte hash table, zero unsafe).
pub fn lz4_compress_block(src: &[u8]) -> Vec<u8> {
    const HASH_LOG: usize = 12;
    const HASH_SIZE: usize = 1 << HASH_LOG;
    const MIN_MATCH: usize = 4;
    const LAST_LITERALS: usize = 5;
    const MF_LIMIT: usize = 12;

    let mut out = Vec::with_capacity(src.len() + src.len() / 255 + 16);
    if src.len() < MF_LIMIT {
        emit_lz4_literals(&mut out, src);
        return out;
    }

    let mut table = [usize::MAX; HASH_SIZE];
    let mut ip = 0usize;
    let mut anchor = 0usize;
    let limit = src.len() - LAST_LITERALS;
    let mf_limit = src.len() - MF_LIMIT;

    let hash4 = |pos: usize| -> usize {
        let v = u32::from_le_bytes(src[pos..pos + 4].try_into().expect("4 bytes"));
        ((v.wrapping_mul(2_654_435_761)) >> (32 - HASH_LOG)) as usize
    };

    ip += 1;
    while ip <= mf_limit {
        let h = hash4(ip);
        let candidate = table[h];
        table[h] = ip;

        if candidate != usize::MAX
            && ip > candidate
            && ip - candidate <= 65_535
            && src[candidate..candidate + 4] == src[ip..ip + 4]
        {
            let mut match_len = MIN_MATCH;
            while ip + match_len < limit && src[candidate + match_len] == src[ip + match_len] {
                match_len += 1;
            }
            let lit_len = ip - anchor;
            let token_lit = lit_len.min(15) as u8;
            let token_match = (match_len - MIN_MATCH).min(15) as u8;
            out.push((token_lit << 4) | token_match);
            if lit_len >= 15 {
                let mut rem = lit_len - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }
            out.extend_from_slice(&src[anchor..ip]);
            let offset = (ip - candidate) as u16;
            out.extend_from_slice(&offset.to_le_bytes());
            if match_len - MIN_MATCH >= 15 {
                let mut rem = match_len - MIN_MATCH - 15;
                while rem >= 255 {
                    out.push(255);
                    rem -= 255;
                }
                out.push(rem as u8);
            }
            ip += match_len;
            anchor = ip;
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        emit_lz4_literals(&mut out, &src[anchor..]);
    }
    out
}

fn emit_lz4_literals(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        let mut rem = lit_len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    out.extend_from_slice(lits);
}

/// Pure-Rust bounds-checked LZ4 block decompressor (rejects truncation, OOB offsets, and bombs).
pub fn lz4_decompress_block(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if expected_len > MAX_STATE_PAYLOAD_BYTES {
        return Err(format!(
            "LZ4 expected output {expected_len} exceeds hard cap {MAX_STATE_PAYLOAD_BYTES}"
        ));
    }
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024));
    let mut ip = 0usize;
    while ip < src.len() {
        let token = src[ip];
        ip += 1;
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                if ip >= src.len() {
                    return Err("LZ4 literal length truncated".to_owned());
                }
                let b = src[ip];
                ip += 1;
                lit_len = lit_len
                    .checked_add(usize::from(b))
                    .ok_or_else(|| "LZ4 literal length overflow".to_owned())?;
                if b != 255 {
                    break;
                }
            }
        }
        if ip.checked_add(lit_len).is_none_or(|e| e > src.len()) {
            return Err("LZ4 literals truncated".to_owned());
        }
        if out.len().saturating_add(lit_len) > expected_len {
            return Err("LZ4 literals exceed expected uncompressed length".to_owned());
        }
        out.extend_from_slice(&src[ip..ip + lit_len]);
        ip += lit_len;
        if ip >= src.len() {
            break;
        }
        if ip + 2 > src.len() {
            return Err("LZ4 match offset truncated".to_owned());
        }
        let offset = usize::from(u16::from_le_bytes([src[ip], src[ip + 1]]));
        ip += 2;
        if offset == 0 || offset > out.len() {
            return Err(format!(
                "LZ4 invalid match offset {offset} (output len {})",
                out.len()
            ));
        }
        let mut match_len = usize::from(token & 0x0F) + 4;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= src.len() {
                    return Err("LZ4 match length truncated".to_owned());
                }
                let b = src[ip];
                ip += 1;
                match_len = match_len
                    .checked_add(usize::from(b))
                    .ok_or_else(|| "LZ4 match length overflow".to_owned())?;
                if b != 255 {
                    break;
                }
            }
        }
        if out.len().saturating_add(match_len) > expected_len {
            return Err("LZ4 match exceeds expected uncompressed length".to_owned());
        }
        for _ in 0..match_len {
            let byte = out[out.len() - offset];
            out.push(byte);
        }
    }
    if out.len() != expected_len {
        return Err(format!(
            "LZ4 decoded {} bytes, expected {expected_len}",
            out.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    use agent_dp_wire::{TELEMETRY_FLAG_CONGESTED, TELEMETRY_FLAG_STALLED_50MS};

    use super::*;

    fn sample_snapshot(tick: u32, node_count: u32) -> SceneStateSnapshot {
        let mut nodes = BTreeMap::new();
        for id in 1..=node_count {
            let phase = (tick as f32) * 0.1 + (id as f32);
            nodes.insert(
                id,
                SceneNodeTransform {
                    translation: [phase, id as f32 * 2.0, -5.0],
                    rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
                    scale: [1.0, 1.0, 1.0],
                    visible: true,
                    flags: id,
                },
            );
        }
        SceneStateSnapshot {
            tick,
            camera_eye: [tick as f32 * 0.25, 1.5, 12.0],
            camera_yaw: (tick as f32) * 0.02,
            camera_pitch: -0.1,
            nodes,
        }
    }

    #[test]
    fn profile_3a_wire_headers_are_exact_14b_datagram_and_16b_stream_and_lz4_roundtrips() {
        let snap = sample_snapshot(7, 40);
        let raw = snap.encode_keyframe();
        let compressed = lz4_compress_block(&raw);
        assert!(
            compressed.len() < raw.len(),
            "structured 3D transforms should compress ({} vs {})",
            compressed.len(),
            raw.len()
        );
        let restored = lz4_decompress_block(&compressed, raw.len()).expect("decompress");
        assert_eq!(restored, raw);

        let dgram_pkt = StatePacket {
            generation: 3,
            tick: 100,
            base_tick: 98,
            flags: STATE_FLAG_LZ4,
            payload: vec![1, 2, 3, 4, 5],
        };
        let dgram_bytes = dgram_pkt.encode_datagram(1160).expect("encode dgram");
        assert_eq!(dgram_bytes.len(), STATE_DATAGRAM_HEADER_LEN + 5);
        assert_eq!(
            StatePacket::decode_datagram(&dgram_bytes).expect("decode dgram"),
            dgram_pkt
        );

        let stream_pkt = StatePacket {
            generation: 3,
            tick: 101,
            base_tick: 0,
            flags: STATE_FLAG_KEYFRAME | STATE_FLAG_LZ4,
            payload: vec![0xAB; 3000],
        };
        let stream_bytes = stream_pkt.encode_stream().expect("encode stream");
        assert_eq!(stream_bytes.len(), STATE_STREAM_HEADER_LEN + 3000);
        assert_eq!(
            StatePacket::decode_stream(&stream_bytes).expect("decode stream"),
            stream_pkt
        );
    }

    /// Proves confirmed-baseline delta ring under single-packet AND deterministic 2% simulated
    /// datagram loss: dropping tick `T` self-heals on `T+1` in 0 RTT (`0` baseline resync storms!).
    #[test]
    fn confirmed_baseline_ring_self_heals_single_and_two_percent_loss_in_zero_rtt() {
        let mut authority = StateAuthorityRing::new(32);
        let mut client = RemoteSceneClient::new();

        // Tick 1: initial KEYFRAME via 0x02 STREAM_NEW establishes baseline.
        let s1 = sample_snapshot(1, 10);
        let f1 = authority.publish_tick(s1.clone()).expect("tick 1");
        assert!(matches!(f1, DataFrame::StreamNew(_)));
        let r1 = client.on_data_frame(&f1).expect("apply 1");
        assert_eq!(r1.snapshot, Some(s1));
        let ack1 = r1.control_msg.expect("ack 1");
        assert_eq!(
            ack1,
            SceneControlMsg::AckBaseline {
                generation: 1,
                tick: 1
            }
        );
        authority.on_control(&ack1);

        // Single-packet drop: drop Tick 2 datagram completely; Tick 3 MUST still diff against
        // confirmed baseline Tick 1 and self-heal on Tick 3 in 0 RTT!
        let mut s2 = sample_snapshot(2, 10);
        s2.nodes.get_mut(&1).expect("node 1").translation[0] = 42.0;
        let f2 = authority.publish_tick(s2).expect("tick 2");
        assert!(matches!(f2, DataFrame::Datagram(_)));
        // Drop f2!

        let mut s3 = sample_snapshot(3, 10);
        s3.nodes.get_mut(&1).expect("node 1").translation[0] = 43.5;
        let f3 = authority.publish_tick(s3.clone()).expect("tick 3");
        assert!(matches!(f3, DataFrame::Datagram(_)));
        let r3 = client.on_data_frame(&f3).expect("apply 3");
        assert_eq!(r3.snapshot, Some(s3));
        assert_eq!(
            client.baseline_requests_sent(),
            0,
            "single-packet loss must self-heal in 0 RTT without RequestBaseline"
        );
        authority.on_control(&r3.control_msg.expect("ack 3"));

        // 2% simulated loss over 200 ticks (drop every 50th tick: 50, 100, 150, 200 -> wait, end on 201
        // so final tick lands). Every dropped tick self-heals on T+1 with ZERO extra keyframes!
        let initial_keyframes = authority.keyframes_sent();
        for tick in 4..=205u32 {
            let mut snap = sample_snapshot(1, 10);
            snap.tick = tick;
            snap.camera_eye[0] = tick as f32;
            snap.nodes
                .get_mut(&((tick % 10) + 1))
                .expect("node")
                .translation[1] = tick as f32;
            let frame = authority.publish_tick(snap.clone()).expect("publish");
            assert!(
                matches!(frame, DataFrame::Datagram(_)),
                "small delta at tick {tick} must use 0x01 DATAGRAM"
            );
            // Deterministic 2% loss (1 in 50 packets dropped).
            if tick % 50 == 0 {
                continue;
            }
            let out = client.on_data_frame(&frame).expect("apply");
            assert_eq!(out.snapshot, Some(snap));
            if let Some(ctrl) = out.control_msg {
                authority.on_control(&ctrl);
            }
        }
        assert_eq!(
            authority.keyframes_sent(),
            initial_keyframes,
            "2% datagram loss must produce 0 keyframe resync storms"
        );
        assert_eq!(client.baseline_requests_sent(), 0);
        assert_eq!(client.latest_tick(), 205);
    }

    /// Proves burst loss `> K` (where `last_acked.tick` ages out of the ring) AND `generation`
    /// bumps automatically switch to `KEYFRAME` via `0x02 STREAM_NEW` until `AckBaseline`
    /// re-anchors datagram deltas!
    #[test]
    fn burst_loss_exceeding_ring_and_generation_bump_recover_via_stream_new_keyframe() {
        let mut authority = StateAuthorityRing::new(16);
        assert_eq!(authority.ring_capacity(), 16);
        let mut client = RemoteSceneClient::new();

        // Establish baseline at tick 1.
        let f1 = authority.publish_tick(sample_snapshot(1, 6)).expect("t1");
        let r1 = client.on_data_frame(&f1).expect("apply 1");
        authority.on_control(&r1.control_msg.expect("ack 1"));

        // Drop 18 consecutive ticks (> K = 16) with NO AckBaseline reaching authority!
        for tick in 2..=19u32 {
            let _dropped = authority
                .publish_tick(sample_snapshot(tick, 6))
                .expect("drop");
        }
        // Now tick 1 has fallen out of the K=16 ring; tick 20 MUST emit a KEYFRAME via 0x02 STREAM_NEW!
        let s20 = sample_snapshot(20, 6);
        let f20 = authority.publish_tick(s20.clone()).expect("t20");
        assert!(
            matches!(f20, DataFrame::StreamNew(_)),
            "burst loss > K must emit KEYFRAME via 0x02 STREAM_NEW"
        );
        let DataFrame::StreamNew(ref raw20) = f20 else {
            unreachable!()
        };
        let pkt20 = StatePacket::decode_stream(raw20).expect("decode 20");
        assert!(pkt20.is_keyframe());
        assert_eq!(pkt20.base_tick, 0);

        // Client applies tick 20 keyframe and sends AckBaseline -> tick 21 re-anchors to DATAGRAM!
        let r20 = client.on_data_frame(&f20).expect("apply 20");
        assert_eq!(r20.snapshot, Some(s20));
        authority.on_control(&r20.control_msg.expect("ack 20"));

        let s21 = sample_snapshot(21, 6);
        let f21 = authority.publish_tick(s21.clone()).expect("t21");
        assert!(
            matches!(f21, DataFrame::Datagram(_)),
            "AckBaseline after burst keyframe must re-anchor datagrams"
        );
        let r21 = client.on_data_frame(&f21).expect("apply 21");
        assert_eq!(r21.snapshot, Some(s21));

        // Generation bump forces KEYFRAME via 0x02 STREAM_NEW even if client previously acked!
        let new_gen = authority.bump_generation();
        assert_eq!(new_gen, 2);
        let s1_g2 = sample_snapshot(1, 8);
        let fg2 = authority.publish_tick(s1_g2.clone()).expect("gen 2");
        assert!(matches!(fg2, DataFrame::StreamNew(_)));
        let rg2 = client.on_data_frame(&fg2).expect("apply gen 2");
        assert_eq!(rg2.snapshot, Some(s1_g2));
        assert_eq!(client.generation(), 2);
        authority.on_control(&rg2.control_msg.expect("ack gen 2"));

        let fg2_delta = authority
            .publish_tick(sample_snapshot(2, 8))
            .expect("gen 2 delta");
        assert!(matches!(fg2_delta, DataFrame::Datagram(_)));
    }

    #[test]
    fn cadence_adapts_60_to_30_to_15_hz_and_recovers_from_path_telemetry() {
        let mut authority = StateAuthorityRing::new(16);
        assert_eq!(authority.cadence_hz(), 60);

        // Congestion steps 60 -> 30 Hz.
        authority.on_telemetry(PathTelemetry {
            srtt_us: 95_000,
            cwnd_bytes: 16_384,
            lost_packets: 5,
            max_datagram_payload: 1_192,
            tx_queue_age_ms: 15,
            flags: TELEMETRY_FLAG_CONGESTED,
            pacing_rate_kbps: 2_000,
        });
        assert_eq!(authority.cadence_hz(), 30);
        assert_eq!(authority.max_datagram_payload(), 1_192);

        // Stall steps 30 -> 15 Hz.
        authority.on_telemetry(PathTelemetry {
            srtt_us: 110_000,
            cwnd_bytes: 12_000,
            lost_packets: 9,
            max_datagram_payload: 1_192,
            tx_queue_age_ms: 60,
            flags: TELEMETRY_FLAG_STALLED_50MS,
            pacing_rate_kbps: 1_000,
        });
        assert_eq!(authority.cadence_hz(), 15);

        // Clean path recovers smoothly: 3 clean samples -> 30 Hz, 3 more -> 60 Hz.
        let clean = PathTelemetry {
            srtt_us: 8_000,
            cwnd_bytes: 65_536,
            lost_packets: 9,
            max_datagram_payload: 1_414,
            tx_queue_age_ms: 1,
            flags: 0,
            pacing_rate_kbps: 50_000,
        };
        for _ in 0..3 {
            authority.on_telemetry(clean);
        }
        assert_eq!(authority.cadence_hz(), 30);
        for _ in 0..3 {
            authority.on_telemetry(clean);
        }
        assert_eq!(authority.cadence_hz(), 60);
        assert_eq!(authority.max_datagram_payload(), 1_414);
    }

    #[test]
    fn remote_scene_bridge_1_slot_mailbox_overwrites_stale_ticks_over_split_fds() {
        let (mut ctrl_srv, ctrl_cli) = UnixStream::pair().expect("ctrl pair");
        let (mut data_srv, data_cli) = UnixStream::pair().expect("data pair");
        ctrl_srv
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");

        let woken = Arc::new((StdMutex::new(0usize), Condvar::new()));
        let w_cb = Arc::clone(&woken);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let (m, cv) = &*w_cb;
            *m.lock().expect("wake lock") += 1;
            cv.notify_all();
        });

        let mut bridge = RemoteSceneBridge::from_split_streams(ctrl_cli, data_cli, wake)
            .expect("from_split_streams");
        let mut authority = StateAuthorityRing::new(16);

        // Send tick 1 (keyframe), await AckBaseline, then send ticks 2 and 3 before draining UI!
        let f1 = authority.publish_tick(sample_snapshot(1, 4)).expect("t1");
        write_data_frame(&mut data_srv, &f1).expect("write f1");
        let ack1 = read_scene_ctrl(&mut ctrl_srv).expect("ack1");
        authority.on_control(&ack1);

        let s2 = sample_snapshot(2, 4);
        let f2 = authority.publish_tick(s2).expect("t2");
        write_data_frame(&mut data_srv, &f2).expect("write f2");
        let ack2 = read_scene_ctrl(&mut ctrl_srv).expect("ack2");
        authority.on_control(&ack2);

        let s3 = sample_snapshot(3, 4);
        let f3 = authority.publish_tick(s3.clone()).expect("t3");
        write_data_frame(&mut data_srv, &f3).expect("write f3");
        let ack3 = read_scene_ctrl(&mut ctrl_srv).expect("ack3");
        assert_eq!(
            ack3,
            SceneControlMsg::AckBaseline {
                generation: 1,
                tick: 3
            }
        );

        // Wait deterministically until wake fired >= 3 times, then drain 1-slot mailbox once:
        // must yield tick 3 directly (latest-wins, zero queue buildup)!
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let (m, cv) = &*woken;
            let mut n = m.lock().expect("lock");
            while *n < 3 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for scene wake");
                n = cv.wait_timeout(n, rem).expect("cv").0;
            }
        }
        let latest = bridge.drain_latest().expect("latest snapshot");
        assert_eq!(latest, s3);
        assert!(bridge.drain_latest().is_none(), "1-slot mailbox emptied");
        assert_eq!(bridge.latest_nodes().len(), 4);
    }

    #[test]
    fn rfc1982_tick_and_generation_wraparound_and_tick_zero_never_wedge() {
        let mut authority = StateAuthorityRing::new(16);
        let mut client = RemoteSceneClient::new();

        // Initial keyframe at tick 0 must be accepted cleanly (no `latest_tick > 0` bug).
        let s0 = sample_snapshot(0, 3);
        let f0 = authority.publish_tick(s0.clone()).expect("t0");
        let r0 = client.on_data_frame(&f0).expect("apply t0");
        assert_eq!(r0.snapshot, Some(s0));
        authority.on_control(&r0.control_msg.expect("ack t0"));

        // Duplicate tick 0 keyframe must be dropped as stale now that `has_synced == true`.
        let dup0 = client.on_data_frame(&f0).expect("dup t0");
        assert!(dup0.snapshot.is_none());
        assert_eq!(client.stale_packets_dropped(), 1);

        // Wrap u32 ticks cleanly across u32::MAX -> 0 -> 1 -> 2 using RFC 1982 arithmetic.
        authority.bump_generation(); // gen 2
        let mut wrap_client = RemoteSceneClient::new();
        for tick in [u32::MAX - 2, u32::MAX - 1, u32::MAX, 0, 1, 2] {
            let snap = sample_snapshot(tick, 4);
            let frame = authority.publish_tick(snap.clone()).expect("wrap tick");
            let out = wrap_client.on_data_frame(&frame).expect("apply wrap");
            assert_eq!(
                out.snapshot,
                Some(snap),
                "tick {tick} across u32 wrap failed"
            );
            authority.on_control(&out.control_msg.expect("ack wrap"));
        }
        assert_eq!(wrap_client.latest_tick(), 2);
        assert_eq!(wrap_client.baseline_requests_sent(), 0);

        // Wrap u16 generation across 65534 -> 65535 -> 1 -> 2: packets at gen 1 MUST be accepted as newer!
        let mut gen_wrap_client = RemoteSceneClient::new();
        authority.generation = u16::MAX - 1;
        authority.ring.clear();
        authority.last_acked = None;
        let sg_prev = sample_snapshot(9, 4);
        let fg_prev = authority.publish_tick(sg_prev.clone()).expect("gen 65534");
        let rg_prev = gen_wrap_client
            .on_data_frame(&fg_prev)
            .expect("apply 65534");
        assert_eq!(rg_prev.snapshot, Some(sg_prev));
        assert_eq!(gen_wrap_client.generation(), u16::MAX - 1);
        authority.on_control(&rg_prev.control_msg.expect("ack 65534"));

        assert_eq!(authority.bump_generation(), u16::MAX);
        let sg_max = sample_snapshot(10, 4);
        let fg_max = authority.publish_tick(sg_max.clone()).expect("gen 65535");
        let rg_max = gen_wrap_client.on_data_frame(&fg_max).expect("apply 65535");
        assert_eq!(rg_max.snapshot, Some(sg_max));
        assert_eq!(gen_wrap_client.generation(), u16::MAX);
        authority.on_control(&rg_max.control_msg.expect("ack 65535"));

        let wrapped_gen = authority.bump_generation();
        assert_eq!(wrapped_gen, 1);
        let sg_wrapped = sample_snapshot(1, 4);
        let fg_wrapped = authority.publish_tick(sg_wrapped.clone()).expect("gen 1");
        let rg_wrapped = gen_wrap_client
            .on_data_frame(&fg_wrapped)
            .expect("apply gen 1");
        assert_eq!(rg_wrapped.snapshot, Some(sg_wrapped));
        assert_eq!(gen_wrap_client.generation(), 1);
        authority.on_control(&rg_wrapped.control_msg.expect("ack gen 1"));

        // Delta on wrapped generation 1 works cleanly; old gen 65535 packet is dropped as stale.
        let fg_wrapped_delta = authority
            .publish_tick(sample_snapshot(2, 4))
            .expect("gen 1 delta");
        assert!(matches!(fg_wrapped_delta, DataFrame::Datagram(_)));
        assert!(gen_wrap_client
            .on_data_frame(&fg_wrapped_delta)
            .expect("apply gen 1 delta")
            .snapshot
            .is_some());
        assert!(gen_wrap_client
            .on_data_frame(&fg_max)
            .expect("stale gen 65535")
            .snapshot
            .is_none());
    }

    #[test]
    fn lz4_decompress_rejects_oom_bomb_corrupt_offsets_and_truncations() {
        // Hard-capped OOM bomb (> MAX_STATE_PAYLOAD_BYTES) must fail immediately without OOM.
        assert!(lz4_decompress_block(&[0x10, b'a'], MAX_STATE_PAYLOAD_BYTES + 1).is_err());
        assert!(lz4_decompress_block(&[0x10, b'a'], usize::MAX).is_err());
        // Zero match offset.
        assert!(lz4_decompress_block(&[0x40, b'a', b'b', b'c', b'd', 0, 0], 8).is_err());
        // Out-of-bounds match offset (> output len).
        assert!(lz4_decompress_block(&[0x40, b'a', b'b', b'c', b'd', 10, 0], 8).is_err());
        // Truncated literal extension length.
        assert!(lz4_decompress_block(&[0xF0, 255], 300).is_err());
        // Truncated match extension length.
        assert!(lz4_decompress_block(&[0x4F, b'a', b'b', b'c', b'd', 1, 0, 255], 300).is_err());
        // Output overflow beyond expected_len.
        assert!(lz4_decompress_block(&[0x40, b'a', b'b', b'c', b'd', 1, 0], 5).is_err());
        // Exact decompression bomb trying to expand 1 byte into > expected_len.
        assert!(lz4_decompress_block(&[0x1F, b'x', 1, 0, 255, 255, 0], 100).is_err());
    }

    #[test]
    fn cadence_initializes_loss_baseline_on_first_sample_and_resets_streak_in_neutral_band() {
        let mut cadence = CadenceController::new();
        // First sample with pre-existing cumulative QUIC losses (lost_packets = 120) and healthy
        // RTT/flags MUST stay at 60 Hz instead of falsely stepping 60 -> 30!
        let first = PathTelemetry {
            srtt_us: 12_000,
            cwnd_bytes: 65_536,
            lost_packets: 120,
            max_datagram_payload: 1_200,
            tx_queue_age_ms: 2,
            flags: 0,
            pacing_rate_kbps: 20_000,
        };
        assert_eq!(cadence.on_telemetry(first), 60);

        // Step down to 30 Hz on real congestion.
        assert_eq!(
            cadence.on_telemetry(PathTelemetry {
                srtt_us: 95_000,
                flags: TELEMETRY_FLAG_CONGESTED,
                ..first
            }),
            30
        );

        // Two healthy samples followed by a neutral-band sample (srtt_us = 55_000) MUST reset
        // `healthy_streak`, so the next single healthy sample stays at 30 Hz (needs 3 in a row).
        assert_eq!(cadence.on_telemetry(first), 30);
        assert_eq!(cadence.on_telemetry(first), 30);
        assert_eq!(
            cadence.on_telemetry(PathTelemetry {
                srtt_us: 55_000,
                ..first
            }),
            30
        );
        assert_eq!(cadence.on_telemetry(first), 30);
        assert_eq!(cadence.on_telemetry(first), 30);
        assert_eq!(cadence.on_telemetry(first), 60);
    }

    #[test]
    fn remote_scene_background_dial_and_drop_never_block_ui_thread() {
        let t0 = Instant::now();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let bridge = RemoteSceneBridge::connect_split_background(Arc::new(|| {}), move || {
            let _ = gate_rx.recv_timeout(Duration::from_secs(2));
            Err("simulated refusal".to_owned())
        })
        .expect("spawn bg scene");
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "connect_split_background must return immediately"
        );
        let _ = gate_tx.send(());
        let drop_t0 = Instant::now();
        drop(bridge);
        assert!(drop_t0.elapsed() < Duration::from_millis(500));
    }
}
