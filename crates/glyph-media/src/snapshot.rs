//! One-shot `stage.desk.snapshot/v1` wire protocol (`reliable_stream`).
//!
//! Shared by `g3d-desk` (OS desktop eyes for agents) and future mobile camera push-button
//! snapshots: a single newline-delimited JSON request followed by a newline-delimited JSON reply
//! and exact raw encoded image bytes (`png` or `jpeg`).

use std::io::{self, BufRead, BufReader, Read, Write};

use serde::{Deserialize, Serialize};

/// Capability name registered on `<bus_dir>/data.sock` for one-shot desktop/camera snapshots.
pub const CAP_DESK_SNAPSHOT: &str = "stage.desk.snapshot/v1";

/// Hard cap on a single snapshot payload (`32 MiB`) to prevent hostile memory amplification.
pub const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
/// Hard cap on the JSON header line (`4096 B`).
pub const MAX_SNAPSHOT_HEADER_BYTES: usize = 4096;

/// Requested snapshot image encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFormat {
    #[default]
    Png,
    Jpeg,
}

/// Request line sent by the snapshot caller (`\n`-terminated JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRequest {
    #[serde(default = "default_op")]
    pub op: String,
    /// Optional downscale cap on image width (`0` or `None` = native capture resolution).
    #[serde(default)]
    pub max_width: u16,
    #[serde(default)]
    pub format: SnapshotFormat,
    /// JPEG quality `1..=100` (ignored for PNG).
    #[serde(default = "default_jpeg_quality")]
    pub quality: u8,
    /// Optional target selector (`"screen"`, `"virtual"`, or camera name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn default_op() -> String {
    "snapshot".to_owned()
}

const fn default_jpeg_quality() -> u8 {
    85
}

impl Default for SnapshotRequest {
    fn default() -> Self {
        Self {
            op: default_op(),
            max_width: 0,
            format: SnapshotFormat::Png,
            quality: default_jpeg_quality(),
            source: None,
        }
    }
}

/// Reply header line returned before the raw image bytes (`\n`-terminated JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotReply {
    pub ok: bool,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub format: SnapshotFormat,
    #[serde(default)]
    pub bytes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Write a newline-terminated [`SnapshotRequest`].
///
/// # Errors
/// Returns an I/O or serialization error.
pub fn write_snapshot_request<W: Write>(writer: &mut W, req: &SnapshotRequest) -> io::Result<()> {
    let mut line = serde_json::to_vec(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode req: {e}")))?;
    if line.len() >= MAX_SNAPSHOT_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot request header exceeds cap",
        ));
    }
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// Read one bounded newline-terminated [`SnapshotRequest`].
///
/// # Errors
/// Returns `InvalidData` on oversized line or invalid JSON.
pub fn read_snapshot_request<R: Read>(reader: &mut R) -> io::Result<SnapshotRequest> {
    let line = read_bounded_line(reader, MAX_SNAPSHOT_HEADER_BYTES)?;
    serde_json::from_slice(&line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad snapshot req: {e}")))
}

/// Write a [`SnapshotReply`] header line followed by raw image bytes (when `ok == true`).
///
/// # Errors
/// Returns an error if `payload.len() != reply.bytes` or exceeds [`MAX_SNAPSHOT_BYTES`].
pub fn write_snapshot_reply<W: Write>(
    writer: &mut W,
    reply: &SnapshotReply,
    payload: &[u8],
) -> io::Result<()> {
    if reply.ok {
        if payload.len() != reply.bytes as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "snapshot payload length {} != header bytes {}",
                    payload.len(),
                    reply.bytes
                ),
            ));
        }
        if payload.len() > MAX_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "snapshot payload exceeds hard cap",
            ));
        }
    }
    let mut line = serde_json::to_vec(reply)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode reply: {e}")))?;
    line.push(b'\n');
    writer.write_all(&line)?;
    if reply.ok && !payload.is_empty() {
        writer.write_all(payload)?;
    }
    writer.flush()
}

/// Read a [`SnapshotReply`] and its exact raw image payload bytes.
///
/// # Errors
/// Returns an error on malformed framing, oversized payload, or premature EOF.
pub fn read_snapshot_reply<R: Read>(reader: &mut R) -> io::Result<(SnapshotReply, Vec<u8>)> {
    let mut br = BufReader::new(reader);
    let mut line = Vec::new();
    let n = br
        .by_ref()
        .take(MAX_SNAPSHOT_HEADER_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "snapshot reply closed before header",
        ));
    }
    if line.len() > MAX_SNAPSHOT_HEADER_BYTES || !line.ends_with(b"\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot reply header missing newline or exceeds cap",
        ));
    }
    let reply: SnapshotReply = serde_json::from_slice(&line).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad snapshot reply: {e}"),
        )
    })?;
    if !reply.ok {
        return Ok((reply, Vec::new()));
    }
    let len = reply.bytes as usize;
    if len > MAX_SNAPSHOT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("snapshot reply claims {len} bytes > cap {MAX_SNAPSHOT_BYTES}"),
        ));
    }
    let mut payload = vec![0u8; len];
    br.read_exact(&mut payload)?;
    Ok((reply, payload))
}

fn read_bounded_line<R: Read>(reader: &mut R, max_len: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while buf.len() <= max_len {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF before snapshot header newline",
                ));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Ok(buf);
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "snapshot header exceeds cap",
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn snapshot_req_and_reply_roundtrip_and_reject_oversize() {
        let mut wire = Vec::new();
        let req = SnapshotRequest {
            max_width: 1920,
            format: SnapshotFormat::Jpeg,
            quality: 90,
            source: Some("screen".to_owned()),
            ..SnapshotRequest::default()
        };
        write_snapshot_request(&mut wire, &req).expect("write req");
        let parsed = read_snapshot_request(&mut Cursor::new(&wire)).expect("read req");
        assert_eq!(parsed, req);

        let img = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let rep = SnapshotReply {
            ok: true,
            width: 1280,
            height: 720,
            format: SnapshotFormat::Png,
            bytes: img.len() as u32,
            error: None,
        };
        let mut rep_wire = Vec::new();
        write_snapshot_reply(&mut rep_wire, &rep, &img).expect("write reply");
        let (parsed_rep, parsed_img) =
            read_snapshot_reply(&mut Cursor::new(&rep_wire)).expect("read reply");
        assert_eq!(parsed_rep, rep);
        assert_eq!(parsed_img, img);

        // Hostile oversized byte count is rejected cleanly.
        let bad = format!(
            "{{\"ok\":true,\"width\":1,\"height\":1,\"format\":\"png\",\"bytes\":{}}}\n",
            MAX_SNAPSHOT_BYTES + 1
        );
        assert!(read_snapshot_reply(&mut Cursor::new(bad.as_bytes())).is_err());
    }
}
