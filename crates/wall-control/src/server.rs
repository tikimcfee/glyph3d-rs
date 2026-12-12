//! Control socket server owned by the native wall window.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use local_sock::{
    run_accept_loop, AcceptConfig, AcceptHandler, AcceptLoopHandle, BindError, BindOptions,
    BoundSocket, ClientSlotGuard, LockOptions,
};

use crate::paths::{current_uid, Target};
use crate::wire::{read_request_line, write_reply_frame, Error, InboundLine, MAX_REQUEST_BYTES};

/// Maximum number of concurrent local `wallctl` / control-socket client threads.
const MAX_CONCURRENT_CLIENTS: usize = 64;

/// Callback invoked on a background connection thread each time a new [`Request`] is
/// queued for the wall's main thread (matches `Arc<dyn Fn() + Send + Sync>` in `native`).
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// One-shot reply sender paired with an inbound [`Request`].
#[derive(Debug)]
pub struct Responder {
    tx: SyncSender<String>,
}

impl Responder {
    /// Send `reply_text` back to the waiting client. Returns `true` if the client
    /// connection was still waiting for the reply.
    pub fn send(self, reply_text: impl Into<String>) -> bool {
        self.tx.send(reply_text.into()).is_ok()
    }
}

/// One verb line received from a local client, paired with its one-shot reply channel.
#[derive(Debug)]
pub struct Request {
    line: String,
    responder: Responder,
}

impl Request {
    /// Borrow the single-line command sent by the client (without trailing `\r` or `\n`).
    pub fn line(&self) -> &str {
        &self.line
    }

    /// Split this request into its owned command `String` and one-shot [`Responder`].
    pub fn into_parts(self) -> (String, Responder) {
        (self.line, self.responder)
    }

    /// Send `reply_text` back to the waiting client (`"ERR: ..."` for refusals).
    /// Returns `true` if the client was still connected to receive it.
    pub fn reply(self, reply_text: impl Into<String>) -> bool {
        self.responder.send(reply_text)
    }
}

/// Builder configuring a [`Server`] before binding its Unix domain socket.
pub struct ServerBuilder {
    target: Target,
    wake: Option<WakeFn>,
    expected_uid: u32,
}

impl ServerBuilder {
    /// Start building a server for `target`, requiring peers to match [`current_uid`].
    pub fn new(target: Target) -> Self {
        ServerBuilder {
            target,
            wake: None,
            expected_uid: current_uid(),
        }
    }

    /// Set the wake callback called after each [`Request`] is queued onto [`Server::requests`].
    pub fn wake(mut self, wake: WakeFn) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Override the peer UID required on incoming connections (defaults to [`current_uid`];
    /// exposed so tests can exercise live foreign-UID refusal without root).
    pub fn expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = uid;
        self
    }

    /// Bind the control socket (taking over a dead stale socket if present, or refusing
    /// if a live wall already listens there) and start the accept thread.
    pub fn bind(self) -> Result<Server, Error> {
        let socket_path = self.target.resolve_socket().map_err(Error::InvalidTarget)?;
        let namespace = self.target.namespace_name().map(str::to_string);
        let mut bound = BoundSocket::bind_private(
            &socket_path,
            BindOptions {
                owner_uid: current_uid(),
                lock: LockOptions::wall_compat(),
                probe_timeout: Duration::from_secs(1),
            },
        )
        .map_err(|err| map_bind_error(err, namespace.as_deref()))?;
        let listener = bound
            .take_listener()
            .ok_or_else(|| Error::Io(std::io::Error::other("bound socket missing listener")))?;

        let (accept_handle, accept_state) = AcceptLoopHandle::pair().map_err(Error::Io)?;
        let shutdown = accept_handle.shutdown_flag();
        let (req_tx, req_rx) = mpsc::channel::<Request>();
        let wake = self.wake.unwrap_or_else(|| Arc::new(|| {}));
        let expected_uid = self.expected_uid;

        let accept_thread = thread::Builder::new()
            .name("wall-control-accept".into())
            .spawn(move || {
                let mut handler = WallAcceptHandler {
                    req_tx,
                    wake,
                    shutdown,
                    clients: Vec::new(),
                };
                run_accept_loop(
                    listener,
                    accept_state,
                    AcceptConfig {
                        expected_uid,
                        max_clients: Some(MAX_CONCURRENT_CLIENTS),
                        nonblocking_streams: false,
                    },
                    &mut handler,
                );
            })
            .map_err(Error::Io)?;

        Ok(Server {
            req_rx,
            accept_handle,
            accept_thread: Some(accept_thread),
            bound,
        })
    }
}

fn map_bind_error(err: BindError, namespace: Option<&str>) -> Error {
    match err {
        BindError::UnsafeParent(source) | BindError::Io(source) => Error::Io(source),
        BindError::NotASocket(path) => Error::NotASocket(path),
        BindError::AlreadyRunning { path } => Error::AlreadyRunning {
            path,
            namespace: namespace.map(str::to_string),
        },
        BindError::Lock { path, source } => Error::Lock { path, source },
    }
}

struct WallAcceptHandler {
    req_tx: Sender<Request>,
    wake: WakeFn,
    shutdown: Arc<AtomicBool>,
    clients: Vec<JoinHandle<()>>,
}

impl AcceptHandler for WallAcceptHandler {
    fn on_accept(&mut self, stream: UnixStream, slot: ClientSlotGuard) {
        // On macOS/BSD, accepted streams can inherit O_NONBLOCK from the non-blocking listener.
        let _ = stream.set_nonblocking(false);
        let tx = self.req_tx.clone();
        let wake_clone = Arc::clone(&self.wake);
        let shutdown_clone = Arc::clone(&self.shutdown);
        if let Ok(handle) = thread::Builder::new()
            .name("wall-control-client".into())
            .spawn(move || handle_client(stream, tx, wake_clone, shutdown_clone, slot))
        {
            self.clients.push(handle);
        }
    }

    fn on_overflow(&mut self, mut stream: UnixStream) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
        let _ = write_reply_frame(&mut stream, "ERR: too many control clients");
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    fn on_warn(&mut self, msg: &str) {
        eprintln!("wall-control: {msg}");
    }

    fn on_reap(&mut self) {
        let mut idx = 0;
        while idx < self.clients.len() {
            if self.clients[idx].is_finished() {
                let finished = self.clients.swap_remove(idx);
                let _ = finished.join();
            } else {
                idx += 1;
            }
        }
    }
}

fn handle_client(
    stream: UnixStream,
    req_tx: Sender<Request>,
    wake: WakeFn,
    shutdown: Arc<AtomicBool>,
    _slot: ClientSlotGuard,
) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match read_request_line(&mut reader) {
            Ok(InboundLine::Eof) | Err(_) => break,
            Ok(InboundLine::TooLong) => {
                let msg = format!("ERR: command line exceeds {MAX_REQUEST_BYTES} bytes");
                let _ = write_reply_frame(&mut writer, &msg);
                break;
            }
            Ok(InboundLine::InvalidUtf8) => {
                let _ = write_reply_frame(&mut writer, "ERR: command line is not valid UTF-8");
                break;
            }
            Ok(InboundLine::Line(line)) => {
                let (reply_tx, reply_rx) = mpsc::sync_channel::<String>(1);
                let req = Request {
                    line,
                    responder: Responder { tx: reply_tx },
                };
                if req_tx.send(req).is_err() {
                    break;
                }
                wake();
                let Ok(reply_text) = reply_rx.recv() else {
                    break;
                };
                if write_reply_frame(&mut writer, &reply_text).is_err() {
                    break;
                }
            }
        }
    }
}

/// Local Unix-socket control server owned by the wall application.
///
/// It holds its namespace by the advisory lock beside the socket (`<socket>.lock`) for as
/// long as it lives. Dropping it wakes the `poll(2)` accept loop via its shutdown self-pipe
/// with zero sleep, joins the accept thread, unlinks the socket only if its `(dev, ino)`
/// still matches what this server bound, and releases the lock afterwards.
pub struct Server {
    req_rx: Receiver<Request>,
    accept_handle: AcceptLoopHandle,
    accept_thread: Option<JoinHandle<()>>,
    /// Dropped after `Server::drop` joins `accept_thread`: unlinks the socket iff `(dev, ino)`
    /// still matches, then releases `<socket>.lock`.
    bound: BoundSocket,
}

impl Server {
    /// Bind the control socket for `target` and call `wake` whenever a new [`Request`]
    /// arrives on [`Self::requests`].
    pub fn bind(target: &Target, wake: WakeFn) -> Result<Self, Error> {
        ServerBuilder::new(target.clone()).wake(wake).bind()
    }

    /// Bind the control socket for `target` without a wake callback.
    pub fn bind_without_wake(target: &Target) -> Result<Self, Error> {
        ServerBuilder::new(target.clone()).bind()
    }

    /// Construct a [`ServerBuilder`] for `target`.
    pub fn builder(target: Target) -> ServerBuilder {
        ServerBuilder::new(target)
    }

    /// Resolved filesystem path of the bound Unix domain socket.
    pub fn socket_path(&self) -> &Path {
        self.bound.path()
    }

    /// Returns `true` while the accept thread is still running.
    pub fn is_accepting(&self) -> bool {
        self.accept_handle.is_alive()
    }

    /// Channel receiver yielding inbound [`Request`] items in arrival order.
    pub fn requests(&self) -> &Receiver<Request> {
        &self.req_rx
    }

    /// Non-blocking poll returning the next queued [`Request`], if any.
    pub fn try_recv(&self) -> Option<Request> {
        self.accept_handle.rearm_if_paused();
        self.req_rx.try_recv().ok()
    }

    /// Block until the next [`Request`] arrives or all senders close.
    pub fn recv(&self) -> Result<Request, RecvError> {
        self.accept_handle.rearm_if_paused();
        self.req_rx.recv()
    }

    /// Block up to `timeout` waiting for the next [`Request`].
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Request, RecvTimeoutError> {
        self.accept_handle.rearm_if_paused();
        self.req_rx.recv_timeout(timeout)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.accept_handle.signal_shutdown();
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::PathBuf;

    #[test]
    fn bind_refuses_non_socket_without_creating_lock_file() {
        let dir = PathBuf::from(format!("/tmp/g3d-wc-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let target = Target::namespace_in(&dir, "regfile");
        let sock_path = target.resolve_socket().unwrap();
        std::fs::write(&sock_path, b"not-a-socket").unwrap();

        let err = match Server::bind_without_wake(&target) {
            Ok(_) => panic!("non-socket path must be refused"),
            Err(err) => err,
        };
        assert!(matches!(err, Error::NotASocket(_)), "got {err:?}");
        assert!(!local_sock::lock_file_path(&sock_path).exists());
        assert_eq!(std::fs::read(&sock_path).unwrap(), b"not-a-socket");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
