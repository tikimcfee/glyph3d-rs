//! Background Unix-socket newline-delimited JSON `ControlPort` server.
//!
//! Routes [`ControlRequest`]s into the host event loop via channel + wake callback,
//! streams [`WmEvent`]s to `SubscribeEvents` clients, and cleans up its socket path on drop.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use glyph_port::{
    decode_request, encode_line, ControlCommand, ControlRequest, ControlResponse, WmEvent,
    CONTROL_VERSION,
};
use glyph_wm::WmState;

const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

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
    shutdown: Arc<AtomicBool>,
    requests_rx: mpsc::Receiver<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>>,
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
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed creating control socket parent dir {}: {e}",
                        parent.display()
                    )
                })?;
            }
        }
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "failed binding control socket {}: {e}",
                socket_path.display()
            )
        })?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let (requests_tx, requests_rx) = mpsc::channel::<PendingControlRequest>();
        let subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>> = Arc::new(Mutex::new(Vec::new()));

        let shutdown_bg = Arc::clone(&shutdown);
        let subs_bg = Arc::clone(&subscribers);
        let accept_thread = thread::Builder::new()
            .name("glyph-host-control-accept".to_owned())
            .spawn(move || {
                accept_loop(listener, shutdown_bg, requests_tx, subs_bg, wake);
            })
            .map_err(|e| format!("failed spawning control accept thread: {e}"))?;

        log::info!(
            "glyph-host: ControlPort listening on {}",
            socket_path.display()
        );

        Ok(Self {
            socket_path,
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

    /// Broadcast one [`WmEvent`] to all active `SubscribeEvents` clients, pruning closed streams.
    pub fn broadcast_event(&self, event: &WmEvent) {
        let Ok(line) = encode_line(event) else {
            return;
        };
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        subs.retain(|tx| tx.send(line.clone()).is_ok());
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Drop all event subscriber channels so streaming client threads exit promptly.
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.clear();
        }
        // Wake the blocking `accept()` call without polling/sleeping.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn accept_loop(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        let req_tx = requests_tx.clone();
        let subs = Arc::clone(&subscribers);
        let wake_client = Arc::clone(&wake);
        let shutdown_client = Arc::clone(&shutdown);
        let _ = thread::Builder::new()
            .name("glyph-host-control-client".to_owned())
            .spawn(move || {
                handle_client(stream, shutdown_client, req_tx, subs, wake_client);
            });
    }
}

fn handle_client(
    mut stream: UnixStream,
    shutdown: Arc<AtomicBool>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<mpsc::Sender<String>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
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
            let (ev_tx, ev_rx) = mpsc::channel::<String>();
            if let Ok(mut guard) = subscribers.lock() {
                guard.push(ev_tx);
            }
            while let Ok(ev_line) = ev_rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if stream.write_all(ev_line.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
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
}
