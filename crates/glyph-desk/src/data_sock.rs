//! `<bus_dir>/data.sock` client for `g3d-desk` (listener registration + snapshot dial).
//!
//! Speaks `rmuxai`'s exact newline-delimited JSON + `SCM_RIGHTS` FD-passing wire contract:
//! - `listen`: registers an ephemeral FD-bound capability (lives strictly while the Unix socket
//!   stays open — zero TTL timers). Each accepted peer arrives as a 1-line JSON
//!   [`ListenerAcceptNotice`] + `SCM_RIGHTS` FD(s) (`[ctrl_fd, data_fd]` when
//!   `paired_control = true`, or `[stream_fd]` for plain `reliable_stream`).
//! - `open`: dials a remote host's `reliable_stream` capability in-place (for `g3d-desk shot`).

use std::io::{self, Write};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use local_sock::recv_with_fds;
use serde::Deserialize;

/// Maximum JSON header line accepted from `data.sock`.
const MAX_LINE_BYTES: usize = 8192;

/// Resolve `<bus_dir>/data.sock` using an explicit path, `RMUXAI_DATA_SOCK`, or the standard
/// `$HOME/.local/bin/.rmuxai/bus/data.sock` location.
///
/// # Errors
/// Returns an error if no data socket path can be determined.
pub fn resolve_data_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(env_p) = std::env::var("RMUXAI_DATA_SOCK") {
        let trimmed = env_p.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| "HOME not set and --data-sock not provided".to_owned())?;
    let candidate = PathBuf::from(home)
        .join(".local/bin/.rmuxai/bus")
        .join("data.sock");
    Ok(candidate)
}

#[derive(Debug, Deserialize)]
struct DataSockReply {
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

/// Incoming channel delivery notice from `agent-busd` over a registered `data.sock` listener.
#[derive(Debug, Clone, Deserialize)]
pub struct ListenerAcceptNotice {
    pub caller: String,
    pub channel_id: u16,
    pub mode: String,
}

/// Error returned by [`DataSockListener::accept`], distinguishing a permanent bus EOF (which
/// triggers re-registration) from a single malformed delivery (which must not kill the listener, D7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptError {
    BusClosed(String),
    BadDelivery(String),
}

impl std::fmt::Display for AcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BusClosed(s) | Self::BadDelivery(s) => f.write_str(s),
        }
    }
}

/// One active ephemeral FD-bound listener on `<bus_dir>/data.sock`.
pub struct DataSockListener {
    stream: UnixStream,
    capability: String,
    paired_control: bool,
}

impl DataSockListener {
    /// Register a listener for `capability` on `data_sock_path`.
    ///
    /// # Errors
    /// Returns an error if `data.sock` is unreachable or `agent-busd` rejects the registration.
    pub fn register(
        data_sock_path: &Path,
        capability: &str,
        modes: &[&str],
        paired_control: bool,
        max_channels: usize,
    ) -> Result<Self, String> {
        let mut stream = UnixStream::connect(data_sock_path).map_err(|e| {
            format!(
                "connect data.sock {}: {e} (is rmuxai bus running?)",
                data_sock_path.display()
            )
        })?;
        let req = serde_json::json!({
            "op": "listen",
            "capability": capability,
            "modes": modes,
            "paired_control": paired_control,
            "max_channels": max_channels,
        });
        let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode listen: {e}"))?;
        line.push(b'\n');
        stream
            .write_all(&line)
            .and_then(|()| stream.flush())
            .map_err(|e| format!("write listen req for {capability}: {e}"))?;

        let ack_line = read_line_unbuffered(&mut stream, MAX_LINE_BYTES)
            .map_err(|e| format!("read listen ack for {capability}: {e}"))?;
        let ack: DataSockReply = serde_json::from_slice(&ack_line)
            .map_err(|e| format!("parse listen ack for {capability}: {e}"))?;
        if !ack.ok {
            return Err(format!(
                "data.sock refused listen {capability} ({}): {}",
                ack.code, ack.message
            ));
        }

        Ok(Self {
            stream,
            capability: capability.to_owned(),
            paired_control,
        })
    }

    /// Capability name held by this listener.
    #[must_use]
    pub fn capability(&self) -> &str {
        &self.capability
    }

    /// Block until `agent-busd` delivers the next incoming peer channel.
    ///
    /// Returns `(notice, fds)` where `fds.len() == 2` (`[ctrl_fd, data_fd]`) for
    /// `paired_control == true` and `fds.len() == 1` (`[stream_fd]`) for plain `reliable_stream`.
    ///
    /// # Errors
    /// Returns [`AcceptError::BusClosed`] on EOF/socket error and [`AcceptError::BadDelivery`] on
    /// a single malformed notice or wrong FD count so the caller can keep listening (D7).
    pub fn accept(&self) -> Result<(ListenerAcceptNotice, Vec<OwnedFd>), AcceptError> {
        let mut buf = [0u8; MAX_LINE_BYTES];
        let (n, fds) = recv_with_fds(&self.stream, &mut buf, 4).map_err(|e| {
            AcceptError::BusClosed(format!("recv accept on {}: {e}", self.capability))
        })?;
        if n == 0 {
            return Err(AcceptError::BusClosed(format!(
                "data.sock listener {} closed by bus",
                self.capability
            )));
        }
        let raw = &buf[..n];
        let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
        let notice: ListenerAcceptNotice = serde_json::from_slice(trimmed).map_err(|e| {
            AcceptError::BadDelivery(format!(
                "parse ListenerAcceptNotice on {}: {e} (raw={:?})",
                self.capability,
                String::from_utf8_lossy(trimmed)
            ))
        })?;
        let expected = if self.paired_control { 2 } else { 1 };
        if fds.len() != expected {
            return Err(AcceptError::BadDelivery(format!(
                "listener {} expected {expected} FDs, received {}",
                self.capability,
                fds.len()
            )));
        }
        Ok((notice, fds))
    }

    /// Wait up to `timeout` using `poll(2)` for one incoming peer channel on this listener.
    ///
    /// Returns `Ok(None)` if `timeout` elapses without an incoming connection.
    ///
    /// # Errors
    /// Returns an error on `poll(2)` failure, EOF, or malformed delivery.
    #[cfg(target_os = "linux")]
    pub fn accept_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<(ListenerAcceptNotice, Vec<OwnedFd>)>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let timeout_ms = rem.as_millis().min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to one valid stack `libc::pollfd`.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc == 0 {
                return Ok(None);
            }
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll listener {}: {err}", self.capability));
            }
            return self.accept().map(Some).map_err(|e| e.to_string());
        }
    }
}

/// Dial a remote plain `reliable_stream` capability in-place over `<bus_dir>/data.sock`.
///
/// # Errors
/// Returns an error if `data.sock` is unreachable or the remote host refuses the capability.
pub fn open_reliable_stream(
    data_sock_path: &Path,
    host: &str,
    capability: &str,
) -> Result<UnixStream, String> {
    let mut stream = UnixStream::connect(data_sock_path)
        .map_err(|e| format!("connect data.sock {}: {e}", data_sock_path.display()))?;
    let req = serde_json::json!({
        "op": "open",
        "host": host,
        "capability": capability,
        "mode": "reliable_stream",
        "paired_control": false,
        "framing": "raw",
    });
    let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode open: {e}"))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write open req: {e}"))?;

    let ack_line = read_line_unbuffered(&mut stream, MAX_LINE_BYTES)
        .map_err(|e| format!("read open ack: {e}"))?;
    let ack: DataSockReply =
        serde_json::from_slice(&ack_line).map_err(|e| format!("parse open ack: {e}"))?;
    if !ack.ok {
        return Err(format!(
            "data.sock open {host}/{capability} failed ({}): {}",
            ack.code, ack.message
        ));
    }
    Ok(stream)
}

/// Dial a remote `paired_control = true` split capability (`datagram` or `latest_wins`) over
/// `<bus_dir>/data.sock`, returning `(ctrl_stream, data_stream)` received via `SCM_RIGHTS`.
///
/// # Errors
/// Returns an error if `data.sock` is unreachable or the remote host refuses the capability.
pub fn open_split_stream(
    data_sock_path: &Path,
    host: &str,
    capability: &str,
    mode: &str,
) -> Result<(UnixStream, UnixStream), String> {
    let mut stream = UnixStream::connect(data_sock_path)
        .map_err(|e| format!("connect data.sock {}: {e}", data_sock_path.display()))?;
    let req = serde_json::json!({
        "op": "open",
        "host": host,
        "capability": capability,
        "mode": mode,
        "paired_control": true,
    });
    let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode split open: {e}"))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write split open req: {e}"))?;

    let mut reply_buf = [0u8; MAX_LINE_BYTES];
    let (n, mut fds) = recv_with_fds(&stream, &mut reply_buf, 2)
        .map_err(|e| format!("recv split open reply for {host}/{capability}: {e}"))?;
    if n == 0 {
        return Err(format!(
            "data.sock closed before split open reply for {host}/{capability}"
        ));
    }
    let slice = reply_buf[..n]
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(&reply_buf[..n]);
    let ack: DataSockReply =
        serde_json::from_slice(slice).map_err(|e| format!("parse split open ack: {e}"))?;
    if !ack.ok {
        return Err(format!(
            "data.sock split open {host}/{capability} failed ({}): {}",
            ack.code, ack.message
        ));
    }
    if fds.len() != 2 {
        return Err(format!(
            "data.sock split open {host}/{capability} returned {} FDs (expected 2)",
            fds.len()
        ));
    }
    let data_fd = UnixStream::from(fds.pop().expect("len == 2"));
    let ctrl_fd = UnixStream::from(fds.pop().expect("len == 2"));
    Ok((ctrl_fd, data_fd))
}

fn read_line_unbuffered(stream: &mut UnixStream, max_len: usize) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while out.len() <= max_len {
        match stream.read(&mut b) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF before newline",
                ));
            }
            Ok(_) => {
                if b[0] == b'\n' {
                    return Ok(out);
                }
                out.push(b[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "response line exceeded cap",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_classifies_bad_delivery_separately_from_bus_eof() {
        let (peer, sock) = UnixStream::pair().expect("pair");
        let listener = DataSockListener {
            stream: sock,
            capability: "stage.desk.test/v1".to_owned(),
            paired_control: true,
        };
        let mut peer_w = peer;
        // Malformed JSON without FDs must yield BadDelivery, keeping the listener alive (D7).
        peer_w.write_all(b"{not-json\n").expect("write bad json");
        let err = listener.accept().expect_err("bad json");
        assert!(
            matches!(err, AcceptError::BadDelivery(_)),
            "expected BadDelivery, got {err:?}"
        );

        // Valid JSON with wrong FD count (0 instead of 2) also yields BadDelivery.
        peer_w
            .write_all(b"{\"caller\":\"peer\",\"channel_id\":1,\"mode\":\"latest_wins\"}\n")
            .expect("write missing fds");
        let err = listener.accept().expect_err("wrong fd count");
        assert!(
            matches!(err, AcceptError::BadDelivery(_)),
            "expected BadDelivery, got {err:?}"
        );

        // Closing the peer socket yields BusClosed so the supervisor knows to reconnect.
        drop(peer_w);
        let err = listener.accept().expect_err("eof");
        assert!(
            matches!(err, AcceptError::BusClosed(_)),
            "expected BusClosed, got {err:?}"
        );
    }
}
