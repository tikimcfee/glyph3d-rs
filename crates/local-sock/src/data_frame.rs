//! Binary framing codec for `<bus_dir>/data.sock` split `data_fd` channels (`PLAN.md §4.1`).
//!
//! Every frame on `data_fd` uses a 5-byte little-endian header:
//! `[op: u8][len: u32 LE][payload: len bytes]`
//!
//! Supported operations:
//! - `0x01` ([`OP_DATAGRAM`]): RFC 9221 unreliable datagram payload.
//! - `0x02` ([`OP_STREAM_NEW`]): open a fresh `latest_wins` uni-stream (resetting any prior one).
//! - `0x03` ([`OP_STREAM_APPEND`]): append bytes to the active `latest_wins` uni-stream.
//! - `0x04` ([`OP_STREAM_RESET`]): reset / stop-sending a stale stream (`[stream_id: u32 LE][error_code: u32 LE]`).
//! - `0x05` ([`OP_PATH_TELEMETRY`]): piggybacked 24-byte [`PathTelemetry`] snapshot (zero polling timers).
//!
//! [`DataFrameOutbox`] implements the `I10` partial-write contract for non-blocking `SOCK_STREAM`
//! socketpairs: at most 1 in-progress frame (never truncated or interrupted mid-write) + 1 newest
//! evictable pending frame, plus a separate queued reset slot emitted strictly after any
//! in-progress frame finishes.

use std::fmt;
use std::io::{self, Read, Write};

/// `data_fd` header length: `[op: u8][len: u32 LE]`.
pub const DATA_FRAME_HEADER_LEN: usize = 5;

/// Hard cap on a single `data_fd` payload (`4 MiB`, accommodating `<= 2 MiB` video AUs + headers).
pub const MAX_DATA_FRAME_PAYLOAD: usize = 4 * 1024 * 1024;

/// Fixed wire size of [`PathTelemetry`] (`0x05 PATH_TELEMETRY`).
pub const PATH_TELEMETRY_WIRE_LEN: usize = 24;

/// Fixed wire size of [`DataFrame::StreamReset`] (`[stream_id: u32 LE][error_code: u32 LE]`).
pub const STREAM_RESET_WIRE_LEN: usize = 8;

/// `data_fd` opcode: RFC 9221 datagram payload.
pub const OP_DATAGRAM: u8 = 0x01;
/// `data_fd` opcode: start a new `latest_wins` uni-stream (cancels prior stale uni-stream).
pub const OP_STREAM_NEW: u8 = 0x02;
/// `data_fd` opcode: append access-unit/chunk bytes to the active uni-stream.
pub const OP_STREAM_APPEND: u8 = 0x03;
/// `data_fd` opcode: cancel/stop-sending a stale stream (`[stream_id: u32 LE][error_code: u32 LE]`).
pub const OP_STREAM_RESET: u8 = 0x04;
/// `data_fd` opcode: piggybacked 24-byte path telemetry snapshot.
pub const OP_PATH_TELEMETRY: u8 = 0x05;

/// [`PathTelemetry::flags`] bit 0: TX queue age exceeded 50 ms (proactive GOP shed trigger).
pub const TELEMETRY_FLAG_STALLED_50MS: u32 = 1 << 0;
/// [`PathTelemetry::flags`] bit 1: congestion / packet loss elevated (cadence/bitrate back-off).
pub const TELEMETRY_FLAG_CONGESTED: u32 = 1 << 1;
/// [`PathTelemetry::flags`] bit 2: path MTU (`max_datagram_payload`) changed since last notice.
pub const TELEMETRY_FLAG_MTU_CHANGED: u32 = 1 << 2;

/// Typed `data_fd` operation tag (`0x01..=0x05`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DataFrameOp {
    Datagram = OP_DATAGRAM,
    StreamNew = OP_STREAM_NEW,
    StreamAppend = OP_STREAM_APPEND,
    StreamReset = OP_STREAM_RESET,
    PathTelemetry = OP_PATH_TELEMETRY,
}

impl DataFrameOp {
    /// Parse a wire opcode byte.
    #[must_use]
    pub const fn from_u8(op: u8) -> Option<Self> {
        match op {
            OP_DATAGRAM => Some(Self::Datagram),
            OP_STREAM_NEW => Some(Self::StreamNew),
            OP_STREAM_APPEND => Some(Self::StreamAppend),
            OP_STREAM_RESET => Some(Self::StreamReset),
            OP_PATH_TELEMETRY => Some(Self::PathTelemetry),
            _ => None,
        }
    }

    /// Raw wire opcode byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Piggybacked 24-byte little-endian path telemetry (`0x05 PATH_TELEMETRY`, `PLAN.md §4.1`).
///
/// Layout (24 bytes LE):
/// - `0..4`: `srtt_us: u32` — smoothed RTT in microseconds.
/// - `4..8`: `cwnd_bytes: u32` — active congestion window in bytes.
/// - `8..12`: `lost_packets: u32` — cumulative/window lost packet count.
/// - `12..14`: `max_datagram_payload: u16` — usable datagram payload (`max_datagram_size - 2`).
/// - `14..16`: `tx_queue_age_ms: u16` — `busd`-derived TX queue age in milliseconds (`M5`).
/// - `16..20`: `flags: u32` — [`TELEMETRY_FLAG_STALLED_50MS`] / [`TELEMETRY_FLAG_CONGESTED`] /
///   [`TELEMETRY_FLAG_MTU_CHANGED`].
/// - `20..24`: `pacing_rate_kbps: u32` — estimated bottleneck/pacing rate in kbps (`0` if unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathTelemetry {
    pub srtt_us: u32,
    pub cwnd_bytes: u32,
    pub lost_packets: u32,
    pub max_datagram_payload: u16,
    pub tx_queue_age_ms: u16,
    pub flags: u32,
    pub pacing_rate_kbps: u32,
}

impl PathTelemetry {
    /// Fixed wire size in bytes (`24`).
    pub const WIRE_LEN: usize = PATH_TELEMETRY_WIRE_LEN;

    /// Encode into the exact 24-byte little-endian wire representation.
    #[must_use]
    pub fn to_bytes(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&self.srtt_us.to_le_bytes());
        out[4..8].copy_from_slice(&self.cwnd_bytes.to_le_bytes());
        out[8..12].copy_from_slice(&self.lost_packets.to_le_bytes());
        out[12..14].copy_from_slice(&self.max_datagram_payload.to_le_bytes());
        out[14..16].copy_from_slice(&self.tx_queue_age_ms.to_le_bytes());
        out[16..20].copy_from_slice(&self.flags.to_le_bytes());
        out[20..24].copy_from_slice(&self.pacing_rate_kbps.to_le_bytes());
        out
    }

    /// Decode from an exact 24-byte little-endian slice.
    ///
    /// # Errors
    /// Returns [`DataFrameError::BadTelemetryLen`] if `bytes.len() != 24`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DataFrameError> {
        if bytes.len() != Self::WIRE_LEN {
            return Err(DataFrameError::BadTelemetryLen(bytes.len()));
        }
        Ok(Self {
            srtt_us: u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes")),
            cwnd_bytes: u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")),
            lost_packets: u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")),
            max_datagram_payload: u16::from_le_bytes(bytes[12..14].try_into().expect("2 bytes")),
            tx_queue_age_ms: u16::from_le_bytes(bytes[14..16].try_into().expect("2 bytes")),
            flags: u32::from_le_bytes(bytes[16..20].try_into().expect("4 bytes")),
            pacing_rate_kbps: u32::from_le_bytes(bytes[20..24].try_into().expect("4 bytes")),
        })
    }

    /// True when the path signaled a `>= 50 ms` TX stall (`STALLED_50MS`).
    #[must_use]
    pub const fn is_stalled_50ms(self) -> bool {
        (self.flags & TELEMETRY_FLAG_STALLED_50MS) != 0 || self.tx_queue_age_ms >= 50
    }

    /// True when the path signaled active congestion.
    #[must_use]
    pub const fn is_congested(self) -> bool {
        (self.flags & TELEMETRY_FLAG_CONGESTED) != 0
    }
}

/// Decoded `data_fd` frame (`0x01..=0x05`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataFrame {
    /// `0x01`: unreliable RFC 9221 datagram payload.
    Datagram(Vec<u8>),
    /// `0x02`: open a new `latest_wins` uni-stream (payload starts the stream).
    StreamNew(Vec<u8>),
    /// `0x03`: append payload bytes to the active `latest_wins` uni-stream.
    StreamAppend(Vec<u8>),
    /// `0x04`: reset/stop-sending a stale stream (`stream_id = 0` means current/any stale stream).
    StreamReset { stream_id: u32, error_code: u32 },
    /// `0x05`: piggybacked 24-byte path telemetry snapshot.
    PathTelemetry(PathTelemetry),
}

impl DataFrame {
    /// Operation code of this frame.
    #[must_use]
    pub const fn op(&self) -> DataFrameOp {
        match self {
            Self::Datagram(_) => DataFrameOp::Datagram,
            Self::StreamNew(_) => DataFrameOp::StreamNew,
            Self::StreamAppend(_) => DataFrameOp::StreamAppend,
            Self::StreamReset { .. } => DataFrameOp::StreamReset,
            Self::PathTelemetry(_) => DataFrameOp::PathTelemetry,
        }
    }

    /// Payload length in bytes (excluding the 5-byte `[op: u8][len: u32 LE]` frame header).
    #[must_use]
    pub fn payload_len(&self) -> usize {
        match self {
            Self::Datagram(p) | Self::StreamNew(p) | Self::StreamAppend(p) => p.len(),
            Self::StreamReset { .. } => STREAM_RESET_WIRE_LEN,
            Self::PathTelemetry(_) => PATH_TELEMETRY_WIRE_LEN,
        }
    }

    /// Encode this frame into its complete `[op: u8][len: u32 LE][payload]` wire bytes.
    ///
    /// # Errors
    /// Returns [`DataFrameError::PayloadTooLarge`] if payload length exceeds
    /// [`MAX_DATA_FRAME_PAYLOAD`].
    pub fn encode_wire(&self) -> Result<Vec<u8>, DataFrameError> {
        let len = self.payload_len();
        if len > MAX_DATA_FRAME_PAYLOAD {
            return Err(DataFrameError::PayloadTooLarge(len));
        }
        let mut out = Vec::with_capacity(DATA_FRAME_HEADER_LEN + len);
        out.push(self.op().as_u8());
        out.extend_from_slice(&(len as u32).to_le_bytes());
        match self {
            Self::Datagram(p) | Self::StreamNew(p) | Self::StreamAppend(p) => {
                out.extend_from_slice(p);
            }
            Self::StreamReset {
                stream_id,
                error_code,
            } => {
                out.extend_from_slice(&stream_id.to_le_bytes());
                out.extend_from_slice(&error_code.to_le_bytes());
            }
            Self::PathTelemetry(t) => {
                out.extend_from_slice(&t.to_bytes());
            }
        }
        Ok(out)
    }

    /// Decode a frame from its opcode byte and payload slice.
    ///
    /// # Errors
    /// Returns [`DataFrameError`] if `op` is unknown, `payload.len() > MAX_DATA_FRAME_PAYLOAD`,
    /// or a fixed-size control payload has an invalid length.
    pub fn decode_payload(op: u8, payload: &[u8]) -> Result<Self, DataFrameError> {
        if payload.len() > MAX_DATA_FRAME_PAYLOAD {
            return Err(DataFrameError::PayloadTooLarge(payload.len()));
        }
        let Some(kind) = DataFrameOp::from_u8(op) else {
            return Err(DataFrameError::UnknownOp(op));
        };
        match kind {
            DataFrameOp::Datagram => Ok(Self::Datagram(payload.to_vec())),
            DataFrameOp::StreamNew => Ok(Self::StreamNew(payload.to_vec())),
            DataFrameOp::StreamAppend => Ok(Self::StreamAppend(payload.to_vec())),
            DataFrameOp::StreamReset => match payload.len() {
                STREAM_RESET_WIRE_LEN => Ok(Self::StreamReset {
                    stream_id: u32::from_le_bytes(payload[0..4].try_into().expect("4 bytes")),
                    error_code: u32::from_le_bytes(payload[4..8].try_into().expect("4 bytes")),
                }),
                4 => Ok(Self::StreamReset {
                    stream_id: 0,
                    error_code: u32::from_le_bytes(payload[0..4].try_into().expect("4 bytes")),
                }),
                other => Err(DataFrameError::BadResetLen(other)),
            },
            DataFrameOp::PathTelemetry => {
                PathTelemetry::from_bytes(payload).map(Self::PathTelemetry)
            }
        }
    }
}

/// Errors produced when encoding or decoding `data_fd` frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataFrameError {
    UnknownOp(u8),
    PayloadTooLarge(usize),
    BadResetLen(usize),
    BadTelemetryLen(usize),
}

impl fmt::Display for DataFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOp(op) => write!(f, "unknown data_fd opcode 0x{op:02x}"),
            Self::PayloadTooLarge(n) => write!(
                f,
                "data_fd payload {n} bytes exceeds max {MAX_DATA_FRAME_PAYLOAD}"
            ),
            Self::BadResetLen(n) => {
                write!(f, "STREAM_RESET payload is {n} bytes (expected 4 or 8)")
            }
            Self::BadTelemetryLen(n) => write!(
                f,
                "PATH_TELEMETRY payload is {n} bytes (expected {PATH_TELEMETRY_WIRE_LEN})"
            ),
        }
    }
}

impl std::error::Error for DataFrameError {}

/// Write one [`DataFrame`] completely to `writer`.
///
/// # Errors
/// Returns [`io::ErrorKind::InvalidInput`] for oversize frames or propagates any write error.
pub fn write_data_frame<W: Write>(writer: &mut W, frame: &DataFrame) -> io::Result<()> {
    let wire = frame
        .encode_wire()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    writer.write_all(&wire)
}

/// Read one [`DataFrame`] from `reader`.
///
/// # Errors
/// Returns [`io::ErrorKind::UnexpectedEof`] on clean/partial EOF, [`io::ErrorKind::InvalidData`]
/// on corrupt opcodes or lengths, or propagates any I/O error.
pub fn read_data_frame<R: Read>(reader: &mut R) -> io::Result<DataFrame> {
    let mut hdr = [0u8; DATA_FRAME_HEADER_LEN];
    read_exact_eintr(reader, &mut hdr)?;
    let op = hdr[0];
    let len = u32::from_le_bytes(hdr[1..5].try_into().expect("4 bytes")) as usize;
    if len > MAX_DATA_FRAME_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            DataFrameError::PayloadTooLarge(len),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        read_exact_eintr(reader, &mut payload)?;
    }
    DataFrame::decode_payload(op, &payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn read_exact_eintr<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "data_fd closed before frame completed",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Non-blocking `I10` partial-write outbox for `data_fd` (`SOCK_STREAM` socketpair).
///
/// Invariants:
/// 1. At most **1 in-progress frame** (`active`) is currently mid-write (`offset > 0`): once its
///    first byte has entered the kernel socket buffer, it is NEVER truncated or interrupted. If
///    `offset == 0` (0 bytes written yet), a superseding `StreamReset` or `StreamNew` evicts it
///    immediately instead of flushing up to 2 MiB of cancelled data.
/// 2. `0x04 STREAM_RESET` (`pending_reset`) emits strictly after any in-progress frame (`offset > 0`)
///    and BEFORE any new GOP `StreamNew`.
/// 3. `0x05 PATH_TELEMETRY` (`pending_telemetry`) has its own 1-slot coalescing slot so telemetry
///    NEVER overwrites or gets overwritten by video/state frames.
/// 4. `0x02 STREAM_NEW` (`pending_stream_new`) is kept separate from `pending_tail` (`StreamAppend`
///    / `Datagram`) so a P-frame `StreamAppend` for GOP `N+1` NEVER overwrites the unstarted
///    `StreamNew(GOP N+1)` header/IDR and corrupts the previous GOP!
#[derive(Debug, Default)]
pub struct DataFrameOutbox {
    active: Option<(DataFrameOp, Vec<u8>, usize)>,
    pending_reset: Option<Vec<u8>>,
    pending_telemetry: Option<Vec<u8>>,
    pending_stream_new: Option<Vec<u8>>,
    pending_tail: Option<Vec<u8>>,
    evicted_count: u64,
}

impl DataFrameOutbox {
    /// Create an empty `I10` partial-write outbox.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active: None,
            pending_reset: None,
            pending_telemetry: None,
            pending_stream_new: None,
            pending_tail: None,
            evicted_count: 0,
        }
    }

    /// Number of unstarted pending frames replaced or cancelled before writing began.
    #[must_use]
    pub const fn evicted_count(&self) -> u64 {
        self.evicted_count
    }

    /// Whether any bytes remain to flush.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.active.is_some()
            || self.pending_reset.is_some()
            || self.pending_telemetry.is_some()
            || self.pending_stream_new.is_some()
            || self.pending_tail.is_some()
    }

    fn evict_unstarted_active_if<F: FnOnce(DataFrameOp) -> bool>(&mut self, pred: F) {
        if let Some((op, _, offset)) = &self.active {
            if *offset == 0 && pred(*op) {
                self.active = None;
                self.evicted_count += 1;
            }
        }
    }

    /// Enqueue a `data_fd` frame while preserving GOP boundaries and `I10` partial-write safety.
    ///
    /// # Errors
    /// Propagates [`DataFrameError`] if `frame` cannot be wire-encoded.
    pub fn push(&mut self, frame: &DataFrame) -> Result<(), DataFrameError> {
        let op = frame.op();
        let wire = frame.encode_wire()?;
        match frame {
            DataFrame::PathTelemetry(_) => {
                // Dedicated coalescing slot: never evicts video/state frames.
                self.pending_telemetry = Some(wire);
            }
            DataFrame::StreamReset { .. } => {
                // Evict any unstarted (`offset == 0`) non-telemetry active frame + all queued data.
                self.evict_unstarted_active_if(|a| a != DataFrameOp::PathTelemetry);
                if self.pending_stream_new.take().is_some() {
                    self.evicted_count += 1;
                }
                if self.pending_tail.take().is_some() {
                    self.evicted_count += 1;
                }
                self.pending_reset = Some(wire);
            }
            DataFrame::StreamNew(_) => {
                // New GOP/keyframe supersedes any unstarted prior data frame, but never drops an
                // active in-progress frame (`offset > 0`) or a pending `StreamReset`.
                self.evict_unstarted_active_if(|a| {
                    matches!(
                        a,
                        DataFrameOp::StreamNew | DataFrameOp::StreamAppend | DataFrameOp::Datagram
                    )
                });
                if self.pending_stream_new.take().is_some() {
                    self.evicted_count += 1;
                }
                if self.pending_tail.take().is_some() {
                    self.evicted_count += 1;
                }
                self.pending_stream_new = Some(wire);
            }
            DataFrame::StreamAppend(_) => {
                // Never overwrite `pending_stream_new`! Only replace an unstarted tail frame.
                if self.pending_tail.replace(wire).is_some() {
                    self.evicted_count += 1;
                }
            }
            DataFrame::Datagram(_) => {
                self.evict_unstarted_active_if(|a| a == DataFrameOp::Datagram);
                if self.pending_tail.replace(wire).is_some() {
                    self.evicted_count += 1;
                }
            }
        }
        // Promote immediately into `active` only when idle so `flush` has direct work ready.
        let _ = op;
        Ok(())
    }

    fn promote_next(&mut self) -> bool {
        if self.active.is_some() {
            return true;
        }
        if let Some(reset) = self.pending_reset.take() {
            self.active = Some((DataFrameOp::StreamReset, reset, 0));
        } else if let Some(tel) = self.pending_telemetry.take() {
            self.active = Some((DataFrameOp::PathTelemetry, tel, 0));
        } else if let Some(snew) = self.pending_stream_new.take() {
            self.active = Some((DataFrameOp::StreamNew, snew, 0));
        } else if let Some(tail) = self.pending_tail.take() {
            let tail_op = DataFrameOp::from_u8(tail[0]).unwrap_or(DataFrameOp::StreamAppend);
            self.active = Some((tail_op, tail, 0));
        } else {
            return false;
        }
        true
    }

    /// Flush as many bytes as `writer` accepts without blocking. Returns `Ok(true)` when the
    /// outbox is completely drained, or `Ok(false)` on [`io::ErrorKind::WouldBlock`].
    ///
    /// # Errors
    /// Propagates non-`WouldBlock` / non-`Interrupted` write errors.
    pub fn flush<W: Write>(&mut self, writer: &mut W) -> io::Result<bool> {
        loop {
            if !self.promote_next() {
                return Ok(true);
            }
            let Some((_, bytes, offset)) = self.active.as_mut() else {
                unreachable!("active populated above");
            };
            while *offset < bytes.len() {
                match writer.write(&bytes[*offset..]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "data_fd write returned 0 bytes",
                        ));
                    }
                    Ok(n) => *offset += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(e) => return Err(e),
                }
            }
            self.active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn data_fd_all_five_ops_roundtrip_and_telemetry_is_exact_24_bytes() {
        let telemetry = PathTelemetry {
            srtt_us: 9_400,
            cwnd_bytes: 65_536,
            lost_packets: 3,
            max_datagram_payload: 1_414,
            tx_queue_age_ms: 55,
            flags: TELEMETRY_FLAG_STALLED_50MS | TELEMETRY_FLAG_MTU_CHANGED,
            pacing_rate_kbps: 24_000,
        };
        assert_eq!(telemetry.to_bytes().len(), 24);
        assert!(telemetry.is_stalled_50ms());
        assert!(!telemetry.is_congested());

        let frames = vec![
            DataFrame::Datagram(vec![1, 2, 3, 4]),
            DataFrame::StreamNew(vec![0xAA; 32]),
            DataFrame::StreamAppend(vec![0xBB; 17]),
            DataFrame::StreamReset {
                stream_id: 14,
                error_code: 0x0001,
            },
            DataFrame::PathTelemetry(telemetry),
        ];

        let mut wire = Vec::new();
        for f in &frames {
            write_data_frame(&mut wire, f).expect("write frame");
        }

        let mut cursor = Cursor::new(wire);
        let mut decoded = Vec::new();
        for _ in 0..frames.len() {
            decoded.push(read_data_frame(&mut cursor).expect("read frame"));
        }
        assert_eq!(decoded, frames);
        assert_eq!(cursor.position() as usize, cursor.into_inner().len());
    }

    #[test]
    fn rejects_unknown_op_bad_telemetry_len_and_oversize_payload() {
        assert_eq!(
            DataFrame::decode_payload(0x99, &[]),
            Err(DataFrameError::UnknownOp(0x99))
        );
        assert_eq!(
            DataFrame::decode_payload(OP_PATH_TELEMETRY, &[0u8; 23]),
            Err(DataFrameError::BadTelemetryLen(23))
        );
        assert_eq!(
            DataFrame::decode_payload(OP_STREAM_RESET, &[0u8; 3]),
            Err(DataFrameError::BadResetLen(3))
        );
        // 4-byte legacy STREAM_RESET decodes cleanly with stream_id = 0.
        assert_eq!(
            DataFrame::decode_payload(OP_STREAM_RESET, &42u32.to_le_bytes()),
            Ok(DataFrame::StreamReset {
                stream_id: 0,
                error_code: 42,
            })
        );

        let mut bad_hdr = [0u8; 5];
        bad_hdr[0] = OP_STREAM_NEW;
        bad_hdr[1..5].copy_from_slice(&((MAX_DATA_FRAME_PAYLOAD as u32) + 1).to_le_bytes());
        let mut cursor = Cursor::new(bad_hdr);
        let err = read_data_frame(&mut cursor).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// Writer that accepts at most `budget` bytes per flush, then returns `WouldBlock`.
    struct BudgetWriter {
        budget: usize,
        out: Vec<u8>,
    }

    impl Write for BudgetWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.budget == 0 {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = buf.len().min(self.budget);
            self.budget -= n;
            self.out.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn outbox_preserves_in_progress_frame_evicts_unstarted_and_orders_reset_after_active() {
        let mut outbox = DataFrameOutbox::new();
        let f1 = DataFrame::StreamNew(vec![0x11; 20]);
        let f2 = DataFrame::StreamAppend(vec![0x22; 12]);
        let f3 = DataFrame::StreamAppend(vec![0x33; 12]);
        let rst = DataFrame::StreamReset {
            stream_id: 14,
            error_code: 7,
        };
        let f4 = DataFrame::StreamNew(vec![0x44; 16]);

        outbox.push(&f1).expect("push f1");
        let mut sink = BudgetWriter {
            budget: 7, // partial write into f1 (25 bytes total)
            out: Vec::new(),
        };
        assert!(!outbox.flush(&mut sink).expect("partial flush"));
        assert_eq!(sink.out.len(), 7);

        // Push f2, then f3 (f2 is evicted because it never started writing; f1 stays intact).
        outbox.push(&f2).expect("push f2");
        outbox.push(&f3).expect("push f3");
        assert_eq!(outbox.evicted_count(), 1);

        // Push STREAM_RESET (evicts unstarted f3, queues strictly AFTER in-progress f1!), then f4.
        outbox.push(&rst).expect("push rst");
        assert_eq!(outbox.evicted_count(), 2);
        outbox.push(&f4).expect("push f4");

        // Drain completely and verify exact frame sequence: [f1, rst, f4] with ZERO mid-frame corruption!
        sink.budget = usize::MAX;
        assert!(outbox.flush(&mut sink).expect("drain flush"));
        assert!(!outbox.has_pending());

        let mut cursor = Cursor::new(sink.out);
        assert_eq!(read_data_frame(&mut cursor).expect("f1"), f1);
        assert_eq!(read_data_frame(&mut cursor).expect("rst"), rst);
        assert_eq!(read_data_frame(&mut cursor).expect("f4"), f4);
        assert_eq!(cursor.position() as usize, cursor.into_inner().len());
    }

    #[test]
    fn outbox_preserves_stream_new_before_append_telemetry_and_evicts_unstarted_active() {
        // 1. StreamAppend & PathTelemetry must NEVER overwrite an unstarted StreamNew(GOP 15)!
        let mut outbox = DataFrameOutbox::new();
        let g14 = DataFrame::StreamNew(vec![0x14; 20]);
        let g15_new = DataFrame::StreamNew(vec![0x15; 16]);
        let g15_p1 = DataFrame::StreamAppend(vec![0x51; 10]);
        let tel = DataFrame::PathTelemetry(PathTelemetry {
            srtt_us: 8_000,
            cwnd_bytes: 32_768,
            lost_packets: 1,
            max_datagram_payload: 1_414,
            tx_queue_age_ms: 5,
            flags: 0,
            pacing_rate_kbps: 20_000,
        });

        outbox.push(&g14).expect("g14");
        let mut sink = BudgetWriter {
            budget: 5, // partially write g14
            out: Vec::new(),
        };
        assert!(!outbox.flush(&mut sink).expect("partial"));
        outbox.push(&g15_new).expect("g15_new");
        outbox.push(&g15_p1).expect("g15_p1");
        outbox.push(&tel).expect("tel");

        sink.budget = usize::MAX;
        assert!(outbox.flush(&mut sink).expect("drain"));
        let mut cursor = Cursor::new(sink.out);
        assert_eq!(read_data_frame(&mut cursor).expect("g14"), g14);
        assert_eq!(read_data_frame(&mut cursor).expect("tel"), tel);
        assert_eq!(read_data_frame(&mut cursor).expect("g15_new"), g15_new);
        assert_eq!(read_data_frame(&mut cursor).expect("g15_p1"), g15_p1);
        assert_eq!(cursor.position() as usize, cursor.into_inner().len());

        // 2. When 0 bytes of a huge queued frame have been written (`offset == 0`), StreamReset
        //    must evict it immediately instead of flushing the cancelled frame!
        let mut outbox2 = DataFrameOutbox::new();
        let huge_cancelled = DataFrame::StreamNew(vec![0xAA; 1024]);
        let rst = DataFrame::StreamReset {
            stream_id: 99,
            error_code: 1,
        };
        outbox2.push(&huge_cancelled).expect("push huge");
        let mut blocked = BudgetWriter {
            budget: 0, // 0 bytes written -> WouldBlock with offset == 0!
            out: Vec::new(),
        };
        assert!(!outbox2.flush(&mut blocked).expect("blocked"));
        outbox2.push(&rst).expect("push reset");
        assert_eq!(outbox2.evicted_count(), 1);

        blocked.budget = usize::MAX;
        assert!(outbox2.flush(&mut blocked).expect("flush reset only"));
        let mut c2 = Cursor::new(blocked.out);
        assert_eq!(read_data_frame(&mut c2).expect("only reset"), rst);
        assert_eq!(c2.position() as usize, c2.into_inner().len());
    }
}
