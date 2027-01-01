//! Shared control sideband wire protocol and ABI-safe `AF_VSOCK` primitives for `glyph-appboxd`
//! and its guest daemons (`glyph-guest-linuxd`, future macOS guest daemon).
//!
//! Wire format on `AF_VSOCK :5000`:
//! ```text
//! [len: u32 LE][kind: u8 = 0x01][UTF-8 JSON payload...]
//! ```
//! where `len = 1 + payload.len()`.
//!
//! Control connections use inverted ownership: the guest listens on [`CONTROL_VSOCK_PORT`] and the
//! host dials on boot, after snapshot restore, or after daemon reconnect. Every new host accept
//! starts a clean epoch with [`CtlMessage::EpochHello`] -> [`CtlMessage::GuestReady`] without
//! keepalive timers.

pub mod messages;
pub mod vsock;

use std::fmt;
use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

pub use messages::CtlMessage;
pub use vsock::{
    LinuxSockAddrVm, MacOsSockAddrVm, AF_VSOCK, VMADDR_CID_ANY, VMADDR_CID_HOST,
    VMADDR_CID_HYPERVISOR, VMADDR_CID_RESERVED, VMADDR_PORT_ANY,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use vsock::{SockAddrVm, VsockListener, VsockStream};

/// Guest-listens control sideband `AF_VSOCK` port (`EpochHello`, `MountOverlay`, `Exec`, etc.).
pub const CONTROL_VSOCK_PORT: u32 = 5000;

/// Host-listens per-toplevel `glyph-port::remote` v2 stream `AF_VSOCK` port.
pub const REMOTE_STREAM_VSOCK_PORT: u32 = 5001;

/// Wire packet kind byte for UTF-8 JSON control messages.
pub const WIRE_KIND_JSON: u8 = 0x01;

/// Maximum encoded control packet length (`len` field, including the 1-byte kind tag): 256 KiB.
pub const MAX_CTL_PACKET_BYTES: usize = 256 * 1024;

/// Errors produced by control sideband framing, JSON encoding/decoding, or `AF_VSOCK` I/O.
#[derive(Debug)]
pub enum CtlError {
    /// Underlying I/O error on the transport or entropy source.
    Io(io::Error),
    /// Frame violated wire bounds, kind tag, or framing invariants.
    Protocol(String),
    /// JSON serialization or deserialization failure.
    Json(serde_json::Error),
}

impl fmt::Display for CtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "appbox-ctl I/O error: {e}"),
            Self::Protocol(msg) => write!(f, "appbox-ctl protocol error: {msg}"),
            Self::Json(e) => write!(f, "appbox-ctl JSON error: {e}"),
        }
    }
}

impl std::error::Error for CtlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for CtlError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for CtlError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Encode one [`CtlMessage`] into a framed `[len: u32 LE][0x01][JSON]` byte vector.
pub fn encode_frame(msg: &CtlMessage) -> Result<Vec<u8>, CtlError> {
    let json = serde_json::to_vec(msg)?;
    let wire_len = 1usize
        .checked_add(json.len())
        .ok_or_else(|| CtlError::Protocol("control packet length overflow".to_owned()))?;
    if wire_len > MAX_CTL_PACKET_BYTES {
        return Err(CtlError::Protocol(format!(
            "control packet size {wire_len} exceeds limit {MAX_CTL_PACKET_BYTES}"
        )));
    }
    let len_u32 = u32::try_from(wire_len)
        .map_err(|_| CtlError::Protocol("control packet length exceeds u32".to_owned()))?;
    let mut out = Vec::with_capacity(4 + wire_len);
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.push(WIRE_KIND_JSON);
    out.extend_from_slice(&json);
    Ok(out)
}

/// Decode one complete framed `[len: u32 LE][0x01][JSON]` byte slice into a [`CtlMessage`].
///
/// Rejects truncated buffers, trailing garbage bytes, empty payloads, oversized lengths, and
/// unknown kind tags.
pub fn decode_frame(frame: &[u8]) -> Result<CtlMessage, CtlError> {
    if frame.len() < 5 {
        return Err(CtlError::Protocol(format!(
            "truncated control frame ({} bytes < 5)",
            frame.len()
        )));
    }
    let wire_len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    validate_wire_len(wire_len)?;
    let expected_total = 4usize
        .checked_add(wire_len)
        .ok_or_else(|| CtlError::Protocol("control packet total length overflow".to_owned()))?;
    if frame.len() != expected_total {
        return Err(CtlError::Protocol(format!(
            "control frame size mismatch (got {} bytes, header declares {expected_total})",
            frame.len()
        )));
    }
    decode_body(frame[4], &frame[5..])
}

/// Write one length-prefixed [`CtlMessage`] to `w` and flush.
pub fn write_message<W: Write>(w: &mut W, msg: &CtlMessage) -> Result<(), CtlError> {
    let frame = encode_frame(msg)?;
    w.write_all(&frame)?;
    w.flush()?;
    Ok(())
}

/// Read one length-prefixed [`CtlMessage`] from `r`.
///
/// Validates the length and wire kind tag before allocating the payload buffer so malformed
/// headers never cause oversized allocations.
pub fn read_message<R: Read>(r: &mut R) -> Result<CtlMessage, CtlError> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let wire_len = u32::from_le_bytes(len_buf) as usize;
    validate_wire_len(wire_len)?;

    let mut kind = [0u8; 1];
    r.read_exact(&mut kind)?;
    if kind[0] != WIRE_KIND_JSON {
        return Err(CtlError::Protocol(format!(
            "unknown control wire kind 0x{:02x} (expected 0x{WIRE_KIND_JSON:02x})",
            kind[0]
        )));
    }

    let mut body = vec![0u8; wire_len - 1];
    r.read_exact(&mut body)?;
    decode_body(kind[0], &body)
}

/// Attempt to decode one framed [`CtlMessage`] from the front of `buf`, draining its exact wire
/// bytes on success and returning `Ok(None)` when more bytes are required.
pub fn try_read_message_from_buf(buf: &mut Vec<u8>) -> Result<Option<CtlMessage>, CtlError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let wire_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    validate_wire_len(wire_len)?;
    if buf.len() >= 5 && buf[4] != WIRE_KIND_JSON {
        return Err(CtlError::Protocol(format!(
            "unknown control wire kind 0x{:02x} (expected 0x{WIRE_KIND_JSON:02x})",
            buf[4]
        )));
    }
    let total = 4usize
        .checked_add(wire_len)
        .ok_or_else(|| CtlError::Protocol("control packet total length overflow".to_owned()))?;
    if buf.len() < total {
        return Ok(None);
    }
    let msg = decode_body(buf[4], &buf[5..total])?;
    buf.drain(..total);
    Ok(Some(msg))
}

fn validate_wire_len(wire_len: usize) -> Result<(), CtlError> {
    if wire_len < 2 {
        return Err(CtlError::Protocol(format!(
            "control packet length {wire_len} too small (minimum 2)"
        )));
    }
    if wire_len > MAX_CTL_PACKET_BYTES {
        return Err(CtlError::Protocol(format!(
            "control packet size {wire_len} exceeds maximum {MAX_CTL_PACKET_BYTES}"
        )));
    }
    Ok(())
}

fn decode_body(kind: u8, body: &[u8]) -> Result<CtlMessage, CtlError> {
    if kind != WIRE_KIND_JSON {
        return Err(CtlError::Protocol(format!(
            "unknown control wire kind 0x{kind:02x} (expected 0x{WIRE_KIND_JSON:02x})"
        )));
    }
    serde_json::from_slice(body).map_err(CtlError::Json)
}

/// Current host wall-clock timestamp in nanoseconds since the Unix epoch.
#[must_use]
pub fn current_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Fill `out` with 32 cryptographically strong random bytes from the host OS for
/// [`CtlMessage::EpochHello`] post-restore RNG seeding.
pub fn fill_os_entropy(out: &mut [u8; 32]) -> Result<(), CtlError> {
    #[cfg(unix)]
    {
        let mut urandom = std::fs::File::open("/dev/urandom")?;
        urandom.read_exact(out)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(CtlError::Protocol(
            "OS entropy source unavailable on this platform".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn roundtrip_all_control_messages() {
        let messages = vec![
            CtlMessage::EpochHello {
                unix_ns: 1_798_800_000_000_000_000,
                entropy: [0xA5; 32],
                host_caps: vec!["remote_v2".to_owned(), "guest_mem_v1".to_owned()],
            },
            CtlMessage::GuestReady {
                guest_os: "linux".to_owned(),
                arch: "aarch64".to_owned(),
                live_surfaces: vec![1, 42, 99],
            },
            CtlMessage::MountOverlay {
                device: "/dev/vdb".to_owned(),
                mountpoint: "/mnt/overlay".to_owned(),
            },
            CtlMessage::Exec {
                argv: vec!["foot".to_owned(), "--title".to_owned(), "demo".to_owned()],
                cwd: Some("/mnt/host/workspace".to_owned()),
                env: vec![
                    ("GDK_BACKEND".to_owned(), "wayland".to_owned()),
                    ("GSK_RENDERER".to_owned(), "cairo".to_owned()),
                ],
            },
            CtlMessage::ExecReply { pid: 1024 },
            CtlMessage::Kill {
                pid: 1024,
                signal: 15,
            },
            CtlMessage::ProcExit { pid: 1024, code: 0 },
            CtlMessage::OpenUri {
                uri: "https://example.org/docs".to_owned(),
            },
            CtlMessage::Shutdown,
            CtlMessage::Ping { nonce: 77 },
            CtlMessage::Pong { nonce: 77 },
            CtlMessage::RequestFull { surface_id: 9 },
            CtlMessage::Error {
                message: "mount failed".to_owned(),
            },
        ];

        let mut wire = Vec::new();
        for msg in &messages {
            let encoded = encode_frame(msg).expect("encode frame");
            assert_eq!(encoded[4], WIRE_KIND_JSON);
            let decoded = decode_frame(&encoded).expect("decode frame");
            assert_eq!(&decoded, msg);
            write_message(&mut wire, msg).expect("write_message");
        }

        let mut cursor = Cursor::new(&wire);
        for expected in &messages {
            let got = read_message(&mut cursor).expect("read_message");
            assert_eq!(&got, expected);
        }
        assert_eq!(cursor.position() as usize, wire.len());
    }

    #[test]
    fn incremental_buffer_decoding_handles_partial_and_pipelined_frames() {
        let a = CtlMessage::Ping { nonce: 1 };
        let b = CtlMessage::Shutdown;
        let mut combined = encode_frame(&a).unwrap();
        combined.extend_from_slice(&encode_frame(&b).unwrap());

        let mut rx = Vec::new();
        let mut out = Vec::new();
        for &byte in &combined {
            rx.push(byte);
            while let Some(msg) = try_read_message_from_buf(&mut rx).unwrap() {
                out.push(msg);
            }
        }
        assert!(rx.is_empty());
        assert_eq!(out, vec![a, b]);
    }

    #[test]
    fn rejects_empty_oversized_bad_kind_and_trailing_bytes() {
        // Length 0.
        let zero = [0u8, 0, 0, 0, WIRE_KIND_JSON];
        assert!(matches!(decode_frame(&zero), Err(CtlError::Protocol(_))));
        assert!(matches!(
            read_message(&mut Cursor::new(&zero)),
            Err(CtlError::Protocol(_))
        ));

        // Length 1 (kind byte only, no JSON).
        let one = [1u8, 0, 0, 0, WIRE_KIND_JSON];
        assert!(matches!(decode_frame(&one), Err(CtlError::Protocol(_))));

        // Oversized length header (> MAX_CTL_PACKET_BYTES) must fail before allocating.
        let huge_len = (MAX_CTL_PACKET_BYTES as u32) + 1;
        let mut huge = huge_len.to_le_bytes().to_vec();
        huge.push(WIRE_KIND_JSON);
        assert!(matches!(
            read_message(&mut Cursor::new(&huge)),
            Err(CtlError::Protocol(_))
        ));
        let mut huge_buf = huge.clone();
        assert!(matches!(
            try_read_message_from_buf(&mut huge_buf),
            Err(CtlError::Protocol(_))
        ));

        // Unknown wire kind tag.
        let mut bad_kind = encode_frame(&CtlMessage::Shutdown).unwrap();
        bad_kind[4] = 0x02;
        assert!(matches!(
            decode_frame(&bad_kind),
            Err(CtlError::Protocol(_))
        ));
        assert!(matches!(
            read_message(&mut Cursor::new(&bad_kind)),
            Err(CtlError::Protocol(_))
        ));

        // Trailing garbage byte after complete frame.
        let mut trailing = encode_frame(&CtlMessage::Shutdown).unwrap();
        trailing.push(0xFF);
        assert!(matches!(
            decode_frame(&trailing),
            Err(CtlError::Protocol(_))
        ));

        // Oversized outbound message rejected before emitting bytes.
        let giant = CtlMessage::OpenUri {
            uri: "a".repeat(MAX_CTL_PACKET_BYTES + 16),
        };
        assert!(matches!(encode_frame(&giant), Err(CtlError::Protocol(_))));
    }

    #[test]
    fn os_entropy_fills_non_constant_bytes() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        fill_os_entropy(&mut a).expect("entropy a");
        fill_os_entropy(&mut b).expect("entropy b");
        assert_ne!(a, [0u8; 32]);
        assert_ne!(a, b);
    }
}
