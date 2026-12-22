//! Remote pixel streams: opening a `RemoteStreamProvider` window directly or via the fleet
//! bus's `<bus_dir>/data.sock` (`reliable_stream` in-place upgrade).

use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use glyph_wm::{SurfaceId, WindowId};

use super::StageApp;
use crate::providers::{HostProvider, RemoteStreamProvider};

/// Maximum `data.sock` open reply line accepted (`4 KiB`).
const MAX_DATA_SOCK_REPLY_BYTES: usize = 4096;

/// Bounded handshake timeout when opening a `data.sock` channel.
const DATA_SOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Dial `<bus_dir>/data.sock`, verify parent directory & peer UID, send the 1-line JSON
/// `reliable_stream` open request, read the 1-line JSON reply without over-reading past `\n`,
/// and return the upgraded [`UnixStream`] ready to hand to
/// [`glyph_port::remote::RemoteStreamClient::from_unix_stream`].
pub fn dial_data_socket(
    socket_path: &Path,
    host: &str,
    capability: &str,
) -> Result<UnixStream, String> {
    let host = host.trim();
    let capability = capability.trim();
    if host.is_empty() || capability.is_empty() {
        return Err("data.sock open requires non-empty host and capability".to_owned());
    }
    let uid = local_sock::current_euid();
    local_sock::check_socket_parent(socket_path, uid)
        .map_err(|e| format!("{}: {e}", socket_path.display()))?;
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed connecting to data.sock {}: {e}",
            socket_path.display()
        )
    })?;
    if let Err(e) = local_sock::verify_peer_uid(&stream, uid) {
        let _ = stream.shutdown(Shutdown::Both);
        return Err(format!(
            "data.sock {} peer UID verification failed: {e}",
            socket_path.display()
        ));
    }
    let _ = stream.set_read_timeout(Some(DATA_SOCK_HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(DATA_SOCK_HANDSHAKE_TIMEOUT));

    let req = serde_json::json!({
        "op": "open",
        "host": host,
        "capability": capability,
        "mode": "reliable_stream",
        "framing": "raw",
    });
    let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode data.sock open: {e}"))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| format!("writing data.sock open request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flushing data.sock open request: {e}"))?;

    // Read 1 byte at a time until `\n` so we never over-read pipelined v2 TileBatch bytes
    // arriving immediately after the JSON reply line on the upgraded socket.
    let mut reply_bytes = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Err("data.sock closed before open reply".to_owned()),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if reply_bytes.len() >= MAX_DATA_SOCK_REPLY_BYTES {
                    return Err("data.sock open reply exceeds 4 KiB limit".to_owned());
                }
                reply_bytes.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("reading data.sock open reply: {e}")),
        }
    }

    let reply: serde_json::Value = serde_json::from_slice(&reply_bytes)
        .map_err(|e| format!("invalid data.sock open reply JSON: {e}"))?;
    if !reply
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        let code = reply
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("error");
        let msg = reply
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("data.sock open refused");
        return Err(format!("data.sock open failed ({code}): {msg}"));
    }

    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);
    Ok(stream)
}

impl StageApp {
    fn active_output_scale_factor(&self) -> f32 {
        self.wm
            .seat
            .active_output
            .and_then(|o| self.wm.outputs.get(&o))
            .map_or(1.0, |o| o.scale_factor)
    }

    pub(super) fn connect_remote_stream(
        &mut self,
        addr: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        if let Some(rest) = addr.trim().strip_prefix("data://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote stream: invalid data:// target {addr:?}; \
                         expected data://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_stream_via_data_socket(host, capability, title);
        }
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let mut provider =
            RemoteStreamProvider::connect(sid, tex_id, addr, title, self.make_wake_fn())?;
        provider.set_scale_factor(self.active_output_scale_factor());
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }

    /// Open a remote dirty-tile surface over the fleet bus's `<bus_dir>/data.sock` by dialing
    /// `host` / `capability` in-place and injecting the upgraded `UnixStream` into
    /// [`RemoteStreamProvider::from_unix_stream`].
    pub(super) fn connect_remote_stream_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let stream = dial_data_socket(&sock, host, capability)?;
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let label = format!("data.sock:{host}/{capability}");
        let mut provider = RemoteStreamProvider::from_unix_stream(
            sid,
            tex_id,
            stream,
            label,
            title,
            self.make_wake_fn(),
        )?;
        provider.set_scale_factor(self.active_output_scale_factor());
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }
}
