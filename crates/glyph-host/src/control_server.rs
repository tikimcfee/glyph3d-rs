//! Background Unix-socket newline-delimited JSON `ControlPort` server.
//!
//! Routes [`ControlRequest`]s into the host event loop via channel + wake callback,
//! streams [`WmEvent`]s to `SubscribeEvents` clients, and cleans up its socket path on drop.
//!
//! All I/O waits use `poll(2)` with a non-blocking `O_CLOEXEC` self-pipe for instant shutdown
//! and subscriber notification (zero polling timers, zero sleep loops). Every incoming peer is
//! verified against the expected UID (`SO_PEERCRED` on Linux, `getpeereid` on macOS/BSD), and
//! binding is serialized by an advisory `flock` on `<socket>.lock`.

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glyph_port::control::{MAX_CONTROL_LINE_BYTES, MAX_CONTROL_RESPONSE_BYTES};
use glyph_port::{
    decode_request, encode_line, ControlCommand, ControlRequest, ControlResponse, WmEvent,
    CONTROL_VERSION,
};
use glyph_wm::WmState;
use local_sock::{
    current_euid, drain_fd, run_accept_loop, signal_fd, AcceptConfig, AcceptHandler,
    AcceptLoopHandle, BindOptions, BoundSocket, ClientSlotGuard, SelfPipe,
};

const REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a stalled socket write into a non-reading client (syscall bound, not a timer).
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum inbound NDJSON line length (1 MiB, accommodating inline WGSL shaders and config patches).
pub const MAX_LINE_BYTES: usize = MAX_CONTROL_LINE_BYTES;
/// Maximum outbound serialized NDJSON reply length (16 MiB).
pub const MAX_REPLY_BYTES: usize = MAX_CONTROL_RESPONSE_BYTES;
const SUB_QUEUE_CAP: usize = 256;
const MAX_CONCURRENT_CLIENTS: usize = 32;

static NEXT_SUBSCRIBER_ID: AtomicU64 = AtomicU64::new(1);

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

struct SubscriberEntry {
    id: u64,
    tx: mpsc::SyncSender<String>,
    wake_wr: OwnedFd,
}

/// Removes a `SubscribeEvents` entry immediately when its client thread exits (even while idle
/// with zero `broadcast_event` calls) so `OwnedFd`s never leak.
struct SubscriberGuard {
    id: u64,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)]
    on_prune: Option<mpsc::Sender<()>>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.subscribers.lock() {
            guard.retain(|sub| sub.id != self.id);
        }
        #[cfg(test)]
        if let Some(tx) = &self.on_prune {
            let _ = tx.send(());
        }
    }
}

/// Threaded Unix-socket `ControlPort` server with automatic socket cleanup on drop.
pub struct ControlServer {
    accept_handle: AcceptLoopHandle,
    requests_rx: Option<mpsc::Receiver<PendingControlRequest>>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)]
    sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    /// Tests hear each time a client's thread has finished with a request
    /// ([`ClientContext::end_request`]): a client cannot see that from its side of the socket.
    #[cfg(test)]
    idle_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
    /// Dropped last (after `Drop` joins `accept_thread`): unlinks `socket_path` iff `(dev, ino)`
    /// matches, then releases the advisory `<socket>.lock` `flock`.
    _bound: BoundSocket,
}

impl ControlServer {
    /// Bind a Unix-domain socket at `socket_path` and start accepting NDJSON control clients
    /// belonging to the current effective UID (`geteuid()`).
    pub fn bind(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        Self::bind_with_expected_uid(socket_path, wake, current_euid())
    }

    /// Bind a Unix-domain socket at `socket_path` requiring every peer's UID to match
    /// `expected_uid` (crate-internal so unit tests can verify foreign-UID rejection without root).
    pub(crate) fn bind_with_expected_uid(
        socket_path: impl AsRef<Path>,
        wake: Arc<dyn Fn() + Send + Sync>,
        expected_uid: u32,
    ) -> Result<Self, String> {
        let mut bound = BoundSocket::bind_private(socket_path.as_ref(), BindOptions::default())
            .map_err(|e| format!("failed binding control socket: {e}"))?;
        let listener = bound
            .take_listener()
            .ok_or_else(|| "bound control socket missing listener".to_owned())?;
        let (accept_handle, accept_state) = AcceptLoopHandle::pair()
            .map_err(|e| format!("failed creating control accept pipes: {e}"))?;

        let (requests_tx, requests_rx) = mpsc::channel::<PendingControlRequest>();
        let subscribers: Arc<Mutex<Vec<SubscriberEntry>>> = Arc::new(Mutex::new(Vec::new()));
        #[cfg(test)]
        let sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>> = Arc::new(Mutex::new(None));
        #[cfg(test)]
        let idle_tx: Arc<Mutex<Option<mpsc::Sender<()>>>> = Arc::new(Mutex::new(None));

        let shutdown = accept_handle.shutdown_flag();
        let shutdown_rd = accept_handle.shutdown_rd();
        let subs_bg = Arc::clone(&subscribers);
        #[cfg(test)]
        let prune_bg = Arc::clone(&sub_prune_tx);
        #[cfg(test)]
        let idle_bg = Arc::clone(&idle_tx);
        let accept_thread = thread::Builder::new()
            .name("glyph-host-control-accept".to_owned())
            .spawn(move || {
                let mut handler = ControlAcceptHandler {
                    shutdown: Arc::clone(&shutdown),
                    shutdown_rd,
                    requests_tx,
                    subscribers: subs_bg,
                    #[cfg(test)]
                    sub_prune_tx: prune_bg,
                    #[cfg(test)]
                    idle_tx: idle_bg,
                    wake,
                    clients: Vec::new(),
                    activity: Arc::new(AtomicU64::new(0)),
                };
                run_accept_loop(
                    listener,
                    accept_state,
                    AcceptConfig {
                        expected_uid,
                        max_clients: Some(MAX_CONCURRENT_CLIENTS),
                        nonblocking_streams: true,
                    },
                    &mut handler,
                );
                // Only join client threads when `ControlServer::drop` has signalled shutdown (so a
                // fatal listener error never blocks inside `join()` waiting on long-lived
                // subscribers).
                if shutdown.load(Ordering::Acquire) {
                    for (handle, _) in handler.clients.drain(..) {
                        let _ = handle.join();
                    }
                }
            })
            .map_err(|e| format!("failed spawning control accept thread: {e}"))?;

        log::info!(
            "glyph-host: ControlPort listening on {}",
            bound.path().display()
        );

        Ok(Self {
            accept_handle,
            requests_rx: Some(requests_rx),
            subscribers,
            #[cfg(test)]
            sub_prune_tx,
            #[cfg(test)]
            idle_tx,
            accept_thread: Some(accept_thread),
            _bound: bound,
        })
    }

    /// Bound Unix socket path of this `ControlPort` server.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        self._bound.path()
    }

    /// Non-blockingly drain all pending control requests queued since the last drain.
    pub fn drain_requests(&self) -> Vec<PendingControlRequest> {
        self.accept_handle.rearm_if_paused();
        let mut out = Vec::new();
        if let Some(rx) = self.requests_rx.as_ref() {
            while let Ok(req) = rx.try_recv() {
                out.push(req);
            }
        }
        out
    }

    /// Broadcast one [`WmEvent`] to all active `SubscribeEvents` clients, waking each client's
    /// `poll(2)` loop immediately and pruning closed or full streams.
    pub fn broadcast_event(&self, event: &WmEvent) {
        self.accept_handle.rearm_if_paused();
        let Ok(line) = encode_line(event) else {
            return;
        };
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        subs.retain(|sub| {
            if sub.tx.try_send(line.clone()).is_ok() {
                signal_fd(sub.wake_wr.as_raw_fd());
                true
            } else {
                false
            }
        });
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.accept_handle.signal_shutdown();
        // Wake and drop all event subscriber channels so streaming client threads exit promptly.
        if let Ok(mut subs) = self.subscribers.lock() {
            for sub in subs.drain(..) {
                signal_fd(sub.wake_wr.as_raw_fd());
            }
        }
        // Drop `requests_rx` BEFORE joining `accept_thread` so any client thread that just sent a
        // request (or attempts to send one) observes `Disconnected` immediately instead of waiting
        // up to `REQUEST_REPLY_TIMEOUT` (10 s).
        drop(self.requests_rx.take());
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

/// What the accept thread knows of one client's connection: enough to end the one that has
/// been idle longest when a new client finds every slot taken. Connections cost a client
/// nothing to open and leave open, and there are `MAX_CONCURRENT_CLIENTS` slots.
struct ClientState {
    /// A second handle on the connection. Shutting it down ends the client's thread.
    stream: UnixStream,
    /// [`CLIENT_IDLE`], [`CLIENT_BUSY`] (a request of it is being served: not ended until that
    /// is answered) or [`CLIENT_ENDING`] (the accept thread is ending it). Both threads leave
    /// idle by compare-and-swap, so exactly one of them does: a request is either served to
    /// its answer or never started, and the accept thread never waits on one in flight.
    phase: AtomicU8,
    /// It asked for the event stream, which is meant to stay open: ended only when every
    /// client that could be is one.
    subscriber: AtomicBool,
    /// The server's activity count when it last finished a request (or connected).
    last_active: AtomicU64,
}

const CLIENT_IDLE: u8 = 0;
const CLIENT_BUSY: u8 = 1;
const CLIENT_ENDING: u8 = 2;

struct ControlAcceptHandler {
    shutdown: Arc<AtomicBool>,
    shutdown_rd: Arc<OwnedFd>,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)]
    sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    #[cfg(test)]
    idle_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    clients: Vec<(JoinHandle<()>, Arc<ClientState>)>,
    /// Counts requests answered and connections made, to order the clients by when each was
    /// last active.
    activity: Arc<AtomicU64>,
}

impl AcceptHandler for ControlAcceptHandler {
    fn on_accept(&mut self, stream: UnixStream, slot: ClientSlotGuard) {
        // Without a second handle the connection could never be ended for another client.
        let Ok(second) = stream.try_clone() else {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        };
        let state = Arc::new(ClientState {
            stream: second,
            phase: AtomicU8::new(CLIENT_IDLE),
            subscriber: AtomicBool::new(false),
            last_active: AtomicU64::new(self.activity.fetch_add(1, Ordering::Relaxed)),
        });
        let client = ClientContext {
            state: Arc::clone(&state),
            activity: Arc::clone(&self.activity),
            shutdown_rd: Arc::clone(&self.shutdown_rd),
            shutdown: Arc::clone(&self.shutdown),
            #[cfg(test)]
            idle_tx: Arc::clone(&self.idle_tx),
        };
        let req_tx = self.requests_tx.clone();
        let subs = Arc::clone(&self.subscribers);
        let wake_client = Arc::clone(&self.wake);
        #[cfg(test)]
        let prune_client = Arc::clone(&self.sub_prune_tx);
        let closing = EndOnExit(Arc::clone(&state));
        if let Ok(handle) = thread::Builder::new()
            .name("glyph-host-control-client".to_owned())
            .spawn(move || {
                // Dropped in reverse: the connection is ended before the slot is given back.
                let _slot = slot;
                let _closing = closing;
                handle_client(
                    stream,
                    client,
                    req_tx,
                    subs,
                    #[cfg(test)]
                    prune_client,
                    wake_client,
                );
            })
        {
            self.clients.push((handle, state));
        }
    }

    /// Every slot is taken and a client waits: ends the connection that has been idle longest,
    /// an event subscriber only if there is no other. A connection with a request in flight is
    /// never ended, so with all of them busy the newcomer is refused.
    fn make_room(&mut self) -> bool {
        loop {
            let idle_longest = |subscribers: bool| {
                self.clients
                    .iter()
                    .enumerate()
                    .filter(|(_, (handle, state))| {
                        !handle.is_finished()
                            && state.phase.load(Ordering::SeqCst) == CLIENT_IDLE
                            && state.subscriber.load(Ordering::SeqCst) == subscribers
                    })
                    .min_by_key(|(_, (_, state))| state.last_active.load(Ordering::Relaxed))
                    .map(|(at, _)| at)
            };
            let Some(at) = idle_longest(false).or_else(|| idle_longest(true)) else {
                return false;
            };
            let state = Arc::clone(&self.clients[at].1);
            if state
                .phase
                .compare_exchange(
                    CLIENT_IDLE,
                    CLIENT_ENDING,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
            {
                // It read a request just now and is serving it. Another is looked for.
                continue;
            }
            let (handle, _) = self.clients.swap_remove(at);
            log::warn!(
                "glyph-host: every control slot is taken; ending the connection idle longest \
                 for a new client"
            );
            let _ = state.stream.shutdown(Shutdown::Both);
            // Its thread sees the connection end and gives its slot back as it returns.
            let _ = handle.join();
            return true;
        }
    }

    fn on_overflow(&mut self, mut stream: UnixStream) {
        let _ = write_response(
            &mut stream,
            self.shutdown_rd.as_raw_fd(),
            &self.shutdown,
            &ControlResponse::err(0, "too many concurrent control clients"),
        );
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reject(&mut self, stream: UnixStream, err: std::io::Error) {
        log::warn!("glyph-host: rejecting unauthorized control peer: {err}");
        let _ = stream.shutdown(Shutdown::Both);
    }

    fn on_reap(&mut self) {
        let mut idx = 0;
        while idx < self.clients.len() {
            if self.clients[idx].0.is_finished() {
                let (finished, _) = self.clients.swap_remove(idx);
                let _ = finished.join();
            } else {
                idx += 1;
            }
        }
    }

    fn on_warn(&mut self, msg: &str) {
        log::warn!("glyph-host: control {msg}");
    }
}

enum LineRead {
    Line(String),
    Eof,
    Shutdown,
    TooLong,
    Err,
}

fn read_line_nonblocking(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    pending: &mut Vec<u8>,
    max_bytes: usize,
) -> LineRead {
    let mut chunk = [0u8; 8192];
    let mut scanned = 0usize;
    loop {
        if let Some(rel) = pending[scanned..].iter().position(|&b| b == b'\n') {
            let take = scanned + rel + 1;
            if take > max_bytes {
                pending.clear();
                return LineRead::TooLong;
            }
            let raw: Vec<u8> = pending.drain(..take).collect();
            return match String::from_utf8(raw) {
                Ok(s) => LineRead::Line(s),
                Err(_) => LineRead::Err,
            };
        }
        scanned = pending.len();
        if pending.len() > max_bytes {
            pending.clear();
            return LineRead::TooLong;
        }
        if shutdown.load(Ordering::Acquire) {
            return LineRead::Shutdown;
        }

        let mut fds = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: shutdown_rd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return LineRead::Err;
        }
        if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
            return LineRead::Shutdown;
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match stream.read(&mut chunk) {
                Ok(0) => {
                    if pending.is_empty() {
                        return LineRead::Eof;
                    }
                    if pending.len() > max_bytes {
                        pending.clear();
                        return LineRead::TooLong;
                    }
                    let raw = std::mem::take(pending);
                    return match String::from_utf8(raw) {
                        Ok(s) => LineRead::Line(s),
                        Err(_) => LineRead::Err,
                    };
                }
                Ok(n) => {
                    pending.extend_from_slice(&chunk[..n]);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    continue;
                }
                Err(_) => return LineRead::Err,
            }
        } else if fds[0].revents & libc::POLLNVAL != 0 {
            return LineRead::Err;
        }
    }
}

fn write_all_interruptible(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    mut bytes: &[u8],
) -> std::io::Result<()> {
    let deadline = Instant::now() + CLIENT_WRITE_TIMEOUT;
    while !bytes.is_empty() {
        if shutdown.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "control server shutting down",
            ));
        }
        match stream.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "short zero write to control client",
                ));
            }
            Ok(n) => {
                bytes = &bytes[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "control client write timed out",
                    ));
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as libc::c_int;
                let mut fds = [
                    libc::pollfd {
                        fd: stream.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: shutdown_rd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: `fds` points to 2 valid `pollfd` structs holding live file descriptors.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, rem_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if rc == 0 {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "control client write timed out",
                    ));
                }
                if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "control server shutting down",
                    ));
                }
                if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "control client disconnected during write",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Ends a client's connection when its thread returns, however it returns. The accept thread
/// holds a second handle on the connection until it next reaps finished threads, and a
/// connection with a handle left open is not closed for its peer: a client the server had
/// stopped serving would wait on it for as long as no other client connected.
struct EndOnExit(Arc<ClientState>);

impl Drop for EndOnExit {
    fn drop(&mut self) {
        let _ = self.0.stream.shutdown(Shutdown::Both);
    }
}

/// What a client thread is given besides its connection: its side of its [`ClientState`], and
/// the server's shutdown signal.
struct ClientContext {
    state: Arc<ClientState>,
    activity: Arc<AtomicU64>,
    shutdown_rd: Arc<OwnedFd>,
    shutdown: Arc<AtomicBool>,
    #[cfg(test)]
    idle_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
}

impl ClientContext {
    /// A request was read: `false` if the accept thread is ending this connection, which then
    /// must not start one.
    fn begin_request(&self) -> bool {
        self.state
            .phase
            .compare_exchange(CLIENT_IDLE, CLIENT_BUSY, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// The request was answered: the connection is idle again, as of now.
    fn end_request(&self) {
        self.state.last_active.store(
            self.activity.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.state.phase.store(CLIENT_IDLE, Ordering::SeqCst);
        #[cfg(test)]
        if let Some(tx) = self.idle_tx.lock().ok().and_then(|slot| slot.clone()) {
            let _ = tx.send(());
        }
    }
}

fn handle_client(
    mut stream: UnixStream,
    client: ClientContext,
    requests_tx: mpsc::Sender<PendingControlRequest>,
    subscribers: Arc<Mutex<Vec<SubscriberEntry>>>,
    #[cfg(test)] sub_prune_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let (shutdown_rd, shutdown) = (
        Arc::clone(&client.shutdown_rd),
        Arc::clone(&client.shutdown),
    );
    let mut pending: Vec<u8> = Vec::new();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let line = match read_line_nonblocking(
            &mut stream,
            shutdown_rd.as_raw_fd(),
            &shutdown,
            &mut pending,
            MAX_LINE_BYTES,
        ) {
            LineRead::Line(s) => s,
            LineRead::Eof | LineRead::Shutdown | LineRead::Err => break,
            LineRead::TooLong => {
                let _ = write_response(
                    &mut stream,
                    shutdown_rd.as_raw_fd(),
                    &shutdown,
                    &ControlResponse::err(0, "control request exceeds maximum line length"),
                );
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        if !client.begin_request() {
            break;
        }

        let request = match decode_request(&line) {
            Ok(req) => req,
            Err(err) => {
                let resp = ControlResponse::err(0, format!("invalid control request: {err}"));
                if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &resp).is_err() {
                    break;
                }
                client.end_request();
                continue;
            }
        };

        if matches!(request.command, ControlCommand::SubscribeEvents) {
            let Ok(sub_pipe) = SelfPipe::new() else {
                break;
            };
            let (sub_wake_rd, sub_wake_wr) = sub_pipe.into_parts();
            let (ev_tx, ev_rx) = mpsc::sync_channel::<String>(SUB_QUEUE_CAP);
            let sub_id = NEXT_SUBSCRIBER_ID.fetch_add(1, Ordering::Relaxed);
            {
                let Ok(mut guard) = subscribers.lock() else {
                    break;
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                guard.push(SubscriberEntry {
                    id: sub_id,
                    tx: ev_tx,
                    wake_wr: sub_wake_wr,
                });
            }
            // Ensures this subscriber's entry + `OwnedFd` are removed immediately on disconnect
            // even while the compositor is idle with zero `broadcast_event` calls.
            #[cfg(test)]
            let on_prune = sub_prune_tx.lock().ok().and_then(|g| g.clone());
            let _sub_guard = SubscriberGuard {
                id: sub_id,
                subscribers,
                #[cfg(test)]
                on_prune,
            };

            // Register BEFORE writing the ack so any event broadcast immediately after the client
            // receives `{"subscribed": true}` is guaranteed to be captured in `ev_rx`.
            let ack = ControlResponse::ok(
                request.id,
                serde_json::json!({
                    "subscribed": true,
                    "version": CONTROL_VERSION,
                }),
            );
            if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &ack).is_err() {
                break;
            }
            client.state.subscriber.store(true, Ordering::SeqCst);
            client.end_request();

            run_subscriber_loop(&mut stream, &shutdown_rd, &shutdown, &sub_wake_rd, ev_rx);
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
                shutdown_rd.as_raw_fd(),
                &shutdown,
                &ControlResponse::err(req_id, "host shutting down"),
            );
            break;
        }
        wake();

        let response = match reply_rx.recv_timeout(REQUEST_REPLY_TIMEOUT) {
            Ok(resp) => resp,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                ControlResponse::err(req_id, "host shutting down")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ControlResponse::err(req_id, "host timed out handling control request")
            }
        };
        if write_response(&mut stream, shutdown_rd.as_raw_fd(), &shutdown, &response).is_err() {
            break;
        }
        client.end_request();
    }
}

fn run_subscriber_loop(
    stream: &mut UnixStream,
    shutdown_rd: &OwnedFd,
    shutdown: &AtomicBool,
    sub_wake_rd: &OwnedFd,
    ev_rx: mpsc::Receiver<String>,
) {
    let mut fds = [
        libc::pollfd {
            fd: sub_wake_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: shutdown_rd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut done = false;
        loop {
            if shutdown.load(Ordering::Acquire) {
                done = true;
                break;
            }
            match ev_rx.try_recv() {
                Ok(ev_line) => {
                    if write_all_interruptible(
                        stream,
                        shutdown_rd.as_raw_fd(),
                        shutdown,
                        ev_line.as_bytes(),
                    )
                    .is_err()
                    {
                        done = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            break;
        }

        fds[0].revents = 0;
        fds[1].revents = 0;
        fds[2].revents = 0;
        // SAFETY: `fds` points to 3 valid `pollfd` structs holding live file descriptors;
        // timeout `-1` sleeps without timers until an event, peer disconnect, or shutdown fires.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 || shutdown.load(Ordering::Acquire) {
            break;
        }
        if fds[0].revents != 0 {
            drain_fd(sub_wake_rd.as_raw_fd());
        }
        if fds[2].revents != 0 {
            if fds[2].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            let mut discard = [0u8; 256];
            match stream.read(&mut discard) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => break,
            }
        }
    }
}

fn write_response(
    stream: &mut UnixStream,
    shutdown_rd: RawFd,
    shutdown: &AtomicBool,
    resp: &ControlResponse,
) -> std::io::Result<()> {
    let encoded = encode_line(resp).map_err(std::io::Error::other)?;
    let payload = if encoded.len() > MAX_REPLY_BYTES {
        encode_line(&ControlResponse::err(
            resp.id,
            format!("control response exceeds {MAX_REPLY_BYTES}-byte limit"),
        ))
        .map_err(std::io::Error::other)?
    } else {
        encoded
    };
    write_all_interruptible(stream, shutdown_rd, shutdown, payload.as_bytes())
}

/// Handle pure-WM `ControlCommand`s (`Ping`, `Snapshot`, `Dispatch`) against `wm`.
/// Returns `None` for host-level commands (`SpawnTerminal`, `SpawnRepoScene`, `SubscribeEvents`, etc.).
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
        | ControlCommand::StopGroup { .. }
        | ControlCommand::RefreshAppCache
        | ControlCommand::QueryAdapter { .. }
        | ControlCommand::SampleFrames { .. }
        | ControlCommand::SurfaceTree
        | ControlCommand::DumpScene { .. }
        | ControlCommand::CaptureOutput { .. }
        | ControlCommand::SetDebugOverlay { .. }
        | ControlCommand::PatchDebugOverlay { .. }
        | ControlCommand::ReloadShader { .. }
        | ControlCommand::GetConfig
        | ControlCommand::PatchConfig { .. }
        | ControlCommand::PluginStatus
        | ControlCommand::ReloadPlugin { .. }
        | ControlCommand::ResetPlugin
        | ControlCommand::UpsertTemplate { .. }
        | ControlCommand::RemoveTemplate { .. }
        | ControlCommand::ListTemplates
        | ControlCommand::UpsertProbe { .. }
        | ControlCommand::RemoveProbe { .. }
        | ControlCommand::ListProbes
        | ControlCommand::SetSettingsWindow { .. }
        | ControlCommand::SetDockTab { .. }
        | ControlCommand::AttachTerminal { .. }
        | ControlCommand::RenameTerminal { .. }
        | ControlCommand::ResetCamera
        | ControlCommand::SaveState
        | ControlCommand::TogglePalette { .. }
        | ControlCommand::SetGuideWindow { .. }
        | ControlCommand::SetFileViewer { .. }
        | ControlCommand::SetSpawnModal { .. }
        | ControlCommand::ZoomContent { .. }
        | ControlCommand::Live { .. }
        | ControlCommand::Input { .. }
        | ControlCommand::ListElements { .. }
        | ControlCommand::SubscribeEvents => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    use glyph_port::{decode_response, ShaderSource, StageShaderKind};
    use glyph_wm::{CameraProjection, OutputId, WmAction, WmSnapshot};
    use local_sock::lock_file_path;

    use super::*;

    impl ControlServer {
        fn subscriber_count(&self) -> usize {
            self.subscribers.lock().map(|g| g.len()).unwrap_or(0)
        }

        /// One message for each request a client's thread has finished with, from now on.
        pub(super) fn idle_signals(&self) -> mpsc::Receiver<()> {
            let (tx, rx) = mpsc::channel();
            if let Ok(mut slot) = self.idle_tx.lock() {
                *slot = Some(tx);
            }
            rx
        }

        fn install_sub_prune_notifier(&self) -> mpsc::Receiver<()> {
            let (tx, rx) = mpsc::channel();
            if let Ok(mut g) = self.sub_prune_tx.lock() {
                *g = Some(tx);
            }
            rx
        }

        /// Block for one pending request.
        fn recv_request(&self) -> Result<PendingControlRequest, mpsc::RecvError> {
            self.accept_handle.rearm_if_paused();
            self.requests_rx
                .as_ref()
                .ok_or(mpsc::RecvError)
                .and_then(mpsc::Receiver::recv)
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(1);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/ghcs-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 temp test dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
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
        let tmp = TempDir::new("full");
        let sock_path = tmp.join("ctrl.sock");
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

    /// Leaves a socket file at `path` as a dead server does: bound, closed, never listening.
    fn bind_without_listening(path: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: plain socket calls on a descriptor this function owns and closes; the address
        // is zeroed and `bytes` (checked shorter than `sun_path`) is copied into it.
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket");
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            assert!(bytes.len() < addr.sun_path.len(), "socket path too long");
            for (d, b) in addr.sun_path.iter_mut().zip(bytes) {
                *d = *b as libc::c_char;
            }
            let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            let rc = libc::bind(fd, std::ptr::addr_of!(addr).cast(), len);
            libc::close(fd);
            assert_eq!(rc, 0, "bind {}", path.display());
        }
    }

    #[test]
    fn bind_refuses_regular_file_and_active_socket_and_enforces_0600_mode_and_stale_takeover() {
        let tmp = TempDir::new("bind");
        let reg = tmp.join("not-a-socket.txt");
        std::fs::write(&reg, b"keep me").expect("write");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        assert!(
            ControlServer::bind(&reg, Arc::clone(&wake)).is_err(),
            "must refuse to overwrite a regular file"
        );
        assert_eq!(std::fs::read(&reg).expect("still there"), b"keep me");
        assert!(
            !lock_file_path(&reg).exists(),
            "rejecting a regular file must not leave a lock file behind"
        );

        let sock = tmp.join("live.sock");
        let s1 = ControlServer::bind(&sock, Arc::clone(&wake)).expect("bind s1");
        let mode = std::fs::symlink_metadata(&sock)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "socket must be 0600");
        let lock_mode = std::fs::symlink_metadata(lock_file_path(&sock))
            .expect("stat lock")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "lock file must be 0600");
        assert!(
            ControlServer::bind(&sock, Arc::clone(&wake)).is_err(),
            "must refuse to steal an active socket"
        );
        drop(s1);
        assert!(!sock.exists());

        // A stale socket left on disk with no listener is replaced cleanly under flock. It is
        // made at a path this process never locked, bound but never listening: a child another
        // test forks holds copies of this process's descriptors until it execs, and a copy of a
        // dropped listener (or of `s1`'s lock) would make the socket look live.
        let stale = tmp.join("stale.sock");
        bind_without_listening(&stale);
        assert!(stale.exists());
        let s2 = ControlServer::bind(&stale, Arc::clone(&wake)).expect("take over stale socket");
        drop(s2);
        assert!(!stale.exists());
    }

    #[test]
    fn foreign_uid_peer_is_rejected_immediately_while_same_uid_succeeds() {
        let tmp = TempDir::new("uid");
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_bg = Arc::clone(&wake_count);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_bg.fetch_add(1, Ordering::SeqCst);
        });

        // 1. Mismatched expected UID rejects our own process immediately on accept.
        let foreign_sock = tmp.join("foreign.sock");
        let mismatched_uid = current_euid().wrapping_add(1);
        let foreign_server =
            ControlServer::bind_with_expected_uid(&foreign_sock, Arc::clone(&wake), mismatched_uid)
                .expect("bind foreign server");

        let mut peer = UnixStream::connect(&foreign_sock).expect("connect to foreign server");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        let _ = peer.write_all(b"{\"id\":1,\"command\":{\"type\":\"ping\"}}\n");
        let mut resp = String::new();
        let mut reader = BufReader::new(peer);
        let read_res = reader.read_line(&mut resp);
        assert!(
            matches!(read_res, Ok(0))
                || matches!(
                    &read_res,
                    Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
                ),
            "foreign-UID peer must be closed immediately (not timed out), got {read_res:?} ({resp:?})"
        );
        assert!(
            foreign_server.drain_requests().is_empty(),
            "rejected peer must never enqueue a control request"
        );
        assert_eq!(wake_count.load(Ordering::SeqCst), 0);
        drop(foreign_server);

        // 2. Same-UID server accepts and serves Ping cleanly.
        let same_sock = tmp.join("same.sock");
        let same_server = ControlServer::bind_with_expected_uid(&same_sock, wake, current_euid())
            .expect("bind same-uid server");
        let responder = thread::spawn(move || {
            let pending = same_server.recv_request().expect("recv ping");
            let mut wm = WmState::new();
            let resp = handle_wm_control(&mut wm, &pending.request).expect("ping handled");
            pending.respond(resp);
            same_server
        });
        let mut client = UnixStream::connect(&same_sock).expect("connect same-uid");
        let mut client_reader = BufReader::new(client.try_clone().expect("clone"));
        let pong = send_and_read(
            &mut client,
            &mut client_reader,
            &ControlRequest {
                id: 7,
                command: ControlCommand::Ping,
            },
        );
        assert!(pong.ok);
        assert_eq!(pong.id, 7);
        drop(client);
        drop(client_reader);
        drop(responder.join().expect("join responder"));
    }

    #[test]
    fn large_200kib_line_succeeds_and_over_1mib_line_and_over_16mib_reply_are_rejected() {
        let tmp = TempDir::new("limits");
        let sock = tmp.join("limits.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind limits server");

        let responder = thread::spawn(move || {
            // Request 1: 200 KiB inline WGSL ReloadShader -> ok.
            let p1 = server.recv_request().expect("recv 200 KiB request");
            let id1 = p1.request.id;
            let wgsl_len = match &p1.request.command {
                ControlCommand::ReloadShader {
                    shader: StageShaderKind::Shapes,
                    source: ShaderSource::Inline(src),
                } => src.len(),
                other => panic!("unexpected command: {other:?}"),
            };
            p1.respond(ControlResponse::ok(
                id1,
                serde_json::json!({ "bytes": wgsl_len }),
            ));

            // Request 2: Ping answered with an oversized >16 MiB payload -> server clamps to err.
            let p2 = server.recv_request().expect("recv oversized-reply request");
            let id2 = p2.request.id;
            let huge = "x".repeat(MAX_REPLY_BYTES + 1024);
            p2.respond(ControlResponse::ok(
                id2,
                serde_json::json!({ "blob": huge }),
            ));
            server
        });

        let mut client = UnixStream::connect(&sock).expect("connect");
        let mut reader = BufReader::new(client.try_clone().expect("clone"));

        // 1. 200 KiB request (> old 64 KiB cap, < 1 MiB cap) succeeds.
        let wgsl = "// ".to_owned() + &"a".repeat(200 * 1024);
        let r1 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 11,
                command: ControlCommand::ReloadShader {
                    shader: StageShaderKind::Shapes,
                    source: ShaderSource::Inline(wgsl.clone()),
                },
            },
        );
        assert!(r1.ok, "200 KiB line must succeed: {r1:?}");
        assert_eq!(r1.result.unwrap()["bytes"], wgsl.len());

        // 2. Reply exceeding 16 MiB is converted to a clean ControlResponse::err.
        let r2 = send_and_read(
            &mut client,
            &mut reader,
            &ControlRequest {
                id: 12,
                command: ControlCommand::Ping,
            },
        );
        assert!(!r2.ok, "oversized reply must become an error response");
        assert_eq!(r2.id, 12);
        assert!(
            r2.error.as_deref().is_some_and(|m| m.contains("limit")),
            "{r2:?}"
        );

        // 3. Oversized >1 MiB inbound line is rejected cleanly with ControlResponse::err.
        let oversized = format!(
            "{{\"id\":13,\"command\":{{\"type\":\"query_adapter\",\"name\":\"{}\"}}}}\n",
            "z".repeat(MAX_LINE_BYTES + 1024)
        );
        let _ = client.write_all(oversized.as_bytes());
        let _ = client.flush();
        let mut err_line = String::new();
        reader.read_line(&mut err_line).expect("read too-long err");
        let err_resp = decode_response(&err_line).expect("decode too-long err");
        assert!(!err_resp.ok);
        assert!(
            err_resp
                .error
                .as_deref()
                .is_some_and(|m| m.contains("maximum line length")),
            "{err_resp:?}"
        );

        drop(client);
        drop(reader);
        drop(responder.join().expect("join"));
    }

    #[test]
    fn drop_wakes_and_joins_instantly_and_closes_live_subscribers() {
        let tmp = TempDir::new("dropfast");
        let sock = tmp.join("fast.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind fast server");

        // Open an idle client AND a live SubscribeEvents client and keep both open during Drop.
        let mut idle_client = UnixStream::connect(&sock).expect("connect idle");
        idle_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set idle timeout");
        let mut sub_stream = UnixStream::connect(&sock).expect("connect sub");
        sub_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub"));
        let ack = send_and_read(
            &mut sub_stream,
            &mut sub_reader,
            &ControlRequest {
                id: 1,
                command: ControlCommand::SubscribeEvents,
            },
        );
        assert!(ack.ok);

        // Verify live event delivery works immediately before Drop.
        server.broadcast_event(&WmEvent::ConfigReloaded { gen: 3 });
        let mut ev_line = String::new();
        sub_reader.read_line(&mut ev_line).expect("read live event");
        let ev: WmEvent = serde_json::from_str(ev_line.trim()).expect("parse event");
        assert_eq!(ev, WmEvent::ConfigReloaded { gen: 3 });

        // Drop wakes accept_loop and every client thread via self-pipe, joins them deterministically,
        // and unlinks the socket.
        drop(server);
        assert!(!sock.exists());

        // Both the subscriber and the idle client must observe immediate EOF on Drop.
        let mut eof_line = String::new();
        let n = sub_reader
            .read_line(&mut eof_line)
            .expect("subscriber should see clean EOF");
        assert_eq!(n, 0, "expected EOF after server Drop, got {eof_line:?}");
        let mut idle_buf = [0u8; 16];
        let idle_n = idle_client
            .read(&mut idle_buf)
            .expect("idle client should see clean EOF");
        assert_eq!(idle_n, 0, "expected idle client EOF after server Drop");
    }

    #[test]
    fn disconnected_subscribers_are_pruned_immediately_while_idle() {
        let tmp = TempDir::new("subprune");
        let sock = tmp.join("prune.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let server = ControlServer::bind(&sock, wake).expect("bind prune server");
        let pruned_rx = server.install_sub_prune_notifier();

        // Subscribe and disconnect 8 clients with ZERO broadcast_event() calls.
        for i in 1..=8u64 {
            let mut sub_stream = UnixStream::connect(&sock).expect("connect sub");
            let mut sub_reader = BufReader::new(sub_stream.try_clone().expect("clone sub"));
            let ack = send_and_read(
                &mut sub_stream,
                &mut sub_reader,
                &ControlRequest {
                    id: i,
                    command: ControlCommand::SubscribeEvents,
                },
            );
            assert!(ack.ok);
            drop(sub_reader);
            let _ = sub_stream.shutdown(Shutdown::Both);
            drop(sub_stream);
            pruned_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("disconnected subscriber must trigger SubscriberGuard::drop while idle");
        }

        assert_eq!(
            server.subscriber_count(),
            0,
            "disconnected subscribers must be pruned immediately without needing broadcasts"
        );
        drop(server);
    }

    #[test]
    fn bind_rejects_permissive_0750_parent_directory() {
        let tmp = TempDir::new("perm");
        let loose = tmp.join("loose");
        std::fs::create_dir(&loose).expect("mkdir loose");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o750))
            .expect("chmod 0750");
        let sock = loose.join("ctrl.sock");
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

        let err = match ControlServer::bind(&sock, wake) {
            Ok(_) => panic!("ControlServer::bind must reject 0750 parent dir"),
            Err(err) => err,
        };
        assert!(
            err.contains("unsafe") || err.contains("parent"),
            "unexpected error for 0750 parent: {err:?}"
        );
        assert_eq!(
            std::fs::symlink_metadata(&loose)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750,
            "refused parent directory permissions must not be silently changed"
        );
    }
}

/// Fuzz pass (robustness of the reader and the client slots), in-process over a private socket.
#[cfg(test)]
mod fuzz {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let p = PathBuf::from(format!("/tmp/ghfz-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).expect("mkdir");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            Self(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Serves Ping (and anything else with an error) until the server's channel closes.
    fn responder(server: ControlServer) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut wm = WmState::new();
            while let Ok(p) = server
                .requests_rx
                .as_ref()
                .ok_or(mpsc::RecvError)
                .and_then(mpsc::Receiver::recv)
            {
                let r = handle_wm_control(&mut wm, &p.request)
                    .unwrap_or_else(|| ControlResponse::err(p.request.id, "unhandled"));
                p.respond(r);
            }
        })
    }

    fn ping(id: u64) -> String {
        encode_line(&ControlRequest {
            id,
            command: ControlCommand::Ping,
        })
        .expect("encode")
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// Finding: a client slot is held for as long as its connection is open, with no idle bound,
    /// and the server takes at most 32. Thirty-two connections that never send a byte (a script
    /// that leaks its sockets, a hung `stagectl`, `SubscribeEvents` listeners) lock every other
    /// control client out: `stagectl`, TinyTab and agents get "too many concurrent control
    /// clients" until those connections close.
    /// One answered line from `c`, or `None` if the connection ended instead.
    fn reply(c: &mut UnixStream, request: &str) -> Option<String> {
        c.set_nonblocking(false).expect("blocking");
        c.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        c.write_all(request.as_bytes()).ok()?;
        let mut line = String::new();
        let n = BufReader::new(c.try_clone().expect("clone"))
            .read_line(&mut line)
            .ok()?;
        (n > 0).then_some(line)
    }

    /// [`reply`], and then the server's word that the thread serving `c` has finished with the
    /// request. Until it has, the connection counts as busy (it is not ended for a new client)
    /// and has not taken its place among the idle ones; the answer can be read a moment
    /// before, and how long that moment is depends on what else the machine is doing.
    fn asked(c: &mut UnixStream, request: &str, idle: &mpsc::Receiver<()>) -> Option<String> {
        let line = reply(c, request)?;
        idle.recv_timeout(std::time::Duration::from_secs(60))
            .expect("the connection's thread finished with the request");
        Some(line)
    }

    /// Whether the server ended `c`: end of stream, with nothing sent first.
    fn ended(c: &mut UnixStream) -> bool {
        // On macOS, setting SO_RCVTIMEO on a UnixStream whose peer has already closed returns
        // EINVAL (InvalidInput).
        if let Err(e) = c.set_read_timeout(Some(std::time::Duration::from_secs(10))) {
            if e.kind() == std::io::ErrorKind::InvalidInput {
                return true;
            }
            panic!("timeout: {e:?}");
        }
        let mut byte = [0u8; 1];
        matches!(c.read(&mut byte), Ok(0))
    }

    /// Whether `c` is still open with nothing to read.
    fn open_and_quiet(c: &mut UnixStream) -> bool {
        c.set_nonblocking(true).expect("nonblocking");
        let mut byte = [0u8; 1];
        let quiet =
            matches!(c.read(&mut byte), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
        c.set_nonblocking(false).expect("blocking");
        quiet
    }

    #[test]
    fn the_connection_ended_for_a_new_client_is_the_one_idle_longest() {
        let dir = Dir::new("lru");
        let sock = dir.0.join("c.sock");
        let server = ControlServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let idle = server.idle_signals();
        let resp = responder(server);
        let mut held: Vec<UnixStream> = (0..MAX_CONCURRENT_CLIENTS)
            .map(|_| UnixStream::connect(&sock).expect("connect"))
            .collect();
        // Each has asked once, in order; then the first asks again: the second is now the one
        // idle longest.
        for (n, c) in held.iter_mut().enumerate() {
            assert!(asked(c, &ping(n as u64), &idle).is_some_and(|l| l.contains("\"ok\":true")));
        }
        assert!(asked(&mut held[0], &ping(100), &idle).is_some());

        let mut newcomer = UnixStream::connect(&sock).expect("connect");
        let answer = reply(&mut newcomer, &ping(200));
        assert!(
            answer.as_ref().is_some_and(|l| l.contains("\"ok\":true")),
            "the new client was not served: {answer:?}"
        );
        assert!(
            ended(&mut held[1]),
            "the connection idle longest is still open"
        );
        for n in [0, 2, MAX_CONCURRENT_CLIENTS - 1] {
            assert!(
                reply(&mut held[n], &ping(300 + n as u64)).is_some(),
                "connection {n} was ended as well"
            );
        }
        drop(held);
        drop(newcomer);
        let _ = std::fs::remove_file(&sock);
        drop(resp);
    }

    #[test]
    fn a_connection_whose_request_is_with_the_host_is_not_the_one_ended() {
        let dir = Dir::new("busy");
        let sock = dir.0.join("c.sock");
        let server = ControlServer::bind(&sock, Arc::new(|| {})).expect("bind");
        // A host that keeps request 100 until request 999 arrives, and answers the rest at once.
        let (parked_tx, parked) = mpsc::channel::<()>();
        let host = thread::spawn(move || {
            let mut wm = WmState::new();
            let mut kept: Option<PendingControlRequest> = None;
            let rx = server.requests_rx.as_ref().expect("requests");
            while let Ok(p) = rx.recv() {
                let id = p.request.id;
                if id == 100 {
                    kept = Some(p);
                    let _ = parked_tx.send(());
                    continue;
                }
                let r = handle_wm_control(&mut wm, &p.request).expect("handled");
                p.respond(r);
                if id == 999 {
                    if let Some(p) = kept.take() {
                        let r = handle_wm_control(&mut wm, &p.request).expect("handled");
                        p.respond(r);
                    }
                }
            }
        });
        let mut held: Vec<UnixStream> = (0..MAX_CONCURRENT_CLIENTS)
            .map(|_| UnixStream::connect(&sock).expect("connect"))
            .collect();
        // The first to connect is the one idle longest, and its request is with the host.
        held[0].write_all(ping(100).as_bytes()).expect("write");
        parked
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the host has the request");

        let mut newcomer = UnixStream::connect(&sock).expect("connect");
        assert!(reply(&mut newcomer, &ping(200)).is_some_and(|l| l.contains("\"ok\":true")));
        assert!(
            ended(&mut held[1]),
            "the next one idle longest is still open"
        );

        assert!(reply(&mut newcomer, &ping(999)).is_some());
        held[0]
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let mut line = String::new();
        let _ = BufReader::new(held[0].try_clone().expect("clone")).read_line(&mut line);
        assert!(
            line.contains("\"ok\":true"),
            "the request the host was holding lost its connection: {line:?}"
        );
        drop(held);
        drop(newcomer);
        let _ = std::fs::remove_file(&sock);
        drop(host);
    }

    #[test]
    fn an_event_subscriber_is_ended_only_when_there_is_no_other_idle_connection() {
        let dir = Dir::new("subs");
        let sock = dir.0.join("c.sock");
        let server = ControlServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let idle = server.idle_signals();
        let resp = responder(server);
        let subscribe = |id: u64| {
            encode_line(&ControlRequest {
                id,
                command: ControlCommand::SubscribeEvents,
            })
            .expect("encode")
        };
        // Every slot but the last holds a subscriber; the last, the newest, an idle client.
        let mut held: Vec<UnixStream> = (0..MAX_CONCURRENT_CLIENTS)
            .map(|_| UnixStream::connect(&sock).expect("connect"))
            .collect();
        let last = MAX_CONCURRENT_CLIENTS - 1;
        for (n, c) in held.iter_mut().enumerate().take(last) {
            assert!(asked(c, &subscribe(n as u64), &idle).is_some_and(|l| l.contains("subscribed")));
        }
        // (The last asks nothing, so it has nothing to finish.)

        let mut first = UnixStream::connect(&sock).expect("connect");
        assert!(asked(&mut first, &ping(200), &idle).is_some_and(|l| l.contains("\"ok\":true")));
        assert!(ended(&mut held[last]), "the idle client is still open");
        assert!(
            open_and_quiet(&mut held[0]),
            "the oldest subscriber was ended"
        );

        // Now every other slot is a subscriber: the oldest of them makes room.
        assert!(asked(&mut first, &subscribe(201), &idle).is_some_and(|l| l.contains("subscribed")));
        let mut second = UnixStream::connect(&sock).expect("connect");
        assert!(reply(&mut second, &ping(202)).is_some_and(|l| l.contains("\"ok\":true")));
        assert!(ended(&mut held[0]), "no subscriber made room");
        assert!(open_and_quiet(&mut held[1]));
        drop(held);
        drop((first, second));
        let _ = std::fs::remove_file(&sock);
        drop(resp);
    }

    #[test]
    fn idle_connections_do_not_lock_out_other_control_clients() {
        let dir = Dir::new("idle");
        let sock = dir.0.join("c.sock");
        let server = ControlServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let resp = responder(server);
        let idle: Vec<UnixStream> = (0..MAX_CONCURRENT_CLIENTS)
            .map(|_| UnixStream::connect(&sock).expect("connect"))
            .collect();
        // Every idle connection has been accepted (and holds its slot) once a Ping on it answers.
        let mut probe = UnixStream::connect(&sock).expect("connect");
        probe
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        probe.write_all(ping(9).as_bytes()).expect("write");
        let mut line = String::new();
        let _ = BufReader::new(probe.try_clone().expect("clone")).read_line(&mut line);
        drop(idle);
        drop(probe);
        let _ = std::fs::remove_file(&sock);
        drop(resp);
        assert!(
            line.contains("\"ok\":true"),
            "a well-behaved client was refused while {MAX_CONCURRENT_CLIENTS} idle connections were open: {line}"
        );
    }

    /// Garbage and mutated lines over a real connection: after each, a Ping on the same
    /// connection must still be answered, or the connection closed (over-long lines), never a
    /// hang. Count with `CTRL_FUZZ_ITERS` (default 300).
    #[test]
    fn fuzz_control_socket_lines() {
        let iters: u64 = std::env::var("CTRL_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300);
        let dir = Dir::new("lines");
        let sock = dir.0.join("c.sock");
        let server = ControlServer::bind(&sock, Arc::new(|| {})).expect("bind");
        let _resp = responder(server);
        let mut rng = Rng(0xc0_ffee);
        let (mut answered, mut closed, mut silent_drops) = (0usize, 0usize, 0usize);
        let mut conn = None::<(UnixStream, BufReader<UnixStream>)>;
        for i in 0..iters {
            if conn.is_none() {
                let s = UnixStream::connect(&sock).expect("connect");
                s.set_read_timeout(Some(std::time::Duration::from_secs(15)))
                    .expect("timeout");
                let r = BufReader::new(s.try_clone().expect("clone"));
                conn = Some((s, r));
            }
            let Some((s, r)) = conn.as_mut() else {
                unreachable!()
            };
            let mut junk: Vec<u8> = ping(i).into_bytes();
            match rng.below(6) {
                0 => junk = (0..rng.below(300)).map(|_| rng.next() as u8).collect(),
                1 => {
                    for _ in 0..1 + rng.below(4) {
                        let k = rng.below(junk.len());
                        junk[k] ^= 1 << rng.below(8);
                    }
                }
                2 => junk.truncate(rng.below(junk.len())),
                3 => {
                    junk = format!(
                        "{{\"id\":1,\"command\":{}{}}}",
                        "[".repeat(200),
                        "]".repeat(200)
                    )
                    .into_bytes()
                }
                4 => junk = vec![0xff, 0xfe, b'\n'],
                _ => junk = vec![b' '; rng.below(5000)],
            }
            junk.retain(|&b| b != b'\n');
            junk.push(b'\n');
            let _ = s.write_all(&junk);
            let _ = s.write_all(ping(1_000_000 + i).as_bytes());
            // Read until the ping's answer, or the connection closes.
            let want = format!("\"id\":{}", 1_000_000 + i);
            let mut done = false;
            for _ in 0..4 {
                let mut line = String::new();
                match r.read_line(&mut line) {
                    Ok(0) => {
                        closed += 1;
                        if std::str::from_utf8(&junk).is_err() {
                            silent_drops += 1;
                        }
                        conn = None;
                        done = true;
                        break;
                    }
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                        closed += 1;
                        if std::str::from_utf8(&junk).is_err() {
                            silent_drops += 1;
                        }
                        conn = None;
                        done = true;
                        break;
                    }
                    Ok(_) if line.contains(&want) => {
                        answered += 1;
                        done = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => panic!("input {i}: no answer and no close: {e}"),
                }
            }
            assert!(done, "input {i}: no answer to the ping");
        }
        println!(
            "control socket: {iters} inputs, {answered} pings answered, {closed} connections closed ({silent_drops} on invalid UTF-8, with no error reply)"
        );
        drop(conn);
        let _ = std::fs::remove_file(&sock);
    }
}
