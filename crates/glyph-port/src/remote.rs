//! Framed remote pixel stream wire protocol (TCP / Unix socket) for cross-host
//! streamed surfaces (`rex`, remote desktop, video feeds).
//!
//! Packets are framed on the wire as `[len: u32 BE][kind: u8][body...]`, capped at
//! [`MAX_REMOTE_PACKET_BYTES`]. Control packets use compact JSON (`kind = 0x01`), while
//! [`RemotePacket::Frame`] uses a compact binary header (`kind = 0x02`) so raw and
//! [`FrameEncoding::Rle4`] pixel payloads transfer without JSON array inflation.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{PixelFormat, PixelFrame, SurfaceInput, SurfaceMeta};

/// Remote stream wire protocol version.
pub const REMOTE_PROTOCOL_VERSION: u32 = 1;

/// Maximum encoded packet size accepted on the wire (64 MiB + header, enough for a raw 4096x4096x4 frame).
pub const MAX_REMOTE_PACKET_BYTES: usize = MAX_DECODED_FRAME_BYTES + 64;

/// Maximum JSON control packet size accepted on the wire (64 KiB).
pub const MAX_REMOTE_JSON_BYTES: usize = 64 * 1024;

/// Maximum decoded pixel payload size accepted by [`decode_rle4`] (64 MiB = 4096x4096x4).
pub const MAX_DECODED_FRAME_BYTES: usize = (MAX_RING_DIM as usize) * (MAX_RING_DIM as usize) * 4;

const WIRE_KIND_JSON: u8 = 0x01;
const WIRE_KIND_BINARY_FRAME: u8 = 0x02;
const BINARY_FRAME_HEADER_BYTES: usize = 1 + 8 + 4 + 4 + 1 + 1 + 1;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTBOUND_QUEUE_CAP: usize = 256;
const MAX_QUEUED_CONTROL_EVENTS: usize = 256;

/// Pixel payload compression mode on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameEncoding {
    Raw,
    /// Compact 4-byte pixel run-length encoding (`[count: u8 (1..=255), px: 4 bytes]`).
    Rle4,
}

/// Length-prefixed packet exchanged over a remote surface stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RemotePacket {
    Hello {
        version: u32,
        meta: SurfaceMeta,
    },
    Frame {
        serial: u64,
        width: u32,
        height: u32,
        format: PixelFormat,
        premultiplied: bool,
        encoding: FrameEncoding,
        payload: Vec<u8>,
    },
    Ack {
        serial: u64,
    },
    Configure {
        width: u32,
        height: u32,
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
    /// Emitted by [`RemoteStreamClient::connect_background`] once the transport is connected.
    Connected,
    Hello {
        version: u32,
        meta: SurfaceMeta,
    },
    Frame {
        serial: u64,
        frame: PixelFrame,
    },
    Pong {
        nonce: u64,
    },
    Closed {
        reason: Option<String>,
    },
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

fn encode_encoding_u8(encoding: FrameEncoding) -> u8 {
    match encoding {
        FrameEncoding::Raw => 0,
        FrameEncoding::Rle4 => 1,
    }
}

fn decode_encoding_u8(raw: u8) -> Result<FrameEncoding, String> {
    match raw {
        0 => Ok(FrameEncoding::Raw),
        1 => Ok(FrameEncoding::Rle4),
        other => Err(format!("invalid remote FrameEncoding tag {other}")),
    }
}

/// Write one length-prefixed [`RemotePacket`] to `w`.
///
/// Rejects packets whose encoded wire representation exceeds [`MAX_REMOTE_PACKET_BYTES`].
pub fn write_packet<W: Write>(w: &mut W, packet: &RemotePacket) -> Result<(), String> {
    match packet {
        RemotePacket::Frame {
            serial,
            width,
            height,
            format,
            premultiplied,
            encoding,
            payload,
        } => {
            let wire_len = BINARY_FRAME_HEADER_BYTES
                .checked_add(payload.len())
                .ok_or_else(|| "remote frame packet size overflow".to_owned())?;
            if wire_len > MAX_REMOTE_PACKET_BYTES {
                return Err(format!(
                    "remote packet size {wire_len} exceeds limit {MAX_REMOTE_PACKET_BYTES}"
                ));
            }
            let len_u32 = u32::try_from(wire_len)
                .map_err(|_| "remote packet length exceeds u32".to_owned())?;
            let mut hdr = [0u8; 4 + BINARY_FRAME_HEADER_BYTES];
            hdr[0..4].copy_from_slice(&len_u32.to_be_bytes());
            hdr[4] = WIRE_KIND_BINARY_FRAME;
            hdr[5..13].copy_from_slice(&serial.to_be_bytes());
            hdr[13..17].copy_from_slice(&width.to_be_bytes());
            hdr[17..21].copy_from_slice(&height.to_be_bytes());
            hdr[21] = encode_format_u8(*format);
            hdr[22] = u8::from(*premultiplied);
            hdr[23] = encode_encoding_u8(*encoding);

            w.write_all(&hdr)
                .map_err(|e| format!("failed writing remote frame header: {e}"))?;
            w.write_all(payload)
                .map_err(|e| format!("failed writing remote frame payload: {e}"))?;
            w.flush()
                .map_err(|e| format!("failed flushing remote frame packet: {e}"))?;
            Ok(())
        }
        _ => {
            let json = serde_json::to_vec(packet)
                .map_err(|e| format!("failed serializing remote packet: {e}"))?;
            let wire_len = 1usize
                .checked_add(json.len())
                .ok_or_else(|| "remote packet size overflow".to_owned())?;
            if wire_len > MAX_REMOTE_JSON_BYTES {
                return Err(format!(
                    "remote JSON control packet size {wire_len} exceeds limit {MAX_REMOTE_JSON_BYTES}"
                ));
            }
            let len_u32 = u32::try_from(wire_len)
                .map_err(|_| "remote packet length exceeds u32".to_owned())?;
            w.write_all(&len_u32.to_be_bytes())
                .map_err(|e| format!("failed writing remote packet length: {e}"))?;
            w.write_all(&[WIRE_KIND_JSON])
                .map_err(|e| format!("failed writing remote packet tag: {e}"))?;
            w.write_all(&json)
                .map_err(|e| format!("failed writing remote packet body: {e}"))?;
            w.flush()
                .map_err(|e| format!("failed flushing remote packet: {e}"))?;
            Ok(())
        }
    }
}

/// Read one length-prefixed [`RemotePacket`] from `r`.
///
/// Rejects zero-length packets, oversized JSON control packets (> [`MAX_REMOTE_JSON_BYTES`]),
/// JSON-encoded `Frame` payloads, and oversized binary frames (> [`MAX_REMOTE_PACKET_BYTES`])
/// before allocating a payload buffer, reading binary frame payloads directly into their
/// final buffer with zero extra copies.
pub fn read_packet<R: Read>(r: &mut R) -> Result<RemotePacket, String> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)
        .map_err(|e| format!("failed reading remote packet length: {e}"))?;
    let wire_len = u32::from_be_bytes(len_buf) as usize;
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
            if matches!(pkt, RemotePacket::Frame { .. }) {
                return Err(
                    "remote Frame packets must use binary framing (WIRE_KIND_BINARY_FRAME)"
                        .to_owned(),
                );
            }
            Ok(pkt)
        }
        WIRE_KIND_BINARY_FRAME => {
            if wire_len < BINARY_FRAME_HEADER_BYTES {
                return Err(format!(
                    "truncated binary frame packet ({wire_len} < {BINARY_FRAME_HEADER_BYTES})"
                ));
            }
            let mut hdr = [0u8; BINARY_FRAME_HEADER_BYTES - 1];
            r.read_exact(&mut hdr)
                .map_err(|e| format!("failed reading binary frame header: {e}"))?;
            let serial = u64::from_be_bytes(hdr[0..8].try_into().unwrap_or([0; 8]));
            let width = u32::from_be_bytes(hdr[8..12].try_into().unwrap_or([0; 4]));
            let height = u32::from_be_bytes(hdr[12..16].try_into().unwrap_or([0; 4]));
            let format = decode_format_u8(hdr[16])?;
            let premultiplied = match hdr[17] {
                0 => false,
                1 => true,
                other => return Err(format!("invalid remote premultiplied flag {other}")),
            };
            let encoding = decode_encoding_u8(hdr[18])?;
            let payload_len = wire_len - BINARY_FRAME_HEADER_BYTES;
            let mut payload = vec![0u8; payload_len];
            r.read_exact(&mut payload).map_err(|e| {
                format!("failed reading remote frame payload ({payload_len} bytes): {e}")
            })?;
            Ok(RemotePacket::Frame {
                serial,
                width,
                height,
                format,
                premultiplied,
                encoding,
                payload,
            })
        }
        b'{' | b'"' => {
            if wire_len > MAX_REMOTE_JSON_BYTES {
                return Err(format!(
                    "legacy remote JSON packet size {wire_len} exceeds maximum {MAX_REMOTE_JSON_BYTES}"
                ));
            }
            let mut body = vec![0u8; wire_len];
            body[0] = kind[0];
            r.read_exact(&mut body[1..])
                .map_err(|e| format!("failed reading legacy JSON remote packet: {e}"))?;
            let pkt: RemotePacket = serde_json::from_slice(&body)
                .map_err(|e| format!("invalid legacy JSON remote packet: {e}"))?;
            if matches!(pkt, RemotePacket::Frame { .. }) {
                return Err(
                    "remote Frame packets must use binary framing (WIRE_KIND_BINARY_FRAME)"
                        .to_owned(),
                );
            }
            Ok(pkt)
        }
        other => Err(format!("unknown remote wire packet kind 0x{other:02x}")),
    }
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
            // Support unbracketed IPv6 loopback (`::1:9000`) in addition to `[::1]:9000` while
            // verifying every resolved address against `is_loopback()` (defense against DNS
            // rebinding or hijacked `/etc/hosts`).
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
    FrameSlot,
}

#[derive(Default)]
struct RemoteEventQueue {
    items: VecDeque<QueuedRemote>,
    latest_frame: Option<(u64, PixelFrame)>,
}

impl RemoteEventQueue {
    fn push(&mut self, ev: RemoteStreamEvent) {
        if let RemoteStreamEvent::Frame { serial, frame } = ev {
            let had = self.latest_frame.replace((serial, frame)).is_some();
            if had {
                self.items
                    .retain(|item| !matches!(item, QueuedRemote::FrameSlot));
            }
            self.items.push_back(QueuedRemote::FrameSlot);
            return;
        }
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

    fn pop_front(&mut self) -> Option<RemoteStreamEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedRemote::Event(ev) => return Some(ev),
                QueuedRemote::FrameSlot => {
                    if let Some((serial, frame)) = self.latest_frame.take() {
                        return Some(RemoteStreamEvent::Frame { serial, frame });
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

/// Host-side client for a framed remote pixel stream over TCP (`host:port`) or Unix socket
/// (`unix:/path` or `/path`).
///
/// Decodes incoming `Raw` and `Rle4` frames on a background thread into a latest-frame-wins
/// coalescing mailbox and routes outbound `Configure` / `Input` / `Close` / `Ack` packets over
/// a bounded channel.
pub struct RemoteStreamClient {
    addr: String,
    transport_ctl: Arc<Mutex<Option<RemoteTransport>>>,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    events: Arc<(Mutex<RemoteEventQueue>, Condvar)>,
    outbound_tx: Option<mpsc::SyncSender<RemotePacket>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl RemoteStreamClient {
    /// Connect synchronously to a remote pixel stream at `addr` (`host:port`, `unix:/path`, or
    /// `/path`) and start background reader/writer threads.
    pub fn connect(addr: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let transport = RemoteTransport::connect(addr)?;
        let read_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote read stream: {e}"))?;
        let mut write_transport = transport
            .try_clone()
            .map_err(|e| format!("failed cloning remote write stream: {e}"))?;

        let _ = read_transport.set_read_timeout(None);
        let _ = write_transport.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));

        let transport_ctl = Arc::new(Mutex::new(Some(transport)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let events = Arc::new((Mutex::new(RemoteEventQueue::default()), Condvar::new()));
        let (outbound_tx, outbound_rx) = mpsc::sync_channel::<RemotePacket>(OUTBOUND_QUEUE_CAP);

        let shutdown_w = Arc::clone(&shutdown);
        let closed_w = Arc::clone(&closed);
        let writer_thread = thread::Builder::new()
            .name("glyph-port-remote-writer".to_owned())
            .spawn(move || {
                while let Ok(packet) = outbound_rx.recv() {
                    if shutdown_w.load(Ordering::Acquire) {
                        break;
                    }
                    let is_close = matches!(packet, RemotePacket::Close);
                    if write_packet(&mut write_transport, &packet).is_err() || is_close {
                        let _ = write_transport.shutdown(Shutdown::Write);
                        if !is_close {
                            closed_w.store(true, Ordering::Release);
                        }
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed spawning remote stream writer thread: {e}"))?;

        let shutdown_r = Arc::clone(&shutdown);
        let closed_r = Arc::clone(&closed);
        let events_r = Arc::clone(&events);
        let outbound_r = outbound_tx.clone();
        let reader_thread = thread::Builder::new()
            .name("glyph-port-remote-reader".to_owned())
            .spawn(move || {
                reader_loop(
                    read_transport,
                    shutdown_r,
                    closed_r,
                    events_r,
                    outbound_r,
                    wake,
                );
            })
            .map_err(|e| format!("failed spawning remote stream reader thread: {e}"))?;

        Ok(Self {
            addr: addr.trim().to_owned(),
            transport_ctl,
            shutdown,
            closed,
            events,
            outbound_tx: Some(outbound_tx),
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
        })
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
        let transport_ctl: Arc<Mutex<Option<RemoteTransport>>> = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let events = Arc::new((Mutex::new(RemoteEventQueue::default()), Condvar::new()));
        let (outbound_tx, outbound_rx) = mpsc::sync_channel::<RemotePacket>(OUTBOUND_QUEUE_CAP);

        let transport_bg = Arc::clone(&transport_ctl);
        let shutdown_bg = Arc::clone(&shutdown);
        let closed_bg = Arc::clone(&closed);
        let events_bg = Arc::clone(&events);
        let outbound_r = outbound_tx.clone();
        let addr_bg = addr_owned.clone();

        let reader_thread = thread::Builder::new()
            .name("glyph-port-remote-bg".to_owned())
            .spawn(move || {
                let transport = match RemoteTransport::connect(&addr_bg) {
                    Ok(t) => t,
                    Err(err) => {
                        closed_bg.store(true, Ordering::Release);
                        if !shutdown_bg.load(Ordering::Acquire) {
                            push_remote_event(
                                &events_bg,
                                RemoteStreamEvent::Closed { reason: Some(err) },
                                &*wake,
                            );
                        }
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
                            if !shutdown_bg.load(Ordering::Acquire) {
                                push_remote_event(
                                    &events_bg,
                                    RemoteStreamEvent::Closed {
                                        reason: Some(format!("failed cloning remote stream: {e}")),
                                    },
                                    &*wake,
                                );
                            }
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

                let shutdown_w = Arc::clone(&shutdown_bg);
                let closed_w = Arc::clone(&closed_bg);
                let writer_join = thread::Builder::new()
                    .name("glyph-port-remote-writer".to_owned())
                    .spawn(move || {
                        while let Ok(packet) = outbound_rx.recv() {
                            if shutdown_w.load(Ordering::Acquire) {
                                break;
                            }
                            let is_close = matches!(packet, RemotePacket::Close);
                            if write_packet(&mut write_transport, &packet).is_err() || is_close {
                                let _ = write_transport.shutdown(Shutdown::Write);
                                if !is_close {
                                    closed_w.store(true, Ordering::Release);
                                }
                                break;
                            }
                        }
                    })
                    .ok();

                push_remote_event(&events_bg, RemoteStreamEvent::Connected, &*wake);
                reader_loop(
                    read_transport,
                    shutdown_bg,
                    closed_bg,
                    events_bg,
                    outbound_r,
                    wake,
                );
                if let Some(j) = writer_join {
                    let _ = j.join();
                }
            })
            .map_err(|e| format!("failed spawning remote stream thread: {e}"))?;

        Ok(Self {
            addr: addr_owned,
            transport_ctl,
            shutdown,
            closed,
            events,
            outbound_tx: Some(outbound_tx),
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

    /// Queue any [`RemotePacket`] for non-blocking delivery to the remote peer.
    pub fn send(&self, packet: RemotePacket) -> bool {
        self.outbound_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(packet).is_ok())
    }

    /// Ask the remote producer to resize its stream to `width x height`.
    pub fn send_configure(&self, width: u32, height: u32) -> bool {
        self.send(RemotePacket::Configure { width, height })
    }

    /// Forward a [`SurfaceInput`] event to the remote producer.
    pub fn send_input(&self, event: SurfaceInput) -> bool {
        self.send(RemotePacket::Input { event })
    }

    /// Send a liveness `Ping` packet.
    pub fn send_ping(&self, nonce: u64) -> bool {
        self.send(RemotePacket::Ping { nonce })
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
        drop(self.outbound_tx.take());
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
        q.push(ev);
    }
    wake();
    events.1.notify_one();
}

fn decode_remote_frame(
    width: u32,
    height: u32,
    format: PixelFormat,
    premultiplied: bool,
    encoding: FrameEncoding,
    payload: Vec<u8>,
) -> Result<PixelFrame, String> {
    if width == 0 || width > MAX_RING_DIM || height == 0 || height > MAX_RING_DIM {
        return Err(format!(
            "remote frame dimensions {width}x{height} out of range 1..={MAX_RING_DIM}"
        ));
    }
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| "remote frame stride overflow".to_owned())?;
    let expected_len = (stride as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "remote frame byte length overflow".to_owned())?;

    let data = match encoding {
        FrameEncoding::Raw => {
            if payload.len() != expected_len {
                return Err(format!(
                    "raw remote frame length mismatch (got {}, expected {expected_len})",
                    payload.len()
                ));
            }
            payload
        }
        FrameEncoding::Rle4 => decode_rle4(&payload, expected_len)?,
    };

    Ok(PixelFrame {
        width,
        height,
        stride,
        format,
        premultiplied,
        data,
    })
}

fn reader_loop(
    transport: RemoteTransport,
    shutdown: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    events: Arc<(Mutex<RemoteEventQueue>, Condvar)>,
    outbound_tx: mpsc::SyncSender<RemotePacket>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut reader = ShutdownReader {
        inner: transport,
        shutdown: Arc::clone(&shutdown),
    };

    let close_reason: Option<String> = loop {
        if shutdown.load(Ordering::Acquire) {
            break None;
        }
        match read_packet(&mut reader) {
            Ok(RemotePacket::Hello { version, meta }) => {
                if version != REMOTE_PROTOCOL_VERSION {
                    break Some(format!(
                        "unsupported remote protocol version {version} (expected {REMOTE_PROTOCOL_VERSION})"
                    ));
                }
                push_remote_event(&events, RemoteStreamEvent::Hello { version, meta }, &*wake);
            }
            Ok(RemotePacket::Frame {
                serial,
                width,
                height,
                format,
                premultiplied,
                encoding,
                payload,
            }) => {
                match decode_remote_frame(width, height, format, premultiplied, encoding, payload) {
                    Ok(frame) => {
                        let _ = outbound_tx.try_send(RemotePacket::Ack { serial });
                        push_remote_event(
                            &events,
                            RemoteStreamEvent::Frame { serial, frame },
                            &*wake,
                        );
                    }
                    Err(err) => break Some(err),
                }
            }
            Ok(RemotePacket::Ping { nonce }) => {
                let _ = outbound_tx.try_send(RemotePacket::Pong { nonce });
            }
            Ok(RemotePacket::Pong { nonce }) => {
                push_remote_event(&events, RemoteStreamEvent::Pong { nonce }, &*wake);
            }
            Ok(RemotePacket::Close) => {
                break None;
            }
            Ok(
                RemotePacket::Ack { .. }
                | RemotePacket::Configure { .. }
                | RemotePacket::Input { .. },
            ) => {}
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    break None;
                }
                break Some(err);
            }
        }
    };

    closed.store(true, Ordering::Release);
    if !shutdown.load(Ordering::Acquire) {
        push_remote_event(
            &events,
            RemoteStreamEvent::Closed {
                reason: close_reason,
            },
            &*wake,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use crate::surface::{ContentKind, Modifiers, MouseButton};

    use super::*;

    #[test]
    fn rle4_roundtrip_empty_long_runs_and_mixed_pixels() {
        assert!(encode_rle4(&[]).is_empty());
        assert_eq!(decode_rle4(&[], 0).expect("empty decode"), Vec::<u8>::new());

        // Long solid run > 255 pixels (600 identical pixels -> 3 runs: 255 + 255 + 90).
        let mut pixels = Vec::new();
        for _ in 0..600 {
            pixels.extend_from_slice(&[10, 20, 30, 255]);
        }
        // Alternating unique pixels.
        for i in 0u8..17 {
            pixels.extend_from_slice(&[i, i.wrapping_mul(3), 255 - i, 255]);
        }
        // Medium run of 42 pixels.
        for _ in 0..42 {
            pixels.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        }

        let encoded = encode_rle4(&pixels);
        assert!(
            encoded.len() < pixels.len() / 5,
            "expected strong compression on runs: {} vs {}",
            encoded.len(),
            pixels.len()
        );
        let decoded = decode_rle4(&encoded, pixels.len()).expect("decode RLE4");
        assert_eq!(decoded, pixels);
    }

    #[test]
    fn rle4_rejects_truncated_zero_count_and_oversized_corruption() {
        // Truncated (not multiple of 5)
        assert!(decode_rle4(&[1, 2, 3, 4], 4).is_err());
        assert!(decode_rle4(&[1, 2, 3, 4, 5, 6], 8).is_err());

        // Zero run count
        assert!(decode_rle4(&[0, 10, 20, 30, 40], 4).is_err());

        // Decoded length exceeds expected_len
        assert!(decode_rle4(&[10, 1, 2, 3, 4], 16).is_err());

        // Decoded length shorter than expected_len
        assert!(decode_rle4(&[2, 1, 2, 3, 4], 16).is_err());

        // Non-multiple-of-4 expected_len
        assert!(decode_rle4(&[1, 1, 2, 3, 4], 3).is_err());

        // Oversized expected_len beyond MAX_DECODED_FRAME_BYTES
        assert!(decode_rle4(&[], MAX_DECODED_FRAME_BYTES + 4).is_err());
    }

    #[test]
    fn packet_codec_roundtrips_all_variants_and_rejects_oversized_frames() {
        let packets = vec![
            RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "Remote App".to_owned(),
                    app_id: "rex.remote".to_owned(),
                    kind: ContentKind::ExternalTexture,
                    ..SurfaceMeta::default()
                },
            },
            RemotePacket::Frame {
                serial: 9,
                width: 4,
                height: 2,
                format: PixelFormat::Rgba8,
                premultiplied: true,
                encoding: FrameEncoding::Raw,
                payload: vec![42u8; 32],
            },
            RemotePacket::Frame {
                serial: 10,
                width: 4,
                height: 2,
                format: PixelFormat::Bgra8,
                premultiplied: false,
                encoding: FrameEncoding::Rle4,
                payload: encode_rle4(&[7u8; 32]),
            },
            RemotePacket::Ack { serial: 10 },
            RemotePacket::Configure {
                width: 1280,
                height: 720,
            },
            RemotePacket::Input {
                event: SurfaceInput::Key {
                    key: "Enter".to_owned(),
                    code: Some("Enter".to_owned()),
                    text: Some("\r".to_owned()),
                    pressed: true,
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
        let oversized_len = ((MAX_REMOTE_PACKET_BYTES as u32) + 1).to_be_bytes();
        let mut oversized_cursor = Cursor::new(oversized_len);
        assert!(read_packet(&mut oversized_cursor).is_err());

        // Reject zero-length packet.
        let mut zero_cursor = Cursor::new(0u32.to_be_bytes());
        assert!(read_packet(&mut zero_cursor).is_err());

        // Reject oversized packet on write_packet before emitting bytes.
        let huge_pkt = RemotePacket::Frame {
            serial: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            encoding: FrameEncoding::Raw,
            payload: vec![0u8; MAX_REMOTE_PACKET_BYTES],
        };
        let mut sink = Vec::new();
        assert!(write_packet(&mut sink, &huge_pkt).is_err());
        assert!(sink.is_empty());
    }

    #[test]
    fn remote_stream_client_tcp_loopback_end_to_end() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr").to_string();

        let raw_pixels = [0xaa, 0xbb, 0xcc, 0xff].repeat(16); // 4x4
        let rle_pixels = [0x11, 0x22, 0x33, 0xff].repeat(24); // 6x4
        let raw_expected = raw_pixels.clone();
        let rle_expected = rle_pixels.clone();

        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept TCP client");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("read timeout");

            write_packet(
                &mut stream,
                &RemotePacket::Hello {
                    version: REMOTE_PROTOCOL_VERSION,
                    meta: SurfaceMeta {
                        title: "Remote Plasma".to_owned(),
                        app_id: "rex.test".to_owned(),
                        ..SurfaceMeta::default()
                    },
                },
            )
            .expect("send Hello");

            // Frame 1: Raw
            write_packet(
                &mut stream,
                &RemotePacket::Frame {
                    serial: 1,
                    width: 4,
                    height: 4,
                    format: PixelFormat::Rgba8,
                    premultiplied: false,
                    encoding: FrameEncoding::Raw,
                    payload: raw_pixels,
                },
            )
            .expect("send Raw frame");

            // Wait for Ack(1) before sending Frame 2 so the latest-frame mailbox delivers both.
            let mut received = Vec::new();
            let ack1 = read_packet(&mut stream).expect("read Ack 1");
            received.push(ack1);

            // Frame 2: Rle4
            write_packet(
                &mut stream,
                &RemotePacket::Frame {
                    serial: 2,
                    width: 6,
                    height: 4,
                    format: PixelFormat::Bgra8,
                    premultiplied: true,
                    encoding: FrameEncoding::Rle4,
                    payload: encode_rle4(&rle_pixels),
                },
            )
            .expect("send Rle4 frame");

            // Read back remaining packets from client until Close (Ack(2), Configure, Input, Close).
            for _ in 0..8 {
                let pkt = read_packet(&mut stream).expect("read client packet");
                let is_close = matches!(pkt, RemotePacket::Close);
                received.push(pkt);
                if is_close {
                    break;
                }
            }
            received
        });

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_bg = Arc::clone(&wakes);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_bg.fetch_add(1, Ordering::SeqCst);
        });

        let client = RemoteStreamClient::connect(&addr, wake).expect("connect TCP client");

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Hello event")
        {
            RemoteStreamEvent::Hello { version, meta } => {
                assert_eq!(version, REMOTE_PROTOCOL_VERSION);
                assert_eq!(meta.title, "Remote Plasma");
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Raw Frame event")
        {
            RemoteStreamEvent::Frame { serial, frame } => {
                assert_eq!(serial, 1);
                assert_eq!(frame.width, 4);
                assert_eq!(frame.height, 4);
                assert_eq!(frame.format, PixelFormat::Rgba8);
                assert!(!frame.premultiplied);
                assert_eq!(frame.data, raw_expected);
            }
            other => panic!("expected Raw Frame, got {other:?}"),
        }

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("Rle4 Frame event")
        {
            RemoteStreamEvent::Frame { serial, frame } => {
                assert_eq!(serial, 2);
                assert_eq!(frame.width, 6);
                assert_eq!(frame.height, 4);
                assert_eq!(frame.format, PixelFormat::Bgra8);
                assert!(frame.premultiplied);
                assert_eq!(frame.data, rle_expected);
            }
            other => panic!("expected Rle4 Frame, got {other:?}"),
        }

        assert!(client.send_configure(800, 600));
        assert!(client.send_input(SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 10.0,
            y: 20.0,
        }));
        assert!(client.send_close());

        let server_received = server_thread.join().expect("server thread join");
        assert!(server_received.contains(&RemotePacket::Ack { serial: 1 }));
        assert!(server_received.contains(&RemotePacket::Ack { serial: 2 }));
        assert!(server_received.contains(&RemotePacket::Configure {
            width: 800,
            height: 600
        }));
        assert!(server_received.contains(&RemotePacket::Input {
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 10.0,
                y: 20.0,
            }
        }));
        assert!(server_received.contains(&RemotePacket::Close));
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
                &RemotePacket::Frame {
                    serial: 7,
                    width: 2,
                    height: 2,
                    format: PixelFormat::Xrgb8,
                    premultiplied: false,
                    encoding: FrameEncoding::Rle4,
                    payload: encode_rle4(&px),
                },
            )
            .expect("write frame");
            write_packet(&mut stream, &RemotePacket::Close).expect("write close");
        });

        let addr = format!("unix:{}", sock.display());
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let client = RemoteStreamClient::connect(&addr, wake).expect("connect unix");

        match client
            .recv_event_timeout(Duration::from_secs(2))
            .expect("frame")
        {
            RemoteStreamEvent::Frame { serial, frame } => {
                assert_eq!(serial, 7);
                assert_eq!(frame.width, 2);
                assert_eq!(frame.height, 2);
                assert_eq!(frame.format, PixelFormat::Xrgb8);
                assert_eq!(frame.data, [1, 2, 3, 255].repeat(4));
            }
            other => panic!("expected Frame, got {other:?}"),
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

        // Keep peer stream open and completely silent until test finishes.
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server_thread = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let client = RemoteStreamClient::connect(&addr, wake).expect("connect");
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
    fn remote_packet_rejects_oversized_json_and_json_encoded_frames() {
        // Oversized JSON control packet rejected before allocating body.
        let mut raw = Vec::new();
        raw.extend_from_slice(&((MAX_REMOTE_JSON_BYTES as u32) + 1).to_be_bytes());
        raw.push(WIRE_KIND_JSON);
        assert!(read_packet(&mut Cursor::new(raw)).is_err());

        // JSON-encoded Frame packet rejected (must use binary framing).
        let json_frame = serde_json::to_vec(&RemotePacket::Frame {
            serial: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            encoding: FrameEncoding::Raw,
            payload: vec![1, 2, 3, 4],
        })
        .expect("serialize");
        let mut framed = Vec::new();
        framed.extend_from_slice(&((1 + json_frame.len()) as u32).to_be_bytes());
        framed.push(WIRE_KIND_JSON);
        framed.extend_from_slice(&json_frame);
        assert!(read_packet(&mut Cursor::new(framed)).is_err());
    }

    #[test]
    fn remote_stream_coalesces_burst_of_frames_to_latest() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let server_thread = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            for serial in 1u64..=20 {
                let px = [serial as u8, 2, 3, 255].repeat(4);
                write_packet(
                    &mut stream,
                    &RemotePacket::Frame {
                        serial,
                        width: 2,
                        height: 2,
                        format: PixelFormat::Rgba8,
                        premultiplied: false,
                        encoding: FrameEncoding::Raw,
                        payload: px,
                    },
                )
                .expect("write");
            }
            write_packet(&mut stream, &RemotePacket::Close).expect("close");
            let _ = stream.shutdown(Shutdown::Write);
            // Drain incoming Acks until client closes so the kernel never sends TCP RST.
            let mut sink = [0u8; 256];
            while stream.read(&mut sink).unwrap_or(0) > 0 {}
        });

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let client = RemoteStreamClient::connect(&addr, wake).expect("connect");

        // Wait until Closed arrives so all 20 frames were processed before draining.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client.is_closed() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let events = client.drain_events();
        drop(client);
        server_thread.join().expect("server");
        let frames: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                RemoteStreamEvent::Frame { serial, .. } => Some(*serial),
                _ => None,
            })
            .collect();
        assert_eq!(
            frames,
            vec![20],
            "coalescing mailbox must keep only the latest frame"
        );
    }

    #[test]
    fn tcp_remote_addr_enforces_loopback_only_policy_and_preserves_unix() {
        // Loopback TCP endpoints and Unix socket paths are accepted.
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

        // Non-loopback TCP endpoints are rejected with a loopback-only policy message.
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

        // Synchronous connect also refuses non-loopback endpoints immediately without dialing.
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let conn_err = match RemoteStreamClient::connect("203.0.113.5:9000", Arc::clone(&wake)) {
            Ok(_) => panic!("non-loopback connect must fail"),
            Err(err) => err,
        };
        assert!(conn_err.contains("loopback"), "got {conn_err:?}");

        // Defense-in-depth post-DNS resolution check rejects any non-loopback resolved address.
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
}
