//! Remote pixel streams: opening a `RemoteStreamProvider` window directly or via the fleet
//! bus's `<bus_dir>/data.sock` (`reliable_stream` in-place upgrade).

use std::io::{Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use glyph_wm::{SurfaceId, WindowId};

use super::StageApp;
use crate::media::{
    create_media_decoder, CodecId, RemoteMediaProvider, CUSTOM_FLEET_DEMO_CODEC_ID,
};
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

/// Dial `<bus_dir>/data.sock` in `paired_control = true` mode (`latest_wins` or `datagram`) and
/// receive a split `(ctrl_fd, data_fd)` `UnixStream` pair via cross-platform `SCM_RIGHTS`
/// (`local_sock::recv_split_pair`), working identically on both Linux and macOS (`I12`).
pub fn dial_data_socket_split(
    socket_path: &Path,
    host: &str,
    capability: &str,
    mode: &str,
) -> Result<(UnixStream, UnixStream), String> {
    let host = host.trim();
    let capability = capability.trim();
    let mode = mode.trim();
    if host.is_empty() || capability.is_empty() || mode.is_empty() {
        return Err(
            "data.sock split open requires non-empty host, capability, and mode".to_owned(),
        );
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
        "mode": mode,
        "paired_control": true,
    });
    let mut line =
        serde_json::to_vec(&req).map_err(|e| format!("encode data.sock split open: {e}"))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| format!("writing data.sock split open request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flushing data.sock split open request: {e}"))?;

    let mut reply_buf = vec![0u8; MAX_DATA_SOCK_REPLY_BYTES];
    let (n, mut fds) = local_sock::recv_with_fds(&stream, &mut reply_buf, 2)
        .map_err(|e| format!("receiving data.sock split reply: {e}"))?;
    if n == 0 {
        return Err("data.sock closed before split open reply".to_owned());
    }
    let reply_slice = reply_buf[..n]
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(&reply_buf[..n]);
    let reply: serde_json::Value = serde_json::from_slice(reply_slice)
        .map_err(|e| format!("invalid data.sock split reply JSON: {e}"))?;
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
            .unwrap_or("data.sock split open refused");
        return Err(format!("data.sock split open failed ({code}): {msg}"));
    }
    if fds.len() != 2 {
        return Err(format!(
            "data.sock split open succeeded but delivered {} fds (expected 2)",
            fds.len()
        ));
    }
    let data_fd = UnixStream::from(fds.pop().expect("len checked == 2"));
    let ctrl_fd = UnixStream::from(fds.pop().expect("len checked == 2"));
    Ok((ctrl_fd, data_fd))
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
        if let Some(rest) = addr.trim().strip_prefix("scene://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote scene: invalid scene:// target {addr:?}; \
                         expected scene://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_scene_via_data_socket(host, capability);
        }
        if let Some(rest) = addr.trim().strip_prefix("media://") {
            let (host, capability) = rest
                .split_once('/')
                .filter(|(h, c)| !h.is_empty() && !c.is_empty())
                .ok_or_else(|| {
                    format!(
                        "remote media: invalid media:// target {addr:?}; \
                         expected media://<host>/<capability>"
                    )
                })?;
            return self.connect_remote_media_via_data_socket(
                host,
                capability,
                CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
                title,
            );
        }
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

    /// Open a remote per-GOP video surface over `<bus_dir>/data.sock` in split `(ctrl_fd, data_fd)`
    /// `latest_wins` mode via cross-platform `SCM_RIGHTS` (`dial_data_socket_split`).
    pub(super) fn connect_remote_media_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
        codec_id: CodecId,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let (ctrl_fd, data_fd) = dial_data_socket_split(&sock, host, capability, "latest_wins")?;
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let label = format!("media:{host}/{capability}");
        let decoder = create_media_decoder(codec_id);
        let provider = RemoteMediaProvider::from_split_streams(
            sid,
            tex_id,
            ctrl_fd,
            data_fd,
            decoder,
            label,
            title,
            self.make_wake_fn(),
        )?;
        self.register_provider_window(HostProvider::RemoteMedia(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote media stream".to_owned())
    }

    /// Attach a Profile 3A [`crate::remote_scene::RemoteSceneBridge`] dialed over `<bus_dir>/data.sock`
    /// (`datagram` + `paired_control`) to the focused `Scene3DProvider` surface so authoritative
    /// camera poses and 3D transforms replicate locally at native refresh rate.
    pub(super) fn connect_remote_scene_via_data_socket(
        &mut self,
        host: &str,
        capability: &str,
    ) -> Result<(WindowId, SurfaceId), String> {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return Err("remote scene: no focused 3D scene window".to_owned());
        };
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return Err("remote scene: focused window has no surface".to_owned());
        };
        if !matches!(self.providers.get(&sid), Some(HostProvider::Scene3D(_))) {
            return Err("remote scene: focused window is not a 3D scene".to_owned());
        }
        let sock = self
            .fleet
            .data_socket()
            .ok_or_else(|| "fleet bus did not advertise data_socket".to_owned())?;
        let (ctrl_fd, data_fd) = dial_data_socket_split(&sock, host, capability, "datagram")?;
        let bridge = crate::remote_scene::RemoteSceneBridge::from_split_streams(
            ctrl_fd,
            data_fd,
            self.make_wake_fn(),
        )?;
        self.remote_scenes.insert(sid, bridge);
        Ok((win_id, sid))
    }
}
