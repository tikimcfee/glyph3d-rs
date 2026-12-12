//! Background Unix-socket newline-delimited JSON `ControlPort` server.
//!
//! Routes [`ControlRequest`]s into the host event loop via channel + wake callback,
//! streams [`WmEvent`]s to `SubscribeEvents` clients, and cleans up its socket path on drop.

use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use glyph_port::{
    decode_request, encode_line, ControlCommand, ControlRequest, ControlResponse, WmEvent,
    CONTROL_VERSION,
};
use glyph_wm::WmState;

const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_millis(500);
const ACCEPT_POLL_SLEEP: Duration = Duration::from_millis(15);
const MAX_LINE_BYTES: usize = 64 * 1024;
const SUB_QUEUE_CAP: usize = 256;
const MAX_CONCURRENT_CLIENTS: usize = 32;

/// One decoded [`ControlRequest`] awaiting execution on the host event loop.
pub struct PendingControlRequest {
    pub request: ControlRequest,
    pub reply_tx: mpsc::Sender<ControlResponse>,
}

impl PendingControlRequest {
    /// Send the completed [`ControlResponse`] back to the waiting client thread.
    pub fn respond(self, response: ControlResponse) {
        let _ = self.reply_tx.send(response);
    }
}

/// Threaded Unix-socket `ControlPort` server with automatic socket cleanup on drop.
pub struct ControlServer {
    socket_path: PathBuf,
    bound_inode: Option<(u64, u64)>,
    shutdown: Arc<AtomicBool>,
    requests_rx: mpsc::Receiver<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::SyncSender<String>>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// Bind a Unix-domain socket at `socket_path` and start accepting NDJSON control clients.
    pub fn bind(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed creating control socket parent dir {}: {e}",
                        parent.display()
                    )
                })?;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        match std::fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(format!(
                        "refusing to replace non-socket path at {}",
                        socket_path.display()
                    ));
                }
                match UnixStream::connect(&socket_path) {
                    Ok(_) => {
                        return Err(format!(
                            "control socket already has an active listener at {}",
                            socket_path.display()
                        ));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::ConnectionRefused | ErrorKind::NotFound
                        ) =>
                    {
                        std::fs::remove_file(&socket_path).map_err(|rm| {
                            format!(
                                "failed removing stale control socket {}: {rm}",
                                socket_path.display()
                            )
                        })?;
                    }
                    Err(e) => {
                        return Err(format!(
                            "refusing to unlink control socket {} (probe error: {e})",
                            socket_path.display()
                        ));
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "failed inspecting control socket path {}: {e}",
                    socket_path.display()
                ));
            }
        }

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed binding control socket {}: {e}",
                socket_path.display()
            )
        })?;
        if let Err(e) =
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&socket_path);
            return Err(format!(
                "failed setting 0o600 permissions on control socket {}: {e}",
                socket_path.display()
            ));
        }
        let bound_inode = std::fs::symlink_metadata(&socket_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed setting control listener nonblocking: {e}"))?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new(AtomicUsize::new(0));
        let (requests_tx, requests_rx) = mpsc::channel::<PendingControlRequest>();
        let subscribers: Arc<Mutex<Vec<mpsc::SyncSender<String>>>> =
            Arc::new(Mutex::new(Vec::new()));

        let shutdown_bg = Arc::clone(&shutdown);
        let subs_bg = Arc::clone(&subscribers);
        let accept_thread = thread::Builder::new()
            .name("glyph-host-control-accept".to_owned())
            .spawn(move || {
                accept_loop(
                    listener,
                    shutdown_bg,
                    active_clients,
                    requests_tx,
                    subs_bg,
                    wake,
                );
            })
            .map_err(|e| format!("failed spawning control accept thread: {e}"))?;

        log::info!(
            "glyph-host: ControlPort listening on {}",
            socket_path.display()
        );

        Ok(Self {
            socket_path,
            bound_inode,
            shutdown,
            requests_rx,
            subscribers,
            accept_thread: Some(accept_thread),
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Non-blockingly drain all pending control requests queued since the last drain.
    pub fn drain_requests(&self) -> Vec<PendingControlRequest> {
        let mut out = Vec::new();
        while let Ok(req) = self.requests_rx.try_recv() {
            out.push(req);
        }
        out
    }

    /// Block for one pending request (useful for dedicated responders and unit tests).
    pub fn recv_request(&self) -> Result<PendingControlRequest, mpsc::RecvError> {
        self.requests_rx.recv()
    }

    /// Broadcast one [`WmEvent`] to all active `SubscribeEvents` clients, pruning closed or full streams.
    pub fn broadcast_event(&self, event: &WmEvent) {
        let Ok(line) = encode_line(event) else {
            return;
        };
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        subs.retain(|tx| tx.try_send(line.clone()).is_ok());
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Drop all event subscriber channels so streaming client threads exit promptly.
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.clear();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Some(expected) = self.bound_inode {
            if let Ok(meta) = std::fs::symlink_metadata(&self.socket_path) {
                if (meta.dev(), meta.ino()) == expected {
                    let _ = std::fs::remove_file(&self.socket_path);
                }
            }
        }
    }
}

fn accept_loop(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    active_clients: Arc<AtomicUsize>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::SyncSender<String>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if active_clients.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CLIENTS {
                    active_clients.fetch_sub(1, Ordering::AcqRel);
                    let mut s = stream;
                    let _ = write_response(
                        &mut s,
                        &ControlResponse::err(0, "too many concurrent control clients"),
                    );
                    continue;
                }
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));
                let req_tx = requests_tx.clone();
                let subs = Arc::clone(&subscribers);
                let wake_client = Arc::clone(&wake);
                let shutdown_client = Arc::clone(&shutdown);
                let clients_counter = Arc::clone(&active_clients);
                if thread::Builder::new()
                    .name("glyph-host-control-client".to_owned())
                    .spawn(move || {
                        handle_client(stream, shutdown_client, req_tx, subs, wake_client);
                        clients_counter.fetch_sub(1, Ordering::AcqRel);
                    })
                    .is_err()
                {
                    active_clients.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
            Err(_) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(ACCEPT_POLL_SLEEP);
            }
        }
    }
}

enum LineRead {
    Line(String),
    Eof,
    Timeout,
    TooLong,
    Err,
}

fn read_line_persistent<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> LineRead {
    loop {
        if buf.len() > max_bytes {
            buf.clear();
            return LineRead::TooLong;
        }
        let avail = match reader.fill_buf() {
            Ok(&[]) => {
                if buf.is_empty() {
                    return LineRead::Eof;
                }
                let raw = std::mem::take(buf);
                return match String::from_utf8(raw) {
                    Ok(s) => LineRead::Line(s),
                    Err(_) => LineRead::Err,
                };
            }
            Ok(slice) => slice,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return LineRead::Timeout;
            }
            Err(_) => return LineRead::Err,
        };
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                buf.clear();
                return LineRead::TooLong;
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            let raw = std::mem::take(buf);
            return match String::from_utf8(raw) {
                Ok(s) => LineRead::Line(s),
                Err(_) => LineRead::Err,
            };
        }
        let n = avail.len();
        if buf.len().saturating_add(n) > max_bytes {
            reader.consume(n);
            buf.clear();
            return LineRead::TooLong;
        }
        buf.extend_from_slice(avail);
        reader.consume(n);
    }
}

fn handle_client(
    mut stream: UnixStream,
    shutdown: Arc<AtomicBool>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::SyncSender<String>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line_buf: Vec<u8> = Vec::new();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let line = match read_line_persistent(&mut reader, &mut line_buf, MAX_LINE_BYTES) {
            LineRead::Line(s) => s,
            LineRead::Eof => break,
            LineRead::Timeout => continue,
            LineRead::TooLong => {
                let _ = write_response(
                    &mut stream,
                    &ControlResponse::err(0, "control request exceeds maximum line length"),
                );
                break;
            }
            LineRead::Err => break,
        };
        if line.trim().is_empty() {
            continue;
        }

        let request = match decode_request(&line) {
            Ok(req) => req,
            Err(err) => {
                let resp = ControlResponse::err(0, format!("invalid control request: {err}"));
                if write_response(&mut stream, &resp).is_err() {
                    break;
                }
                continue;
            }
        };

        if matches!(request.command, ControlCommand::SubscribeEvents) {
            let ack = ControlResponse::ok(
                request.id,
                serde_json::json!({
                    "subscribed": true,
                    "version": CONTROL_VERSION,
                }),
            );
            if write_response(&mut stream, &ack).is_err() {
                break;
            }
            let (ev_tx, ev_rx) = mpsc::sync_channel::<String>(SUB_QUEUE_CAP);
            {
                let Ok(mut guard) = subscribers.lock() else {
                    break;
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                guard.push(ev_tx);
            }
            // Drop our Arc<Mutex<Vec<...>>> before waiting so ControlServer::drop closes ev_rx cleanly.
            drop(subscribers);
            loop {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                match ev_rx.recv_timeout(CLIENT_IO_TIMEOUT) {
                    Ok(ev_line) => {
                        if stream.write_all(ev_line.as_bytes()).is_err() || stream.flush().is_err()
                        {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            break;
        }

        let req_id = request.id;
        let (reply_tx, reply_rx) = mpsc::channel::<ControlResponse>();
        if requests_tx
            .send(PendingControlRequest { request, reply_tx })
            .is_err()
        {
            let _ = write_response(
                &mut stream,
                &ControlResponse::err(req_id, "host shutting down"),
            );
            break;
        }
        wake();

        let response = match reply_rx.recv_timeout(REQUEST_REPLY_TIMEOUT) {
            Ok(resp) => resp,
            Err(_) => ControlResponse::err(req_id, "host timed out handling control request"),
        };
        if write_response(&mut stream, &response).is_err() {
            break;
        }
    }
}

fn write_response(stream: &mut UnixStream, resp: &ControlResponse) -> std::io::Result<()> {
    let encoded = encode_line(resp).map_err(std::io::Error::other)?;
    stream.write_all(encoded.as_bytes())?;
    stream.flush()
}

/// Handle pure-WM `ControlCommand`s (`Ping`, `Snapshot`, `Dispatch`) against `wm`.
/// Returns `None` for host-level commands (`SpawnTerminal`, `SpawnRepoScene`, `SubscribeEvents`).
pub fn handle_wm_control(wm: &mut WmState, req: &ControlRequest) -> Option<ControlResponse> {
    match &req.command {
        ControlCommand::Ping => Some(ControlResponse::ok(
            req.id,
            serde_json::json!({
                "pong": true,
                "version": CONTROL_VERSION,
            }),
        )),
        ControlCommand::Snapshot => match serde_json::to_value(wm.snapshot()) {
            Ok(val) => Some(ControlResponse::ok(req.id, val)),
            Err(e) => Some(ControlResponse::err(
                req.id,
                format!("snapshot serialize failed: {e}"),
            )),
        },
        ControlCommand::Dispatch { action } => {
            wm.dispatch(action.clone());
            Some(ControlResponse::ok(
                req.id,
                serde_json::json!({
                    "dispatched": true,
                    "projection": wm.projection,
                }),
            ))
        }
        ControlCommand::SpawnTerminal { .. }
        | ControlCommand::SpawnRepoScene { .. }
        | ControlCommand::ListPorts
        | ControlCommand::SpawnApp { .. }
        | ControlCommand::SpawnRemoteTty { .. }
        | ControlCommand::ConnectRemoteStream { .. }
        | ControlCommand::Inspect
        | ControlCommand::ListApps
        | ControlCommand::KillApp { .. }
        | ControlCommand::RefreshAppCache
        | ControlCommand::QueryAdapter { .. }
        | ControlCommand::SubscribeEvents => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use glyph_port::decode_response;
    use glyph_wm::{CameraProjection, OutputId, WmAction, WmSnapshot};

    use super::*;

    fn temp_socket_path(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        PathBuf::from(format!(
            "/tmp/glyph-host-ctrl-{}-{}-{n}.sock",
            label,
            std::process::id()
        ))
    }

    fn send_and_read(
        writer: &mut UnixStream,
        reader: &mut BufReader<UnixStream>,
        req: &ControlRequest,
    ) -> ControlResponse {
        let line = encode_line(req).expect("encode request");
        writer.write_all(line.as_bytes()).expect("write request");
        writer.flush().expect("flush request");

        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).expect("read response");
        decode_response(&resp_line).expect("decode response")
    }

    #[test]
    fn control_server_ping_snapshot_dispatch_events_and_cleanup() {
        let sock_path = temp_socket_path("full");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_count_bg = Arc::clone(&wake_count);
        let wake = Arc::new(move || {
            wake_count_bg.fetch_add(1, Ordering::SeqCst);
        });

        let server = ControlServer::bind(&sock_path, wake).expect("bind control socket");
        assert!(sock_path.exists(), "socket file must exist while bound");

        let responder = thread::spawn(move || {
            let mut wm = WmState::new();
            let (out_id, _ws_id) = wm.add_output("test-out", (1600.0, 1000.0), 1.0);
            for _ in 0..4 {
                let pending = server.recv_request().expect("receive control request");
                let resp = handle_wm_control(&mut wm, &pending.request)
                    .unwrap_or_else(|| ControlResponse::err(pending.request.id, "unhandled"));
                let projection_after = wm.projection;
                let was_dispatch =
                    matches!(pending.request.command, ControlCommand::Dispatch { .. });
                pending.respond(resp);
                if was_dispatch {
                    server.broadcast_event(&WmEvent::ProjectionChanged {
                        output: out_id,
                        projection: projection_after,
                    });
                }
            }
            server
        });

        // Event subscriber connection
        let mut sub_stream = UnixStream::connect(&sock_path).expect("connect subscriber");
        let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub stream"));
        let sub_resp = send_and_read(
            &mut sub_stream,
            &mut sub_reader,
            &ControlRequest {
                id: 100,
                command: ControlCommand::SubscribeEvents,
            },
        );
        assert!(sub_resp.ok);

        // Request/response client connection
        let mut client = UnixStream::connect(&sock_path).expect("connect client");
        let mut reader = BufReader::new(client.try_clone().expect("clone client stream"));

        // 1. Ping
        let ping_resp = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 1,
                command: ControlCommand::Ping,
            },
        );
        assert!(ping_resp.ok);
        assert_eq!(
            ping_resp.result.as_ref().and_then(|v| v.get("pong")),
            Some(&serde_json::Value::Bool(true))
        );

        // 2. Snapshot (initial Ortho)
        let snap1 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 2,
                command: ControlCommand::Snapshot,
            },
        );
        assert!(snap1.ok);
        let parsed1: WmSnapshot =
            serde_json::from_value(snap1.result.expect("snapshot payload")).expect("WmSnapshot");
        assert_eq!(parsed1.projection, CameraProjection::Ortho);
        assert_eq!(parsed1.outputs.len(), 1);

        // 3. Dispatch ToggleProjection
        let disp = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 3,
                command: ControlCommand::Dispatch {
                    action: WmAction::ToggleProjection,
                },
            },
        );
        assert!(disp.ok);

        // Subscriber receives ProjectionChanged event pushed by broadcast_event.
        let mut ev_line = String::new();
        sub_reader.read_line(&mut ev_line).expect("read WmEvent");
        let ev: WmEvent = serde_json::from_str(ev_line.trim()).expect("parse WmEvent");
        assert_eq!(
            ev,
            WmEvent::ProjectionChanged {
                output: OutputId(1),
                projection: CameraProjection::Perspective,
            }
        );

        // 4. Snapshot reflects Perspective after Dispatch
        let snap2 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 4,
                command: ControlCommand::Snapshot,
            },
        );
        assert!(snap2.ok);
        let parsed2: WmSnapshot =
            serde_json::from_value(snap2.result.expect("snapshot2")).expect("WmSnapshot");
        assert_eq!(parsed2.projection, CameraProjection::Perspective);

        // Invalid JSON yields clean error response without dropping connection.
        client
            .write_all(b"{malformed json}\n")
            .expect("write malformed");
        client.flush().expect("flush malformed");
        let mut err_line = String::new();
        reader.read_line(&mut err_line).expect("read err");
        let err_resp = decode_response(&err_line).expect("decode err");
        assert!(!err_resp.ok);
        assert!(err_resp.error.is_some());

        assert!(wake_count.load(Ordering::SeqCst) >= 4);

        drop(client);
        drop(reader);
        drop(sub_stream);
        drop(sub_reader);
        let server = responder.join().expect("responder join");

        // Dropping ControlServer removes its Unix socket path cleanly.
        drop(server);
        assert!(
            !sock_path.exists(),
            "socket path {} must be removed on Drop",
            sock_path.display()
        );
    }

    #[test]
    fn bind_refuses_regular_file_and_active_socket_and_enforces_0600_mode() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            % 1_000_000;
        let dir = PathBuf::from(format!("/tmp/ghcs-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let reg = dir.join("not-a-socket.txt");
        std::fs::write(&reg, b"keep me").expect("write");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        assert!(
            ControlServer::bind(&reg, Arc::clone(&wake)).is_err(),
            "must refuse to overwrite a regular file"
        );
        assert_eq!(std::fs::read(&reg).expect("still there"), b"keep me");

        let sock = dir.join("live.sock");
        let s1 = ControlServer::bind(&sock, Arc::clone(&wake)).expect("bind s1");
        let mode = std::fs::symlink_metadata(&sock)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "socket must be 0600");
        assert!(
            ControlServer::bind(&sock, Arc::clone(&wake)).is_err(),
            "must refuse to steal an active socket"
        );
        drop(s1);
        assert!(!sock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
