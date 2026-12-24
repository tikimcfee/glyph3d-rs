//! Length-prefixed wire framing (`[len: u32 LE][kind: u8][body...]`) for JSON control packets
//! and binary [`TileBatch`] packets.

use std::io::{Read, Write};

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::{ColorSpace, PixelFormat};

use super::protocol::{
    FrameEncoding, RemotePacket, TileBatch, TileRect, BATCH_FLAGS_KNOWN_MASK,
    BATCH_FLAG_FULL_FRAME, BATCH_FLAG_PREMULTIPLIED, MAX_BATCH_RECTS, MAX_REMOTE_JSON_BYTES,
    MAX_REMOTE_PACKET_BYTES, RECT_FLAGS_KNOWN_MASK, RECT_FLAG_SOLID_FILL, TILE_BATCH_HEADER_BYTES,
    TILE_RECT_HEADER_BYTES, WIRE_KIND_JSON, WIRE_KIND_TILE_BATCH,
};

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

pub(super) enum WritePacketError {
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

pub(super) fn write_packet_inner<W: Write>(
    w: &mut W,
    packet: &RemotePacket,
) -> Result<(), WritePacketError> {
    match packet {
        RemotePacket::TileBatch(batch) => write_tile_batch(w, batch),
        _ => write_json_packet(w, packet),
    }
}

fn write_tile_batch<W: Write>(w: &mut W, batch: &TileBatch) -> Result<(), WritePacketError> {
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
            WritePacketError::DroppedPacket("TileRect payload length exceeds u32".to_owned())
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

    w.write_all(&hdr)
        .map_err(|e| WritePacketError::Io(format!("failed writing TileBatch header: {e}")))?;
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
        w.write_all(&rh)
            .map_err(|e| WritePacketError::Io(format!("failed writing TileRect header: {e}")))?;
        w.write_all(&rect.payload)
            .map_err(|e| WritePacketError::Io(format!("failed writing TileRect payload: {e}")))?;
    }
    w.flush()
        .map_err(|e| WritePacketError::Io(format!("failed flushing TileBatch packet: {e}")))?;
    Ok(())
}

fn write_json_packet<W: Write>(w: &mut W, packet: &RemotePacket) -> Result<(), WritePacketError> {
    let json = serde_json::to_vec(packet).map_err(|e| {
        WritePacketError::DroppedPacket(format!("failed serializing remote packet: {e}"))
    })?;
    let wire_len = 1usize
        .checked_add(json.len())
        .ok_or_else(|| WritePacketError::DroppedPacket("remote packet size overflow".to_owned()))?;
    if wire_len > MAX_REMOTE_JSON_BYTES {
        return Err(WritePacketError::DroppedPacket(format!(
            "remote JSON control packet size {wire_len} exceeds limit {MAX_REMOTE_JSON_BYTES}"
        )));
    }
    let len_u32 = u32::try_from(wire_len).map_err(|_| {
        WritePacketError::DroppedPacket("remote packet length exceeds u32".to_owned())
    })?;
    w.write_all(&len_u32.to_le_bytes())
        .map_err(|e| WritePacketError::Io(format!("failed writing remote packet length: {e}")))?;
    w.write_all(&[WIRE_KIND_JSON])
        .map_err(|e| WritePacketError::Io(format!("failed writing remote packet tag: {e}")))?;
    w.write_all(&json)
        .map_err(|e| WritePacketError::Io(format!("failed writing remote packet body: {e}")))?;
    w.flush()
        .map_err(|e| WritePacketError::Io(format!("failed flushing remote packet: {e}")))?;
    Ok(())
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
        WIRE_KIND_JSON => read_json_packet(r, wire_len),
        WIRE_KIND_TILE_BATCH => read_tile_batch(r, wire_len).map(RemotePacket::TileBatch),
        other => Err(format!("unknown remote wire packet kind 0x{other:02x}")),
    }
}

fn read_json_packet<R: Read>(r: &mut R, wire_len: usize) -> Result<RemotePacket, String> {
    if wire_len > MAX_REMOTE_JSON_BYTES {
        return Err(format!(
            "remote JSON packet size {wire_len} exceeds maximum {MAX_REMOTE_JSON_BYTES}"
        ));
    }
    let mut body = vec![0u8; wire_len - 1];
    r.read_exact(&mut body)
        .map_err(|e| format!("failed reading remote JSON body: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| format!("invalid remote JSON packet: {e}"))
}

fn read_tile_batch<R: Read>(r: &mut R, wire_len: usize) -> Result<TileBatch, String> {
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
        let remaining_hdrs = (rect_count - 1 - idx) * TILE_RECT_HEADER_BYTES;
        let rect = read_tile_rect(r, idx, surface_w, surface_h, &mut rem, remaining_hdrs)?;
        rects.push(rect);
    }
    if rem != 0 {
        return Err(format!(
            "TileBatch has {rem} unconsumed trailing bytes after {rect_count} rects"
        ));
    }

    Ok(TileBatch {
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
    })
}

fn read_tile_rect<R: Read>(
    r: &mut R,
    idx: usize,
    surface_w: u16,
    surface_h: u16,
    rem: &mut usize,
    remaining_hdrs: usize,
) -> Result<TileRect, String> {
    let mut rh = [0u8; TILE_RECT_HEADER_BYTES];
    r.read_exact(&mut rh)
        .map_err(|e| format!("failed reading TileRect[{idx}] header: {e}"))?;
    *rem -= TILE_RECT_HEADER_BYTES;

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

    if payload_len > rem.saturating_sub(remaining_hdrs) {
        return Err(format!(
            "TileRect[{idx}] payload_len {payload_len} exceeds remaining batch bytes"
        ));
    }
    let mut payload = vec![0u8; payload_len];
    r.read_exact(&mut payload).map_err(|e| {
        format!("failed reading TileRect[{idx}] payload ({payload_len} bytes): {e}")
    })?;
    *rem -= payload_len;

    Ok(TileRect {
        x,
        y,
        w,
        h,
        codec,
        solid_fill,
        payload,
    })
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
