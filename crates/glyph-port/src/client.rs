//! The ControlPort's client: one command to a running Stage, and its reply. `stagectl` and the
//! tests that drive a Stage use it.

use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::control::{
    decode_response, encode_line, ControlCommand, ControlRequest, ControlResponse,
    MAX_CONTROL_LINE_BYTES, MAX_CONTROL_RESPONSE_BYTES,
};

/// Socket read/write timeout for request-response commands (exceeds the server's 10 s reply
/// bound so slow legitimate replies finish while hung/stopped peers fail promptly).
pub const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(15);

/// The next line of a reply, or `None` at the stream's end; longer than a reply may be is an error.
pub fn read_bounded_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take((MAX_CONTROL_RESPONSE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("reading control socket: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_CONTROL_RESPONSE_BYTES {
        return Err(format!(
            "control reply exceeded {MAX_CONTROL_RESPONSE_BYTES}-byte limit"
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| format!("invalid UTF-8 on control socket: {e}"))
}

/// Send one synchronous `ControlRequest` over `socket` with peer-UID verification and return its
/// decoded `ControlResponse`.
pub fn send_one_request(socket: &Path, cmd: ControlCommand) -> Result<ControlResponse, String> {
    let expected_uid = local_sock::current_euid();
    local_sock::check_socket_parent(socket, expected_uid)
        .map_err(|e| format!("refusing control socket {}: {e}", socket.display()))?;
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("failed connecting to {}: {e}", socket.display()))?;
    local_sock::verify_peer_uid(&stream, expected_uid)
        .map_err(|e| format!("refusing control socket peer {}: {e}", socket.display()))?;
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
    let read_stream = stream
        .try_clone()
        .map_err(|e| format!("failed cloning control socket: {e}"))?;
    let _ = read_stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
    let mut reader = BufReader::new(read_stream);

    let req = ControlRequest {
        id: 1,
        command: cmd,
    };
    let line = encode_line(&req).map_err(|e| format!("failed encoding control request: {e}"))?;
    if line.len() > MAX_CONTROL_LINE_BYTES {
        return Err(format!(
            "encoded control request ({} bytes) exceeds {MAX_CONTROL_LINE_BYTES}-byte limit",
            line.len()
        ));
    }
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed sending control request: {e}"))?;
    let first_line = read_bounded_line(&mut reader)?
        .ok_or_else(|| "control socket closed before replying".to_owned())?;
    let resp =
        decode_response(&first_line).map_err(|e| format!("invalid control response: {e}"))?;
    if !resp.ok {
        return Err(resp.error.unwrap_or_else(|| "request failed".to_owned()));
    }
    if resp.id != req.id {
        return Err(format!(
            "control response id mismatch (expected {}, got {})",
            req.id, resp.id
        ));
    }
    Ok(resp)
}
