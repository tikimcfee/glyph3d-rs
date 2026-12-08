//! Non-blocking event-stream + per-caller blocking RPC client for `g3d-termd`.
//!
//! Architecture:
//! - One Unix stream socket, split into a `Mutex<Option<UnixStream>>` write handle and a
//!   dedicated background reader thread.
//! - Callers from any thread allocate a `req` id, register a one-shot reply channel in a
//!   lock-only map (never held across socket I/O, preventing bidirectional buffer deadlocks),
//!   write the request frame, and block only themselves on `recv_timeout`.
//! - The reader thread decodes every incoming frame in wire order: `REPLY` frames wake their
//!   waiting caller; `OUTPUT`, `REPAINT` and `EVENT` frames go onto the `mpsc` event channel
//!   in exact arrival order, invoking `wake` after each push.
//! - On `lagged`, the reader forwards [`Event::Lagged`] and triggers a fire-and-forget
//!   `repaint` request without waiting on its reply.
//! - On `ERROR restart` or an unexpected socket drop, the reader wakes any in-flight callers
//!   from the dead connection (`input` and requests are at-most-once), emits [`Event::Reconnecting`],
//!   dials the holder socket directly (`connect()` succeeds while the holder lives and `HELLO`
//!   blocks until a brain answers `WELCOME` or the holder answers `ERROR brain_failed`), verifies
//!   `WELCOME.instance`, re-subscribes active terminals (`g3d-termd` sends each `raw`
//!   subscription's initial `REPAINT` automatically), and notifies the host with
//!   [`Event::Reconnected`] (or [`Event::Disconnected`] preserving structured error codes such as
//!   `brain_failed`, `exiting`, `unavailable`, `namespace_reset`, and `holder_lost`).
//! - A namespace that leaves on purpose (protocol 1.6: `stop`, the holder's `SIGTERM`, the
//!   idle exit) says so, and the reader ends at once with [`Event::Disconnected`]
//!   (`restart: false`) and no reconnect: on `ERROR exiting`, carrying the daemon's message;
//!   and, for a connection that follows the status document, on the close after a document
//!   with `daemon.exiting: true` (a follower gets that document and no `ERROR`).

use crate::frame::{self, ty, Frame, FrameDecoder};
use crate::msg::*;
use crate::paths::{self, Target};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default timeout for a single request/reply round trip.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on consecutive immediate bare-EOF handshake drops during reconnect before giving up
/// against a non-termd peer that accepts and closes immediately.
const MAX_HANDSHAKE_EOF_RETRIES: usize = 8;

/// Maximum `paste` text chunk size under normal 16 MiB frames (1 MiB, matching `g3d paste`).
const MAX_PASTE_CHUNK_CAP: usize = 1 << 20;

/// Client error returned by connection setup and RPC operations.
#[derive(Debug)]
pub enum Error {
    /// Socket or OS-level I/O failure.
    Io(io::Error),
    /// Structured protocol refusal (`REPLY` with `ok: false` or connection `ERROR` frame).
    Wire(WireError),
    /// Malformed wire frame or unexpected JSON payload from the daemon.
    Protocol(String),
    /// Request did not receive its `REPLY` within `timeout`.
    Timeout { op: &'static str, timeout: Duration },
    /// Connection dropped (mid-request before reconnect, or permanently ended).
    Disconnected {
        restart: bool,
        code: Option<String>,
        message: String,
    },
    /// Invalid target, socket path over 100 bytes, or `g3d-termd` startup failure.
    Start(String),
}

impl Error {
    /// Wire error code when the refusal came from `g3d-termd` or a structured disconnect.
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Wire(err) => Some(err.code.as_str()),
            Error::Disconnected {
                code: Some(code), ..
            } => Some(code.as_str()),
            Error::Disconnected { restart: true, .. } => Some(code::RESTART),
            _ => None,
        }
    }

    /// Reports whether this error carries the given wire error `code`.
    pub fn is_code(&self, code: &str) -> bool {
        self.code() == Some(code)
    }

    /// Current terminal owner reported with `code: "owned"` (`if_vacant: true` refusal, protocol 1.9).
    pub fn owner(&self) -> Option<&OwnerInfo> {
        match self {
            Error::Wire(err) => err.owner.as_ref(),
            _ => None,
        }
    }

    /// Reports whether nothing is listening on the target socket (`ENOENT` or `ECONNREFUSED`).
    pub fn is_not_running(&self) -> bool {
        matches!(
            self,
            Error::Io(err)
                if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
        )
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(err) => write!(f, "{err}"),
            Error::Wire(err) => write!(f, "{err}"),
            Error::Protocol(msg) => write!(f, "protocol: {msg}"),
            Error::Timeout { op, timeout } => write!(f, "termd `{op}` timed out after {timeout:?}"),
            Error::Disconnected {
                restart: true,
                message,
                ..
            } => {
                write!(f, "termd restarting: {message}")
            }
            Error::Disconnected {
                restart: false,
                code: Some(code),
                message,
            } => {
                write!(f, "termd disconnected ({code}): {message}")
            }
            Error::Disconnected {
                restart: false,
                code: None,
                message,
            } => {
                write!(f, "termd disconnected: {message}")
            }
            Error::Start(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}

/// Asynchronous stream item pushed by `g3d-termd` (everything that is not a `REPLY`), in wire
/// arrival order.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Raw PTY bytes starting at byte cursor `seq`.
    Output {
        handle: u32,
        seq: u64,
        bytes: Vec<u8>,
    },
    /// Full VT screen redraw up to `seq` (`view` is true when showing scrollback).
    Repaint {
        handle: u32,
        seq: u64,
        cols: u16,
        rows: u16,
        view: bool,
        bytes: Vec<u8>,
    },
    /// Owner resized the terminal; output from `seq` onward was produced at `(cols, rows)`.
    Size {
        handle: u32,
        cols: u16,
        rows: u16,
        seq: u64,
    },
    /// Program changed its window title (`OSC 0` / `OSC 2`), or initial title on subscribe.
    Title { handle: u32, title: String },
    /// Terminal input/screen mode flags changed, or initial modes on subscribe.
    Modes {
        handle: u32,
        alt: bool,
        mouse: bool,
        mouse_sgr: bool,
        bracketed_paste: bool,
        app_cursor: bool,
        focus: bool,
    },
    /// Program emitted `BEL`.
    Bell { handle: u32 },
    /// Program reported its working directory (`OSC 7`), or initial directory on subscribe.
    Pwd { handle: u32, pwd: String },
    /// Subscription's role changed (e.g. another client took size ownership, `release` /
    /// reinstatement, or a 1.9 upgrade cut ending a transient lease with `reason: Some("upgrade")`).
    Role {
        handle: u32,
        role: Role,
        reason: Option<String>,
        /// Reader-thread monotonic wire sequence stamped when this role change was routed.
        wire_seq: u64,
    },
    /// (1.9, feature `owner_meta`) Current terminal owner changed (`None` when vacant).
    Owner {
        handle: u32,
        owner: Option<OwnerInfo>,
    },
    /// (1.9, feature `writer_meta`) Edge-triggered most recent interactive writer (`None` when cleared).
    Writer {
        handle: u32,
        writer: Option<WriterInfo>,
    },
    /// Lossy subscriber fell behind by `dropped` bytes and is resyncing at `seq` (the client
    /// also requests a fresh repaint automatically).
    Lagged { handle: u32, dropped: u64, seq: u64 },
    /// Terminal's program exited at output position `seq`.
    Exit {
        handle: u32,
        code: Option<i32>,
        signal: Option<String>,
        seq: u64,
    },
    /// Terminal has been torn down; `handle` will produce no further frames.
    Closed { handle: u32 },
    /// Asynchronous terminal-scoped error (e.g. `read_only`, `input_full`, `panic`).
    TermError {
        handle: u32,
        code: String,
        message: String,
    },
    /// Per-handle link state pushed by a remote terminal bridge (`EVENT link`).
    Link { handle: u32, link: LinkEvent },
    /// Pushed daemon status document from `status_follow`.
    Status(serde_json::Value),
    /// Daemon upgrade requested on this connection failed; the existing brain continues.
    UpgradeFailed { message: String },
    /// Connection dropped recoverably (`ERROR restart` when `planned` is true, or bare EOF) and
    /// the reader is dialing the holder directly to restore subscriptions.
    Reconnecting {
        planned: bool,
        code: Option<String>,
        reason: String,
    },
    /// Client rode a daemon restart (`ERROR restart` when `restart` is true, or an unexpected
    /// drop) and re-subscribed active terminals (`g3d-termd` pushes each initial `REPAINT`).
    Reconnected {
        restart: bool,
        instance: Option<String>,
        generation: Option<u64>,
    },
    /// Connection ended permanently (namespace stopped, `brain_failed`, instance changed, or no
    /// holder listening). `code` preserves structured wire/client codes (`brain_failed`, `exiting`,
    /// `unavailable`, `namespace_reset`, `holder_lost`).
    Disconnected {
        restart: bool,
        code: Option<String>,
        message: String,
    },
}

/// What [`Event::Disconnected`] says for a status follower whose namespace left on purpose
/// without saying which way: its notice is a last document with `daemon.exiting: true`, and
/// a daemon from before `daemon.exit_reason` names no cause.
pub const NAMESPACE_LEFT: &str =
    "the namespace left on purpose: its terminals are ended and nothing listens there now";

/// What [`Event::Disconnected`] says for a status follower whose namespace left on purpose:
/// [`NAMESPACE_LEFT`] with the last document's `daemon.exit_reason` (`stop`, `sigterm`,
/// `idle`) in parentheses, as the daemon's own `ERROR` `exiting` message carries it for a
/// connection that does not follow status. A reason that is not one short word is left out.
pub fn namespace_left(exit_reason: Option<&str>) -> String {
    let word = exit_reason.filter(|r| {
        !r.is_empty()
            && r.len() <= 32
            && r.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    match (word, NAMESPACE_LEFT.split_once(':')) {
        (Some(word), Some((head, tail))) => format!("{head} ({word}):{tail}"),
        _ => NAMESPACE_LEFT.to_owned(),
    }
}

/// Optional tuning for connection startup and per-request timeouts.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub termd_bin: Option<PathBuf>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            termd_bin: None,
            startup_timeout: Duration::from_secs(5),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }
}

#[derive(Clone, Debug)]
struct TrackedSub {
    id: String,
    handle: u32,
    mode: Mode,
    role: Role,
    history_rows: u32,
    flow: Option<Flow>,
    size: Option<(u16, u16)>,
    transient: bool,
    lease: Option<String>,
    viewport: Option<Size>,
    /// Monotonic reader-thread wire sequence of the latest role/ownership transition applied to
    /// this handle (`Subscribe`, `Take`, `Release`, `Resize(not_owner)`, `EVENT role`, or
    /// reconnect restore), so callers synchronizing out-of-band state never clobber a newer wire
    /// event.
    role_seq: u64,
    /// Reader-thread wire-ordered liveness of this handle's link (`false` after `EVENT link`
    /// `reconnecting`/`lost`/`ended` or offline mux subscribe until `EVENT link live` arrives).
    link_live: bool,
}

#[derive(Clone, Debug)]
struct DisconnectFatal {
    restart: bool,
    code: Option<String>,
    message: String,
}

impl DisconnectFatal {
    fn to_error(&self) -> Error {
        Error::Disconnected {
            restart: self.restart,
            code: self.code.clone(),
            message: self.message.clone(),
        }
    }
}

enum PendingEffect {
    None,
    Subscribe {
        id: String,
        mode: Mode,
        history_rows: u32,
        flow: Option<Flow>,
        transient: bool,
        viewport: Option<Size>,
    },
    Unsubscribe {
        handle: u32,
    },
    Take {
        handle: u32,
        size: Option<(u16, u16)>,
        transient: bool,
        lease: Option<String>,
    },
    Release {
        handle: u32,
    },
    Viewport {
        handle: u32,
        viewport: Size,
    },
    Resize {
        handle: u32,
        cols: u16,
        rows: u16,
    },
    Repaint {
        handle: u32,
    },
    StatusFollow {
        interval_ms: Option<u64>,
    },
    StatusUnfollow,
}

struct WireReply {
    res: Result<Vec<u8>, Error>,
    /// Reader-thread monotonic wire sequence stamped when this `REPLY` was routed (`0` when
    /// synthesized locally on disconnect without a wire reply).
    seq: u64,
    /// For [`PendingEffect::Repaint`], the handle's wire-ordered `link_live` flag sampled inside
    /// the reader thread when this `REPLY` arrived (before any following `EVENT link` frame in
    /// the same read batch can flip it).
    link_live: bool,
}

struct PendingReq {
    tx: mpsc::SyncSender<WireReply>,
    effect: PendingEffect,
}

struct ConnState {
    pending: HashMap<u64, PendingReq>,
    reconnecting: bool,
    fatal: Option<DisconnectFatal>,
}

struct SubTable {
    by_handle: BTreeMap<u32, TrackedSub>,
    status_follow: Option<Option<u64>>,
}

struct Shared {
    writer: Mutex<Option<UnixStream>>,
    reader_ctl: Mutex<Option<UnixStream>>,
    welcome: Mutex<Welcome>,
    max_frame: AtomicU64,
    next_req: AtomicU64,
    wire_seq: AtomicU64,
    conn: Mutex<ConnState>,
    conn_cv: Condvar,
    subs: Mutex<SubTable>,
    closed_by_client: AtomicBool,
    /// `true` strictly while `dial_for_reconnect` owns `reader_ctl` and is waiting on `WELCOME`.
    dialing: AtomicBool,
    /// Set by [`TermdHandle::redial`] under `reader_ctl` to abort a hung `dial_for_reconnect`
    /// and immediately dial `socket_path` fresh.
    redial_requested: AtomicBool,
    /// A status document said `daemon.exiting: true`: the close that follows is the
    /// namespace leaving, not a restart to ride.
    namespace_exiting: AtomicBool,
    /// That document's `daemon.exit_reason`, when it gave one (protocol 1.6).
    namespace_exit_reason: Mutex<Option<String>>,
    request_timeout_ms: AtomicU64,
}

impl Shared {
    fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms.load(Ordering::Relaxed).max(1))
    }

    fn max_frame_bytes(&self) -> usize {
        let val = self.max_frame.load(Ordering::Relaxed) as usize;
        if val > 0 {
            val
        } else {
            frame::DEFAULT_MAX_FRAME
        }
    }
}

/// Thread-safe (`Clone + Send + Sync`) request handle onto a [`Termd`] connection.
///
/// Any number of threads may clone a `TermdHandle` via [`Termd::handle`] and issue concurrent
/// requests; each call blocks only its own thread until its matching `REPLY` arrives or times out.
#[derive(Clone)]
pub struct TermdHandle {
    shared: Arc<Shared>,
}

impl TermdHandle {
    /// Latest `WELCOME` handshake received from the daemon (updated across reconnects).
    pub fn welcome(&self) -> Welcome {
        self.shared
            .welcome
            .lock()
            .expect("welcome mutex poisoned")
            .clone()
    }

    /// Adjusts the per-request reply timeout for subsequent calls.
    pub fn set_request_timeout(&self, timeout: Duration) {
        let millis = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        self.shared
            .request_timeout_ms
            .store(millis, Ordering::Relaxed);
    }

    /// Lists all live terminals in the connected namespace.
    pub fn list(&self) -> Result<Vec<TermInfo>, Error> {
        let reply: ListReply = self.request(WireOp::List {
            host: None,
            ns: None,
        })?;
        Ok(reply.terminals)
    }

    /// Lists terminals in `(host, ns)` (including `"*"` for all served namespaces) through a
    /// multiplexed bridge (`WELCOME.features` containing `"mux"`).
    pub fn list_remote(&self, host: &str, ns: &str) -> Result<Vec<RemoteTermInfo>, Error> {
        let reply: RemoteListReply = self.request(WireOp::List {
            host: Some(host),
            ns: Some(ns),
        })?;
        Ok(reply.terminals)
    }

    /// Starts (or adopts, with [`IfExists::Adopt`]) a terminal.
    pub fn create(&self, opts: &Create) -> Result<CreateReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(WireOp::Create(opts))
    }

    /// Pipelines `create` and `subscribe` in a single atomic socket write so `g3d-termd`
    /// registers this connection's subscription on the very next frame of its connection loop
    /// without waiting for a client round-trip (eliminating the host-side `create`-to-`subscribe`
    /// gap where startup `BEL` events could fire before a subscriber joined).
    pub fn create_and_subscribe(
        &self,
        create_opts: &Create,
        sub_opts: &Subscribe,
    ) -> Result<(CreateReply, Subscription), Error> {
        paths::validate_name("terminal id", &create_opts.id).map_err(Error::Start)?;
        paths::validate_name("terminal id", &sub_opts.id).map_err(Error::Start)?;

        let timeout = self.shared.request_timeout();
        let start = Instant::now();
        self.wait_until_writable()?;

        let req_create = self.shared.next_req.fetch_add(2, Ordering::Relaxed);
        let req_sub = req_create + 1;
        let create_bytes = frame::encode_json(
            ty::REQUEST,
            0,
            &WireRequest {
                req: req_create,
                op: WireOp::Create(create_opts),
            },
        );
        let sub_bytes = frame::encode_json(
            ty::REQUEST,
            0,
            &WireRequest {
                req: req_sub,
                op: WireOp::Subscribe(sub_opts),
            },
        );

        let max_frame = self.shared.max_frame_bytes();
        for (op_name, bytes) in [("create", &create_bytes), ("subscribe", &sub_bytes)] {
            let payload_len = bytes.len() - frame::HEADER_LEN;
            if payload_len > max_frame {
                return Err(Error::Wire(WireError::new(
                    code::TOO_LARGE,
                    format!(
                        "the `{op_name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                    ),
                )));
            }
        }

        let mut combined = Vec::with_capacity(create_bytes.len() + sub_bytes.len());
        combined.extend_from_slice(&create_bytes);
        combined.extend_from_slice(&sub_bytes);

        let (create_tx, create_rx) = mpsc::sync_channel(1);
        let (sub_tx, sub_rx) = mpsc::sync_channel(1);
        let sub_effect = PendingEffect::Subscribe {
            id: sub_opts.id.clone(),
            mode: sub_opts.mode,
            history_rows: sub_opts.history_rows.unwrap_or(0),
            flow: sub_opts.flow,
            transient: sub_opts.transient.unwrap_or(false),
            viewport: sub_opts.viewport,
        };
        {
            let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
            }
            state.pending.insert(
                req_create,
                PendingReq {
                    tx: create_tx,
                    effect: PendingEffect::None,
                },
            );
            state.pending.insert(
                req_sub,
                PendingReq {
                    tx: sub_tx,
                    effect: sub_effect,
                },
            );
        }

        let write_result = {
            let mut writer_guard = self.shared.writer.lock().expect("writer mutex poisoned");
            match writer_guard.as_mut() {
                Some(stream) => stream.write_all(&combined),
                None => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "socket reconnecting",
                )),
            }
        };

        if let Err(io_err) = write_result {
            let fatal = {
                let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                state.pending.remove(&req_create);
                state.pending.remove(&req_sub);
                state.fatal.clone()
            };
            if let Some(fatal) = fatal {
                return Err(fatal.to_error());
            }
            return Err(Error::Io(io_err));
        }

        let recv_reply = |rx: mpsc::Receiver<WireReply>,
                          req: u64,
                          op_name: &'static str|
         -> Result<Vec<u8>, Error> {
            let remaining = timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1));
            match rx.recv_timeout(remaining) {
                Ok(WireReply {
                    res: Ok(payload), ..
                }) => Ok(payload),
                Ok(WireReply { res: Err(err), .. }) => Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                    state.pending.remove(&req);
                    Err(Error::Timeout {
                        op: op_name,
                        timeout,
                    })
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.disconnected_err()),
            }
        };

        let create_res = recv_reply(create_rx, req_create, "create").and_then(|payload| {
            serde_json::from_slice::<CreateReply>(&payload)
                .map_err(|err| Error::Protocol(format!("create reply: {err}")))
        });
        let sub_res = recv_reply(sub_rx, req_sub, "subscribe").and_then(|payload| {
            serde_json::from_slice::<Subscription>(&payload)
                .map_err(|err| Error::Protocol(format!("subscribe reply: {err}")))
        });

        match (create_res, sub_res) {
            (Ok(created), Ok(sub)) => Ok((created, sub)),
            (Err(create_err), Ok(sub)) => {
                // `create` failed (e.g. `exists`), so tear down the pipelined subscription cleanly.
                let _ = self.unsubscribe(sub.handle);
                let mut table = self.shared.subs.lock().expect("subs mutex poisoned");
                table.by_handle.remove(&sub.handle);
                Err(create_err)
            }
            (Err(create_err), Err(_)) => Err(create_err),
            (Ok(_), Err(sub_err)) => Err(sub_err),
        }
    }

    /// Subscribes to terminal `id` in `raw` mode with `role`.
    ///
    /// When `role` is [`Role::Own`] and `size` is `Some((cols, rows))`, resizes the terminal as
    /// part of taking ownership. Active subscriptions are remembered and restored automatically
    /// across daemon restarts.
    pub fn subscribe(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
    ) -> Result<Subscription, Error> {
        let opts = Subscribe {
            id: id.to_owned(),
            mode: Mode::Raw,
            role,
            history_rows: (history_rows > 0).then_some(history_rows),
            flow: None,
            cols: size.map(|pair| pair.0),
            rows: size.map(|pair| pair.1),
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: None,
        };
        self.subscribe_with(&opts)
    }

    /// Subscribes with explicit [`Mode`], [`Flow`], and 1.9 ownership/viewport options.
    pub fn subscribe_with(&self, opts: &Subscribe) -> Result<Subscription, Error> {
        if self.welcome().has_feature("mux") {
            paths::validate_mux_id(&opts.id).map_err(Error::Start)?;
        } else {
            paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        }
        self.request_with_effect(
            WireOp::Subscribe(opts),
            PendingEffect::Subscribe {
                id: opts.id.clone(),
                mode: opts.mode,
                history_rows: opts.history_rows.unwrap_or(0),
                flow: opts.flow,
                transient: opts.transient.unwrap_or(false),
                viewport: opts.viewport,
            },
        )
    }

    /// Ends this connection's subscription on `handle`.
    pub fn unsubscribe(&self, handle: u32) -> Result<(), Error> {
        let _: EmptyReply = self.request_with_effect(
            WireOp::Unsubscribe { handle },
            PendingEffect::Unsubscribe { handle },
        )?;
        Ok(())
    }

    /// Promotes an `attach` subscription on `handle` to durable `own`, optionally resizing in one
    /// step.
    pub fn take(&self, handle: u32, size: Option<(u16, u16)>) -> Result<Role, Error> {
        let reply = self.take_with(
            handle,
            &TakeOptions {
                size,
                ..TakeOptions::default()
            },
        )?;
        Ok(reply.role)
    }

    /// Returns the reader-thread monotonic wire sequence of the latest role/ownership transition
    /// applied to `handle`, or `None` if `handle` is no longer tracked (`Event::Closed` /
    /// `unsubscribe`).
    pub fn handle_role_seq(&self, handle: u32) -> Option<u64> {
        self.shared
            .subs
            .lock()
            .expect("subs mutex poisoned")
            .by_handle
            .get(&handle)
            .map(|t| t.role_seq)
    }

    /// Returns the reader-thread wire-ordered subscription [`Role`] for `handle`, or `None` if
    /// `handle` is no longer tracked (`Event::Closed` / `unsubscribe`).
    pub fn handle_role(&self, handle: u32) -> Option<Role> {
        self.shared
            .subs
            .lock()
            .expect("subs mutex poisoned")
            .by_handle
            .get(&handle)
            .map(|t| t.role)
    }

    /// Returns whether `handle`'s link is currently `Live` as last observed on the reader thread
    /// in wire order (`false` if `handle` closed, subscribed offline on a mux bridge before
    /// `EVENT link live`, or received `EVENT link` `reconnecting`/`lost`/`ended`).
    pub fn handle_link_is_live(&self, handle: u32) -> bool {
        self.shared
            .subs
            .lock()
            .expect("subs mutex poisoned")
            .by_handle
            .get(&handle)
            .is_some_and(|t| t.link_live)
    }

    /// Promotes an `attach` subscription on `handle` to `own` with protocol 1.9 options
    /// (`if_vacant`, `transient`, `lease`, `recall`, and optional atomic resize).
    pub fn take_with(&self, handle: u32, opts: &TakeOptions) -> Result<TakeReply, Error> {
        self.take_with_seq(handle, opts).map(|(reply, _)| reply)
    }

    /// Same as [`Self::take_with`], also returning the reader-thread monotonic wire sequence
    /// stamped when the `REPLY` was routed so callers can guard against racing `EVENT role` frames.
    pub fn take_with_seq(
        &self,
        handle: u32,
        opts: &TakeOptions,
    ) -> Result<(TakeReply, u64), Error> {
        self.request_with_effect_seq(
            WireOp::Take {
                handle,
                cols: opts.size.map(|pair| pair.0),
                rows: opts.size.map(|pair| pair.1),
                if_vacant: opts.if_vacant.then_some(true),
                transient: opts.transient.then_some(true),
                lease: opts.lease.as_deref(),
                recall: opts.recall.then_some(true),
            },
            PendingEffect::Take {
                handle,
                size: opts.size,
                transient: opts.transient,
                lease: opts.lease.clone(),
            },
        )
        .map_err(|(err, _)| err)
    }

    /// (1.9, feature `release`) Gives up ownership on `handle` in place, demoting to `attach`
    /// (`lossy`), optionally restoring `restore` (or `pre_lease_size` for a transient lease).
    pub fn release(&self, handle: u32, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.release_with_seq(handle, restore)
            .map(|(reply, _)| reply)
            .map_err(|(err, _)| err)
    }

    /// Same as [`Self::release`], also returning the reader-thread monotonic wire sequence (`0` if
    /// no wire reply arrived) so callers can guard against racing `EVENT role` frames.
    pub fn release_with_seq(
        &self,
        handle: u32,
        restore: Option<(u16, u16)>,
    ) -> Result<(ReleaseReply, u64), (Error, u64)> {
        // Explicit release drops any cached recall token pre-send so a reconnect never recalls a
        // lease the caller asked to give up, while preserving `tracked.transient` until a wire
        // `REPLY` / `EVENT role` confirms demotion (preventing a pre-reply disconnect or
        // `too_large`/`busy` refusal from escalating a transient lessee into durable `Role::Own`).
        {
            let mut table = self.shared.subs.lock().expect("subs mutex poisoned");
            if let Some(tracked) = table.by_handle.get_mut(&handle) {
                tracked.lease = None;
            }
        }
        self.request_with_effect_seq(
            WireOp::Release {
                handle,
                restore: restore.map(|(cols, rows)| Size { cols, rows }),
            },
            PendingEffect::Release { handle },
        )
    }

    /// (1.9, feature `viewport`) Reports this subscriber's advisory viewport dimensions `(cols,
    /// rows)` without resizing the PTY.
    pub fn viewport(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        let _: EmptyReply = self.request_with_effect(
            WireOp::Viewport { handle, cols, rows },
            PendingEffect::Viewport {
                handle,
                viewport: Size { cols, rows },
            },
        )?;
        Ok(())
    }

    /// (1.9, feature `sync`) Input-ordered barrier answering with the terminal's `seq` once all
    /// earlier `INPUT`/`key`/`paste`/`mouse` operations on `handle` have entered its input queue.
    pub fn sync(&self, handle: u32) -> Result<SyncReply, Error> {
        self.request(WireOp::Sync { handle })
    }

    /// Resizes `handle` (requires [`Role::Own`]).
    pub fn resize(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        self.resize_with_seq(handle, cols, rows)
            .map_err(|(err, _)| err)
    }

    /// Same as [`Self::resize`], also returning the reader-thread monotonic wire sequence (`0` if
    /// no wire reply arrived) so callers can guard `not_owner` demotion against racing `EVENT role`
    /// frames.
    pub fn resize_with_seq(&self, handle: u32, cols: u16, rows: u16) -> Result<(), (Error, u64)> {
        let (_reply, _seq): (EmptyReply, u64) = self.request_with_effect_seq(
            WireOp::Resize { handle, cols, rows },
            PendingEffect::Resize { handle, cols, rows },
        )?;
        Ok(())
    }

    /// Requests a fresh `REPAINT` frame on `handle` (`mode: "raw"` subscriptions only).
    pub fn repaint(&self, handle: u32) -> Result<(), Error> {
        self.repaint_with_link_live(handle).map_err(|(err, _)| err)
    }

    /// Same as [`Self::repaint`], also returning the handle's wire-ordered `link_live` flag
    /// sampled inside the reader thread at the exact moment `REPLY` was routed (before any
    /// following `EVENT link` frame in the same read batch can flip it).
    pub fn repaint_with_link_live(&self, handle: u32) -> Result<(), (Error, bool)> {
        let (_reply, _seq, _live): (EmptyReply, u64, bool) = self
            .request_with_effect_meta(
                WireOp::Repaint {
                    handle,
                    history_rows: None,
                },
                PendingEffect::Repaint { handle },
            )
            .map_err(|(err, _seq, live)| (err, live))?;
        Ok(())
    }

    /// Captures terminal `opts.id`'s server-side screen (and optional scrollback) as plain or VT text.
    pub fn capture(&self, opts: &Capture) -> Result<CaptureReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(WireOp::Capture(opts))
    }

    /// Scrolls this connection's view into scrollback or returns to the live screen.
    pub fn view(&self, handle: u32, view: View) -> Result<ViewReply, Error> {
        let (delta, live) = match view {
            View::Delta(rows) => (Some(rows), None),
            View::Live => (None, Some(true)),
        };
        self.request(WireOp::View {
            handle,
            delta,
            live,
        })
    }

    /// Sends one W3C key event for `g3d-termd` to encode against the terminal's live modes.
    pub fn key(&self, handle: u32, key: &Key) -> Result<(), Error> {
        let _: WrittenReply = self.request(WireOp::Key { handle, key })?;
        Ok(())
    }

    /// Pastes `text` into `handle` (`allow_unsafe: true`, matching the browser wall's user-paste
    /// policy), streaming in chunks with `more: true` when `text` exceeds a single frame's budget.
    pub fn paste(&self, handle: u32, text: &str) -> Result<(), Error> {
        self.paste_checked(handle, text, true)
    }

    /// Pastes `text` into `handle`, letting the caller choose `allow_unsafe` (`false` refuses
    /// pastes containing unbracketed newlines or `ESC [ 201 ~` with `code::UNSAFE_PASTE`).
    pub fn paste_checked(&self, handle: u32, text: &str, allow_unsafe: bool) -> Result<(), Error> {
        let welcome = self.welcome();
        let max_frame = self.shared.max_frame_bytes();
        // A JSON control character escapes as 6 bytes (`\u0003`); leave 1 KiB headroom for the
        // JSON envelope so no chunk can ever exceed `max_frame`.
        let max_chunk = (max_frame.saturating_sub(1024) / 6).clamp(4, MAX_PASTE_CHUNK_CAP);

        if text.len() <= max_chunk || !welcome.has_feature("paste_stream") {
            let _: WrittenReply = self.request(WireOp::Paste {
                handle,
                text,
                allow_unsafe: allow_unsafe.then_some(true),
                more: None,
            })?;
            return Ok(());
        }

        let mut offset = 0usize;
        while offset < text.len() {
            let remaining = &text[offset..];
            let cut = floor_char_boundary(remaining, max_chunk);
            let chunk = &remaining[..cut];
            offset += cut;
            let has_more = offset < text.len();
            let allow = if offset == cut && allow_unsafe {
                Some(true)
            } else {
                None
            };
            let result: Result<WrittenReply, Error> = self.request(WireOp::Paste {
                handle,
                text: chunk,
                allow_unsafe: allow,
                more: has_more.then_some(true),
            });
            if let Err(err) = result {
                // PROTOCOL.md 1.5 ("paste"): when an open streamed paste is refused early while
                // `more: true` was set, a final chunk without `more` closes the refusal state.
                if has_more && matches!(err, Error::Wire(_)) {
                    let _: Result<WrittenReply, Error> = self.request(WireOp::Paste {
                        handle,
                        text: "",
                        allow_unsafe: None,
                        more: None,
                    });
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Sends one pointer event on `handle` (protocol 1.4).
    pub fn mouse(&self, handle: u32, ev: &Mouse) -> Result<(), Error> {
        let _: WrittenReply = self.request(WireOp::Mouse { handle, mouse: ev })?;
        Ok(())
    }

    /// Writes raw PTY input bytes to `handle` (`INPUT` data frames, chunked under `max_frame`).
    ///
    /// `INPUT` has no reply; subscription/buffer refusals arrive asynchronously as
    /// [`Event::TermError`].
    pub fn input(&self, handle: u32, bytes: &[u8]) -> Result<(), Error> {
        self.wait_until_writable()?;
        let max_payload = self.shared.max_frame_bytes().max(1);
        let mut writer_guard = self.shared.writer.lock().expect("writer mutex poisoned");
        let Some(stream) = writer_guard.as_mut() else {
            return Err(self.disconnected_err());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        for chunk in bytes.chunks(max_payload) {
            let encoded = frame::encode(ty::INPUT, handle, chunk);
            stream.write_all(&encoded)?;
        }
        Ok(())
    }

    /// Kills terminal `id` by the daemon's process-tree close rule (`SIGHUP` -> `SIGTERM` -> `SIGKILL`).
    pub fn kill(&self, id: &str) -> Result<(), Error> {
        let _: EmptyReply = self.request(WireOp::Kill { id, signal: None })?;
        Ok(())
    }

    /// Kills terminal `id` starting with `signal` (`"HUP"`, `"TERM"`, or `"KILL"`).
    pub fn kill_with_signal(&self, id: &str, signal: &str) -> Result<(), Error> {
        let _: EmptyReply = self.request(WireOp::Kill {
            id,
            signal: Some(signal),
        })?;
        Ok(())
    }

    /// Fetches the daemon's status document once.
    pub fn status(&self) -> Result<serde_json::Value, Error> {
        let reply: StatusReply = self.request(WireOp::Status)?;
        Ok(reply.status)
    }

    /// Subscribes to pushed [`Event::Status`] documents, returning the clamped interval in ms.
    pub fn status_follow(&self, interval_ms: Option<u64>) -> Result<u64, Error> {
        let reply: StatusFollowReply = self.request_with_effect(
            WireOp::StatusFollow { interval_ms },
            PendingEffect::StatusFollow { interval_ms },
        )?;
        Ok(reply.interval_ms)
    }

    /// Stops pushed [`Event::Status`] documents on this connection.
    pub fn status_unfollow(&self) -> Result<(), Error> {
        let _: EmptyReply =
            self.request_with_effect(WireOp::StatusUnfollow, PendingEffect::StatusUnfollow)?;
        Ok(())
    }

    /// Liveness round trip (`ping`).
    pub fn ping(&self) -> Result<(), Error> {
        let _: EmptyReply = self.request(WireOp::Ping)?;
        Ok(())
    }

    /// Triggers an immediate remote-link health check (`op: "probe"`, e.g. on OS wake or network
    /// path change) on a bus mux socket that supports it (`mux.sock`).
    pub fn probe(&self, reason: Option<&str>) -> Result<(), Error> {
        let _: EmptyReply = self.request(WireOp::Probe { reason })?;
        Ok(())
    }

    /// Aborts an in-flight reconnect dial (`dial_for_reconnect`) that is blocked waiting on a
    /// silent holder, causing the reader thread to close that socket and immediately dial
    /// `socket_path` fresh.
    ///
    /// Safe to call at any time (e.g. from OS wake/network hooks or an explicit user Retry
    /// action): when the client is not currently blocked inside a reconnect dial, this is a
    /// no-op and returns `false` without disturbing a live connection.
    pub fn redial(&self) -> bool {
        let Ok(mut guard) = self.shared.reader_ctl.lock() else {
            return false;
        };
        if !self.shared.dialing.load(Ordering::SeqCst)
            || self.shared.closed_by_client.load(Ordering::SeqCst)
        {
            return false;
        }
        self.shared.redial_requested.store(true, Ordering::SeqCst);
        if let Some(stream) = guard.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        true
    }

    /// Immediately closes this client connection without waiting for [`Termd`] to drop, waking any
    /// in-flight RPCs on other threads with a disconnect error.
    pub fn close(&self) {
        if let Ok(mut guard) = self.shared.reader_ctl.lock() {
            self.shared.closed_by_client.store(true, Ordering::SeqCst);
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        } else {
            self.shared.closed_by_client.store(true, Ordering::SeqCst);
        }
        self.shared.conn_cv.notify_all();
        if let Ok(mut guard) = self.shared.writer.lock() {
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        fail_all_pending(&self.shared, false, None, "client closed", true);
    }

    /// Kills every terminal in the connected namespace and stops the daemon.
    pub fn stop(&self) -> Result<(), Error> {
        self.shared.closed_by_client.store(true, Ordering::Release);
        let _: EmptyReply = self.request(WireOp::Stop)?;
        Ok(())
    }

    /// Starts an in-place daemon brain upgrade (or holder + brain with `holder = true`),
    /// returning the generation of the brain that accepted the upgrade.
    pub fn upgrade(&self, binary: Option<&Path>, holder: bool) -> Result<u64, Error> {
        let bin_str = binary.map(|path| path.display().to_string());
        let reply: UpgradeReply = self.request(WireOp::Upgrade {
            binary: bin_str.as_deref(),
            holder: holder.then_some(true),
        })?;
        Ok(reply.generation)
    }

    fn disconnected_err(&self) -> Error {
        let state = self.shared.conn.lock().expect("conn mutex poisoned");
        if let Some(ref fatal) = state.fatal {
            fatal.to_error()
        } else {
            Error::Disconnected {
                restart: false,
                code: None,
                message: "connection closed".into(),
            }
        }
    }

    fn wait_until_writable(&self) -> Result<(), Error> {
        let timeout = self.shared.request_timeout();
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
        while state.reconnecting {
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
            }
            if self.shared.closed_by_client.load(Ordering::Acquire) {
                return Err(Error::Disconnected {
                    restart: false,
                    code: None,
                    message: "client closed".into(),
                });
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(Error::Disconnected {
                    restart: true,
                    code: Some(code::RESTART.into()),
                    message: "timed out waiting for termd reconnect".into(),
                });
            };
            let (next_state, _) = self
                .shared
                .conn_cv
                .wait_timeout(state, remaining)
                .expect("conn mutex poisoned");
            state = next_state;
        }
        if let Some(ref fatal) = state.fatal {
            return Err(fatal.to_error());
        }
        Ok(())
    }

    fn request<T: DeserializeOwned>(&self, op: WireOp<'_>) -> Result<T, Error> {
        self.request_with_effect(op, PendingEffect::None)
    }

    fn request_with_effect<T: DeserializeOwned>(
        &self,
        op: WireOp<'_>,
        effect: PendingEffect,
    ) -> Result<T, Error> {
        self.request_with_effect_seq(op, effect)
            .map(|(val, _)| val)
            .map_err(|(err, _)| err)
    }

    fn request_with_effect_seq<T: DeserializeOwned>(
        &self,
        op: WireOp<'_>,
        effect: PendingEffect,
    ) -> Result<(T, u64), (Error, u64)> {
        self.request_with_effect_meta(op, effect)
            .map(|(val, seq, _)| (val, seq))
            .map_err(|(err, seq, _)| (err, seq))
    }

    fn request_with_effect_meta<T: DeserializeOwned>(
        &self,
        op: WireOp<'_>,
        effect: PendingEffect,
    ) -> Result<(T, u64, bool), (Error, u64, bool)> {
        let op_name = op.name();
        let timeout = self.shared.request_timeout();
        let start = Instant::now();
        self.wait_until_writable().map_err(|e| (e, 0, false))?;

        let req = self.shared.next_req.fetch_add(1, Ordering::Relaxed);
        let wire_bytes = frame::encode_json(ty::REQUEST, 0, &WireRequest { req, op });
        let payload_len = wire_bytes.len() - frame::HEADER_LEN;
        let max_frame = self.shared.max_frame_bytes();
        if payload_len > max_frame {
            return Err((
                Error::Wire(WireError::new(
                    code::TOO_LARGE,
                    format!(
                        "the `{op_name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                    ),
                )),
                0,
                false,
            ));
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
            if let Some(ref fatal) = state.fatal {
                return Err((fatal.to_error(), 0, false));
            }
            state.pending.insert(
                req,
                PendingReq {
                    tx: reply_tx,
                    effect,
                },
            );
        }

        let write_result = {
            let mut writer_guard = self.shared.writer.lock().expect("writer mutex poisoned");
            match writer_guard.as_mut() {
                Some(stream) => stream.write_all(&wire_bytes),
                None => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "socket reconnecting",
                )),
            }
        };

        if let Err(io_err) = write_result {
            let (removed, fatal) = {
                let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                (state.pending.remove(&req).is_some(), state.fatal.clone())
            };
            if !removed {
                if let Ok(WireReply {
                    res,
                    seq,
                    link_live,
                }) = reply_rx.try_recv()
                {
                    return match res {
                        Ok(payload) => serde_json::from_slice(&payload)
                            .map(|val| (val, seq, link_live))
                            .map_err(|err| {
                                (
                                    Error::Protocol(format!("{op_name} reply: {err}")),
                                    seq,
                                    link_live,
                                )
                            }),
                        Err(err) => Err((err, seq, link_live)),
                    };
                }
            }
            if let Some(fatal) = fatal {
                return Err((fatal.to_error(), 0, false));
            }
            return Err((Error::Io(io_err), 0, false));
        }

        let remaining = timeout
            .saturating_sub(start.elapsed())
            .max(Duration::from_millis(1));
        match reply_rx.recv_timeout(remaining) {
            Ok(WireReply {
                res: Ok(payload),
                seq,
                link_live,
            }) => serde_json::from_slice(&payload)
                .map(|val| (val, seq, link_live))
                .map_err(|err| {
                    (
                        Error::Protocol(format!("{op_name} reply: {err}")),
                        seq,
                        link_live,
                    )
                }),
            Ok(WireReply {
                res: Err(err),
                seq,
                link_live,
            }) => Err((err, seq, link_live)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                state.pending.remove(&req);
                Err((
                    Error::Timeout {
                        op: op_name,
                        timeout,
                    },
                    0,
                    false,
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err((self.disconnected_err(), 0, false)),
        }
    }
}

/// Live client connection to `g3d-termd` owning the event receiver and reader thread.
///
/// `Termd` dereferences to [`TermdHandle`], so all request methods (`list`, `create`,
/// `subscribe`, `key`, `paste`, ...) can be called directly on `Termd`, while [`Termd::handle`]
/// yields a `Clone + Send + Sync` handle for other threads.
pub struct Termd {
    handle: TermdHandle,
    events_rx: mpsc::Receiver<Event>,
    reader_thread: Option<JoinHandle<()>>,
}

impl std::ops::Deref for Termd {
    type Target = TermdHandle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl Drop for Termd {
    fn drop(&mut self) {
        // Set `closed_by_client` while holding `reader_ctl` so a concurrent `dial_for_reconnect`
        // either sees `closed_by_client == true` before blocking on `read()` or has its newly
        // registered `reader_ctl` socket shut down immediately here.
        if let Ok(mut guard) = self.handle.shared.reader_ctl.lock() {
            self.handle
                .shared
                .closed_by_client
                .store(true, Ordering::SeqCst);
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        } else {
            self.handle
                .shared
                .closed_by_client
                .store(true, Ordering::SeqCst);
        }
        self.handle.shared.conn_cv.notify_all();
        if let Ok(mut guard) = self.handle.shared.writer.lock() {
            if let Some(stream) = guard.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        if let Some(join) = self.reader_thread.take() {
            let _ = join.join();
        }
    }
}

impl Termd {
    /// Connects to `target`; if nothing listens, starts `g3d-termd` (`--ns <ns> --daemon` or
    /// `--socket <path> --daemon`) and retries until it answers.
    pub fn connect_or_start(
        target: &Target,
        client_name: &str,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        Self::connect_or_start_with(target, client_name, ConnectOptions::default(), wake)
    }

    /// Connects to `target` with custom [`ConnectOptions`], starting `g3d-termd` if not running.
    pub fn connect_or_start_with(
        target: &Target,
        client_name: &str,
        options: ConnectOptions,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        match dial_once(&socket_path, client_name) {
            Ok((sock, decoder, welcome)) => {
                return Self::spawn_session(
                    target.clone(),
                    client_name,
                    options,
                    sock,
                    decoder,
                    welcome,
                    wake,
                );
            }
            Err(err) if err.is_not_running() => {}
            Err(err) => return Err(err),
        }

        let bin = match options.termd_bin.as_deref() {
            Some(explicit) => {
                if !explicit.is_file() {
                    return Err(Error::Start(format!(
                        "g3d-termd binary does not exist at {}",
                        explicit.display()
                    )));
                }
                explicit.to_path_buf()
            }
            None => paths::find_termd().map_err(Error::Start)?,
        };

        let mut cmd = Command::new(&bin);
        cmd.args(target.daemon_args());
        scrub_spawn_env(&mut cmd);
        if let Some(dir) = target.explicit_termd_dir() {
            cmd.env("G3D_TERMD_DIR", dir);
        }
        let output = cmd
            .output()
            .map_err(|err| Error::Start(format!("failed to execute {}: {err}", bin.display())))?;
        let stderr_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        let deadline = Instant::now() + options.startup_timeout;
        let mut sleep_dur = Duration::from_millis(20);
        loop {
            match dial_once(&socket_path, client_name) {
                Ok((sock, decoder, welcome)) => {
                    return Self::spawn_session(
                        target.clone(),
                        client_name,
                        options,
                        sock,
                        decoder,
                        welcome,
                        wake,
                    );
                }
                Err(err) if err.is_not_running() && Instant::now() < deadline => {
                    thread::sleep(sleep_dur);
                    sleep_dur = (sleep_dur * 2).min(Duration::from_millis(200));
                }
                Err(err) => {
                    let log = target.log_path();
                    let log_tail = std::fs::read_to_string(&log)
                        .map(|contents| {
                            let mut lines: Vec<&str> = contents.lines().rev().take(10).collect();
                            lines.reverse();
                            lines.join("\n")
                        })
                        .unwrap_or_default();
                    let stderr_note = if stderr_msg.is_empty() {
                        String::new()
                    } else {
                        format!(" ({stderr_msg})")
                    };
                    return Err(Error::Start(format!(
                        "termd did not come up at {} ({err}); {} exited {}{stderr_note}; log {}:\n{log_tail}",
                        socket_path.display(),
                        bin.display(),
                        output.status,
                        log.display(),
                    )));
                }
            }
        }
    }

    /// Connects to an already-running daemon at `target` without starting one.
    pub fn connect(
        target: &Target,
        client_name: &str,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        Self::connect_with(target, client_name, ConnectOptions::default(), wake)
    }

    /// Connects to an already-running daemon at `target` with custom [`ConnectOptions`].
    pub fn connect_with(
        target: &Target,
        client_name: &str,
        options: ConnectOptions,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        let (sock, decoder, welcome) = dial_once(&socket_path, client_name)?;
        Self::spawn_session(
            target.clone(),
            client_name,
            options,
            sock,
            decoder,
            welcome,
            wake,
        )
    }

    /// Returns a `Clone + Send + Sync` handle for issuing requests from other threads.
    pub fn handle(&self) -> TermdHandle {
        self.handle.clone()
    }

    /// Ordered stream of everything `g3d-termd` sends that is not a `REPLY`.
    pub fn events(&self) -> &mpsc::Receiver<Event> {
        &self.events_rx
    }

    fn spawn_session(
        target: Target,
        client_name: &str,
        options: ConnectOptions,
        reader_sock: UnixStream,
        decoder: FrameDecoder,
        welcome: Welcome,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let writer_sock = reader_sock.try_clone()?;
        let ctl_sock = reader_sock.try_clone()?;
        let max_frame = welcome.max_frame;
        let req_ms = u64::try_from(options.request_timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);

        let shared = Arc::new(Shared {
            writer: Mutex::new(Some(writer_sock)),
            reader_ctl: Mutex::new(Some(ctl_sock)),
            welcome: Mutex::new(welcome),
            max_frame: AtomicU64::new(max_frame),
            next_req: AtomicU64::new(1),
            wire_seq: AtomicU64::new(1),
            conn: Mutex::new(ConnState {
                pending: HashMap::new(),
                reconnecting: false,
                fatal: None,
            }),
            conn_cv: Condvar::new(),
            subs: Mutex::new(SubTable {
                by_handle: BTreeMap::new(),
                status_follow: None,
            }),
            closed_by_client: AtomicBool::new(false),
            dialing: AtomicBool::new(false),
            redial_requested: AtomicBool::new(false),
            namespace_exiting: AtomicBool::new(false),
            namespace_exit_reason: Mutex::new(None),
            request_timeout_ms: AtomicU64::new(req_ms),
        });

        let (events_tx, events_rx) = mpsc::channel();
        let reader_shared = Arc::clone(&shared);
        let client_label = client_name.to_owned();
        let reader_thread = thread::Builder::new()
            .name("termd-reader".into())
            .spawn(move || {
                reader_loop(
                    reader_shared,
                    target,
                    client_label,
                    reader_sock,
                    decoder,
                    events_tx,
                    wake,
                );
            })
            .map_err(Error::Io)?;

        Ok(Termd {
            handle: TermdHandle { shared },
            events_rx,
            reader_thread: Some(reader_thread),
        })
    }
}

/// Strips inherited per-terminal/relay variables so a spawned `g3d-termd` starts cleanly,
/// and supplies a baseline system `PATH` when the parent GUI process has none (`env -i`).
fn scrub_spawn_env(cmd: &mut Command) {
    cmd.env_remove("G3D_TERMD_SOCKET");
    cmd.env_remove("G3D_TERMD_ID");
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str() {
            if name.starts_with("G3D_RELAY_") {
                cmd.env_remove(name);
            }
        }
    }
    if std::env::var_os("PATH").is_none_or(|p| p.is_empty()) {
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    }
}

/// Connects to `socket_path`, verifies directory ownership/mode and kernel peer UID, and completes
/// the `HELLO` / `WELCOME` handshake.
fn dial_once(
    socket_path: &Path,
    client_name: &str,
) -> Result<(UnixStream, FrameDecoder, Welcome), Error> {
    let uid = paths::current_uid();
    paths::check_socket_parent(socket_path, uid)?;
    let mut sock = UnixStream::connect(socket_path)?;
    if let Err(err) = paths::verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(Error::Io(err));
    }

    let handshake_limit = Some(Duration::from_secs(5));
    let _ = sock.set_read_timeout(handshake_limit);
    let _ = sock.set_write_timeout(handshake_limit);

    let hello = Hello {
        proto: PROTO,
        client: client_name.to_owned(),
    };
    // PROTOCOL.md ("Handshake"): a holder whose brain is failed answers `ERROR brain_failed`
    // immediately upon accept before reading `HELLO`; read the waiting frame even if `write_all`
    // fails so the structured `WireError` surfaces instead of `EPIPE`.
    let write_res = sock.write_all(&frame::encode_json(ty::HELLO, 0, &hello));
    let mut decoder = FrameDecoder::default();
    let read_res = read_next_frame(&mut sock, &mut decoder);

    let _ = sock.set_read_timeout(None);
    let _ = sock.set_write_timeout(None);

    let first_frame = match (read_res, write_res) {
        (Ok(frame), Ok(())) => frame,
        (Err(err @ Error::Wire(_)), _) => return Err(err),
        (Err(err), Ok(())) => return Err(err),
        (_, Err(write_err)) => return Err(Error::Io(write_err)),
    };

    if first_frame.ty != ty::WELCOME {
        return Err(Error::Protocol(format!(
            "expected WELCOME (0x81), got frame type {:#04x}",
            first_frame.ty
        )));
    }
    let welcome: Welcome = serde_json::from_slice(&first_frame.payload)
        .map_err(|err| Error::Protocol(format!("WELCOME JSON: {err}")))?;
    if welcome.proto[0] != PROTO[0] {
        return Err(Error::Protocol(format!(
            "unsupported daemon protocol major {}.{}",
            welcome.proto[0], welcome.proto[1]
        )));
    }
    if welcome.max_frame > 0 {
        decoder.set_max_frame(welcome.max_frame as usize);
    }
    Ok((sock, decoder, welcome))
}

enum DialOutcome {
    Connected(Box<(UnixStream, FrameDecoder, Welcome)>),
    Closed,
    Redial,
}

/// Connects to `socket_path` directly during reconnect recovery with no timeout cliff: while the
/// holder lives, `connect()` succeeds immediately and `HELLO` blocks in kernel `read()` until the
/// new brain answers `WELCOME`, the holder answers `ERROR brain_failed`/`exiting`,
/// [`TermdHandle::redial`] aborts the hung dial to try again, or `Termd::drop` shuts down
/// `shared.reader_ctl`.
fn dial_for_reconnect(
    shared: &Shared,
    socket_path: &Path,
    client_name: &str,
) -> Result<DialOutcome, Error> {
    if shared.closed_by_client.load(Ordering::Acquire) {
        return Ok(DialOutcome::Closed);
    }
    let uid = paths::current_uid();
    paths::check_socket_parent(socket_path, uid)?;
    let mut sock = UnixStream::connect(socket_path)?;
    if let Err(err) = paths::verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(Error::Io(err));
    }

    let ctl = sock.try_clone()?;
    {
        let mut guard = shared.reader_ctl.lock().expect("reader_ctl mutex poisoned");
        if shared.closed_by_client.load(Ordering::SeqCst) {
            let _ = sock.shutdown(Shutdown::Both);
            return Ok(DialOutcome::Closed);
        }
        shared.redial_requested.store(false, Ordering::SeqCst);
        shared.dialing.store(true, Ordering::SeqCst);
        *guard = Some(ctl);
    }

    let hello = Hello {
        proto: PROTO,
        client: client_name.to_owned(),
    };
    let write_res = sock.write_all(&frame::encode_json(ty::HELLO, 0, &hello));
    let mut decoder = FrameDecoder::default();
    let read_res = read_next_frame(&mut sock, &mut decoder);

    let (closed, redial) = {
        let mut guard = shared.reader_ctl.lock().expect("reader_ctl mutex poisoned");
        shared.dialing.store(false, Ordering::SeqCst);
        let redial = shared.redial_requested.swap(false, Ordering::SeqCst);
        let closed = shared.closed_by_client.load(Ordering::SeqCst);
        if closed || redial {
            *guard = None;
        }
        (closed, redial)
    };

    let first_frame = match decide_dial_frame(closed, redial, read_res, write_res)? {
        Ok(frame) => frame,
        Err(outcome) => {
            let _ = sock.shutdown(Shutdown::Both);
            return Ok(outcome);
        }
    };

    if first_frame.ty != ty::WELCOME {
        return Err(Error::Protocol(format!(
            "expected WELCOME (0x81), got frame type {:#04x}",
            first_frame.ty
        )));
    }
    let welcome: Welcome = serde_json::from_slice(&first_frame.payload)
        .map_err(|err| Error::Protocol(format!("WELCOME JSON: {err}")))?;
    if welcome.proto[0] != PROTO[0] {
        return Err(Error::Protocol(format!(
            "unsupported daemon protocol major {}.{}",
            welcome.proto[0], welcome.proto[1]
        )));
    }
    if welcome.max_frame > 0 {
        decoder.set_max_frame(welcome.max_frame as usize);
    }
    Ok(DialOutcome::Connected(Box::new((sock, decoder, welcome))))
}

fn decide_dial_frame(
    closed: bool,
    redial: bool,
    read_res: Result<Frame, Error>,
    write_res: io::Result<()>,
) -> Result<Result<Frame, DialOutcome>, Error> {
    if closed {
        return Ok(Err(DialOutcome::Closed));
    }
    if redial {
        return Ok(Err(DialOutcome::Redial));
    }
    extract_dial_frame(read_res, write_res).map(Ok)
}

fn extract_dial_frame(
    read_res: Result<Frame, Error>,
    write_res: io::Result<()>,
) -> Result<Frame, Error> {
    match (read_res, write_res) {
        (Ok(frame), Ok(())) => Ok(frame),
        (Err(err @ Error::Wire(_)), _) => Err(err),
        (Err(err), Ok(())) => Err(err),
        (_, Err(write_err)) => Err(Error::Io(write_err)),
    }
}

fn read_next_frame(sock: &mut UnixStream, decoder: &mut FrameDecoder) -> Result<Frame, Error> {
    let mut scratch = [0u8; 64 * 1024];
    loop {
        match decoder.next_frame() {
            Ok(Some(frame)) => {
                if frame.ty == ty::ERROR {
                    let wire_err: WireError = serde_json::from_slice(&frame.payload)
                        .map_err(|err| Error::Protocol(format!("ERROR JSON: {err}")))?;
                    return Err(Error::Wire(wire_err));
                }
                return Ok(frame);
            }
            Ok(None) => {}
            Err(err) => return Err(Error::Protocol(err.to_string())),
        }
        match sock.read(&mut scratch) {
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the connection",
                )));
            }
            Ok(count) => decoder.feed(&scratch[..count]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
}

fn push_event(tx: &mpsc::Sender<Event>, wake: &(dyn Fn() + Send), event: Event) -> bool {
    if tx.send(event).is_err() {
        return false;
    }
    wake();
    true
}

/// Sends a fire-and-forget request (used for `lagged` auto-repaint) without ever stalling the
/// reader thread if another thread is mid-write on `shared.writer`.
fn send_fire_and_forget_repaint(shared: &Arc<Shared>, handle: u32) {
    let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
    let wire_bytes = frame::encode_json(
        ty::REQUEST,
        0,
        &WireRequest {
            req,
            op: WireOp::Repaint {
                handle,
                history_rows: None,
            },
        },
    );
    if let Ok(mut guard) = shared.writer.try_lock() {
        if let Some(stream) = guard.as_mut() {
            let _ = stream.write_all(&wire_bytes);
        }
        return;
    }
    let shared_clone = Arc::clone(shared);
    let _ = thread::Builder::new()
        .name("termd-repaint".into())
        .spawn(move || {
            if let Ok(mut guard) = shared_clone.writer.lock() {
                if let Some(stream) = guard.as_mut() {
                    let _ = stream.write_all(&wire_bytes);
                }
            }
        });
}

fn reader_loop(
    shared: Arc<Shared>,
    target: Target,
    client_name: String,
    mut sock: UnixStream,
    mut decoder: FrameDecoder,
    events_tx: mpsc::Sender<Event>,
    wake: Box<dyn Fn() + Send>,
) {
    let mut buffered: VecDeque<Frame> = VecDeque::new();

    loop {
        let frame_res = if let Some(queued) = buffered.pop_front() {
            Ok(queued)
        } else {
            read_next_frame(&mut sock, &mut decoder)
        };

        let frame = match frame_res {
            Ok(frame) => frame,
            Err(drop_err) => {
                if shared.closed_by_client.load(Ordering::Acquire) {
                    fail_all_pending(&shared, false, None, "client closed", true);
                    return;
                }

                let verdict = match classify_drop(&drop_err) {
                    // A status follower was told by its last document, and gets no `ERROR`.
                    v if v.recoverable && shared.namespace_exiting.load(Ordering::Acquire) => {
                        let why = shared
                            .namespace_exit_reason
                            .lock()
                            .map(|r| r.clone())
                            .unwrap_or_default();
                        DropVerdict {
                            planned: false,
                            recoverable: false,
                            code: Some(code::EXITING.to_owned()),
                            reason: namespace_left(why.as_deref()),
                        }
                    }
                    verdict => verdict,
                };
                // Take down the dead writer and reader control clone, and wake any callers whose
                // requests were sent on the old connection (PROTOCOL.md: input and mutations are
                // at-most-once).
                if let Ok(mut writer_guard) = shared.writer.lock() {
                    *writer_guard = None;
                }
                if let Ok(mut ctl_guard) = shared.reader_ctl.lock() {
                    *ctl_guard = None;
                }
                if !verdict.recoverable {
                    fail_all_pending(
                        &shared,
                        verdict.planned,
                        verdict.code.as_deref(),
                        &verdict.reason,
                        true,
                    );
                    let _ = push_event(
                        &events_tx,
                        wake.as_ref(),
                        Event::Disconnected {
                            restart: verdict.planned,
                            code: verdict.code,
                            message: verdict.reason,
                        },
                    );
                    return;
                }

                begin_reconnecting(
                    &shared,
                    verdict.planned,
                    verdict.code.as_deref(),
                    &verdict.reason,
                );
                if !push_event(
                    &events_tx,
                    wake.as_ref(),
                    Event::Reconnecting {
                        planned: verdict.planned,
                        code: verdict.code.clone(),
                        reason: verdict.reason.clone(),
                    },
                ) {
                    return;
                }
                let (prev_instance, prev_generation) = {
                    let w = shared.welcome.lock().expect("welcome mutex poisoned");
                    (w.instance.clone(), w.generation)
                };

                match reconnect_and_restore(
                    &shared,
                    &target,
                    &client_name,
                    prev_instance.as_deref(),
                    prev_generation,
                ) {
                    Ok(Some((
                        new_sock,
                        new_decoder,
                        instance,
                        generation,
                        closed_handles,
                        role_changes,
                        early_frames,
                    ))) => {
                        sock = new_sock;
                        decoder = new_decoder;
                        buffered = early_frames;
                        if !push_event(
                            &events_tx,
                            wake.as_ref(),
                            Event::Reconnected {
                                restart: verdict.planned,
                                instance,
                                generation,
                            },
                        ) {
                            return;
                        }
                        for (handle, role, reason, wire_seq) in role_changes {
                            if !push_event(
                                &events_tx,
                                wake.as_ref(),
                                Event::Role {
                                    handle,
                                    role,
                                    reason,
                                    wire_seq,
                                },
                            ) {
                                return;
                            }
                        }
                        for dead_handle in closed_handles {
                            if !push_event(
                                &events_tx,
                                wake.as_ref(),
                                Event::Closed {
                                    handle: dead_handle,
                                },
                            ) {
                                return;
                            }
                        }
                        continue;
                    }
                    Ok(None) => {
                        // Client was dropped while waiting on the holder socket.
                        fail_all_pending(&shared, false, None, "client closed", true);
                        return;
                    }
                    Err(fatal) => {
                        if let Ok(mut ctl_guard) = shared.reader_ctl.lock() {
                            *ctl_guard = None;
                        }
                        fail_all_pending(
                            &shared,
                            fatal.restart,
                            fatal.code.as_deref(),
                            &fatal.message,
                            true,
                        );
                        let _ = push_event(
                            &events_tx,
                            wake.as_ref(),
                            Event::Disconnected {
                                restart: fatal.restart,
                                code: fatal.code,
                                message: fatal.message,
                            },
                        );
                        return;
                    }
                }
            }
        };

        if !route_frame(&shared, frame, &events_tx, wake.as_ref()) {
            return;
        }
    }
}

struct DropVerdict {
    planned: bool,
    recoverable: bool,
    code: Option<String>,
    reason: String,
}

fn classify_drop(err: &Error) -> DropVerdict {
    match err {
        Error::Wire(wire) => match wire.code.as_str() {
            code::RESTART => DropVerdict {
                planned: true,
                recoverable: true,
                code: Some(wire.code.clone()),
                reason: wire.message.clone(),
            },
            code::BRAIN_FAILED | code::EXITING | code::UNAVAILABLE | code::NO_DESCRIPTORS => {
                DropVerdict {
                    planned: false,
                    recoverable: false,
                    code: Some(wire.code.clone()),
                    reason: wire.message.clone(),
                }
            }
            _ => DropVerdict {
                planned: false,
                recoverable: false,
                code: Some(wire.code.clone()),
                reason: wire.to_string(),
            },
        },
        Error::Io(io_err) => DropVerdict {
            planned: false,
            recoverable: true,
            code: None,
            reason: io_err.to_string(),
        },
        Error::Protocol(msg) => DropVerdict {
            planned: false,
            recoverable: false,
            code: None,
            reason: format!("protocol: {msg}"),
        },
        other => DropVerdict {
            planned: false,
            recoverable: false,
            code: other.code().map(str::to_owned),
            reason: other.to_string(),
        },
    }
}

fn begin_reconnecting(shared: &Shared, restart: bool, code: Option<&str>, message: &str) {
    let mut state = shared.conn.lock().expect("conn mutex poisoned");
    state.reconnecting = true;
    for (_, pending) in state.pending.drain() {
        let _ = pending.tx.send(WireReply {
            res: Err(Error::Disconnected {
                restart,
                code: code.map(str::to_owned),
                message: message.to_owned(),
            }),
            seq: 0,
            link_live: false,
        });
    }
}

fn fail_all_pending(
    shared: &Shared,
    restart: bool,
    code: Option<&str>,
    message: &str,
    permanent: bool,
) {
    let mut state = shared.conn.lock().expect("conn mutex poisoned");
    state.reconnecting = false;
    let code_owned = code.map(str::to_owned);
    if permanent {
        state.fatal = Some(DisconnectFatal {
            restart,
            code: code_owned.clone(),
            message: message.to_owned(),
        });
    }
    for (_, pending) in state.pending.drain() {
        let _ = pending.tx.send(WireReply {
            res: Err(Error::Disconnected {
                restart,
                code: code_owned.clone(),
                message: message.to_owned(),
            }),
            seq: 0,
            link_live: false,
        });
    }
    shared.conn_cv.notify_all();
}

type RoleChangeNotice = (u32, Role, Option<String>, u64);

type RestoreOutcome = (
    UnixStream,
    FrameDecoder,
    Option<String>,
    Option<u64>,
    Vec<u32>,
    Vec<RoleChangeNotice>,
    VecDeque<Frame>,
);

fn reconnect_and_restore(
    shared: &Arc<Shared>,
    target: &Target,
    client_name: &str,
    prev_instance: Option<&str>,
    prev_generation: Option<u64>,
) -> Result<Option<RestoreOutcome>, DisconnectFatal> {
    let socket_path = target.resolve_socket().map_err(|msg| DisconnectFatal {
        restart: false,
        code: None,
        message: msg,
    })?;

    let mut eof_retries = 0usize;
    let (mut new_sock, mut new_decoder, welcome) = loop {
        match dial_for_reconnect(shared, &socket_path, client_name) {
            Ok(DialOutcome::Closed) => return Ok(None),
            Ok(DialOutcome::Redial) => {
                eof_retries = 0;
                continue;
            }
            Ok(DialOutcome::Connected(conn)) => {
                let (sock, dec, welcome) = *conn;
                if let Some(expected) = prev_instance {
                    if welcome.instance.as_deref() != Some(expected) {
                        let _ = sock.shutdown(Shutdown::Both);
                        return Err(DisconnectFatal {
                            restart: false,
                            code: Some(code::NAMESPACE_RESET.to_owned()),
                            message: "a different termd namespace instance answered: previous terminals are gone"
                                .into(),
                        });
                    }
                }
                break (sock, dec, welcome);
            }
            Err(err) if err.is_not_running() => {
                return Err(DisconnectFatal {
                    restart: false,
                    code: Some(code::HOLDER_LOST.to_owned()),
                    message: "nothing listens any more: the namespace and its terminals are gone"
                        .into(),
                });
            }
            // Structured holder/daemon errors (`brain_failed`, `exiting`, `unavailable`,
            // `no_descriptors`, ...): preserve code and message verbatim.
            Err(Error::Wire(wire)) => {
                return Err(DisconnectFatal {
                    restart: false,
                    code: Some(wire.code),
                    message: wire.message,
                });
            }
            Err(Error::Io(ref io_err)) if io_err.kind() == io::ErrorKind::PermissionDenied => {
                return Err(DisconnectFatal {
                    restart: false,
                    code: None,
                    message: format!("unsafe socket on reconnect: {io_err}"),
                });
            }
            // A freshly started brain can crash before answering `WELCOME` (or the holder can
            // exit just as we connected): dial again directly so either the next brain answers
            // in the holder's backlog, the holder answers `brain_failed`, or `ENOENT`/`ECONNREFUSED`
            // confirms the holder left.
            Err(Error::Io(ref io_err))
                if matches!(
                    io_err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                eof_retries += 1;
                if eof_retries >= MAX_HANDSHAKE_EOF_RETRIES {
                    return Err(DisconnectFatal {
                        restart: false,
                        code: None,
                        message: format!("daemon closed during reconnect handshake: {io_err}"),
                    });
                }
            }
            Err(err) => {
                return Err(DisconnectFatal {
                    restart: false,
                    code: err.code().map(str::to_owned),
                    message: err.to_string(),
                });
            }
        }
    };

    // Re-establish subscriptions before publishing the new writer socket, buffering any
    // interleaved frames (including each raw subscription's automatic initial `REPAINT`) in
    // arrival order.
    let _ = new_sock.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = new_sock.set_write_timeout(Some(Duration::from_secs(10)));

    let (subs_snapshot, status_follow) = {
        let table = shared.subs.lock().expect("subs mutex poisoned");
        (
            table.by_handle.values().cloned().collect::<Vec<_>>(),
            table.status_follow,
        )
    };

    let mut early_frames = VecDeque::new();
    let mut closed_handles = Vec::new();
    let mut role_changes = Vec::new();
    let mut updated_subs = BTreeMap::new();
    let generation_changed = matches!(
        (prev_generation, welcome.generation),
        (Some(old), Some(new)) if old != new
    );
    let is_mux = welcome.has_feature("mux");
    let supports_viewport = welcome.has_feature("viewport");
    let supports_lease_recall = welcome.has_feature("lease_recall");

    for mut tracked in subs_snapshot {
        let prev_role = tracked.role;
        let was_transient = tracked.transient;
        let saved_lease = if generation_changed {
            None
        } else {
            tracked.lease.clone()
        };
        let saved_size = tracked.size;
        if generation_changed {
            tracked.lease = None;
            if tracked.transient {
                tracked.transient = false;
                if tracked.role == Role::Own {
                    tracked.role = Role::Attach;
                    tracked.size = None;
                }
            }
        }
        // Transient owners and mux subscriptions always re-subscribe as `attach`:
        // - mux refuses `subscribe { role: "own" }` (`unsupported`)
        // - transient leases recall strictly via `take { transient: true, lease, recall: true }`
        //   when `lease_recall` is supported, so an invalidated lease never takes afresh.
        let want_recall = prev_role == Role::Own
            && was_transient
            && !generation_changed
            && supports_lease_recall
            && saved_lease.is_some();
        let want_role = if (is_mux || was_transient) && tracked.role == Role::Own {
            Role::Attach
        } else {
            tracked.role
        };
        let sub_req = Subscribe {
            id: tracked.id.clone(),
            mode: tracked.mode,
            role: want_role,
            history_rows: (tracked.history_rows > 0).then_some(tracked.history_rows),
            flow: tracked.flow,
            cols: if want_role == Role::Own {
                tracked.size.map(|s| s.0)
            } else {
                None
            },
            rows: if want_role == Role::Own {
                tracked.size.map(|s| s.1)
            } else {
                None
            },
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: if supports_viewport {
                tracked.viewport
            } else {
                None
            },
        };
        match sync_request_on_socket::<Subscription>(
            shared,
            &mut new_sock,
            &mut new_decoder,
            &mut early_frames,
            WireOp::Subscribe(&sub_req),
        ) {
            Ok(reply) => {
                tracked.handle = reply.handle;
                tracked.role = reply.role;
                if reply.role == Role::Own && reply.cols > 0 && reply.rows > 0 {
                    tracked.size = Some((reply.cols, reply.rows));
                } else {
                    tracked.size = None;
                }
                tracked.transient = false;
                tracked.lease = None;

                if want_recall && reply.role != Role::Watch {
                    if let Some(ref token) = saved_lease {
                        let take_op = WireOp::Take {
                            handle: reply.handle,
                            cols: saved_size.map(|s| s.0),
                            rows: saved_size.map(|s| s.1),
                            if_vacant: Some(true),
                            transient: Some(true),
                            lease: Some(token.as_str()),
                            recall: Some(true),
                        };
                        if let Ok(take_reply) = sync_request_on_socket::<TakeReply>(
                            shared,
                            &mut new_sock,
                            &mut new_decoder,
                            &mut early_frames,
                            take_op,
                        ) {
                            tracked.role = take_reply.role;
                            if take_reply.role == Role::Own {
                                tracked.size = take_reply.cols.zip(take_reply.rows).or(saved_size);
                                tracked.transient = take_reply.transient.unwrap_or(true);
                                tracked.lease = take_reply.lease.or(saved_lease);
                            }
                        }
                    }
                } else if reply.role == Role::Own {
                    tracked.transient = reply.transient.unwrap_or(false);
                    tracked.lease = if tracked.transient { reply.lease } else { None };
                }

                let seq = shared.wire_seq.fetch_add(1, Ordering::Relaxed);
                if tracked.role != prev_role {
                    let reason =
                        (was_transient && generation_changed && tracked.role == Role::Attach)
                            .then(|| "upgrade".to_owned());
                    role_changes.push((reply.handle, tracked.role, reason, seq));
                }
                tracked.role_seq = seq;
                tracked.link_live = !is_mux || (reply.cols > 0 && reply.rows > 0);
                updated_subs.insert(reply.handle, tracked);
            }
            Err(err) if err.is_code(code::NO_TERMINAL) => {
                closed_handles.push(tracked.handle);
            }
            Err(err) => {
                let _ = new_sock.shutdown(Shutdown::Both);
                return Err(DisconnectFatal {
                    restart: false,
                    code: err.code().map(str::to_owned),
                    message: format!("re-subscribe `{}` failed: {err}", tracked.id),
                });
            }
        }
    }

    if let Some(interval_ms) = status_follow {
        let _: Result<StatusFollowReply, Error> = sync_request_on_socket(
            shared,
            &mut new_sock,
            &mut new_decoder,
            &mut early_frames,
            WireOp::StatusFollow { interval_ms },
        );
    }

    let _ = new_sock.set_read_timeout(None);
    let _ = new_sock.set_write_timeout(None);

    let writer_clone = new_sock.try_clone().map_err(|err| DisconnectFatal {
        restart: false,
        code: None,
        message: err.to_string(),
    })?;
    let ctl_clone = new_sock.try_clone().map_err(|err| DisconnectFatal {
        restart: false,
        code: None,
        message: err.to_string(),
    })?;
    let instance = welcome.instance.clone();
    let generation = welcome.generation;
    let max_frame = welcome.max_frame;

    {
        let mut table = shared.subs.lock().expect("subs mutex poisoned");
        table.by_handle = updated_subs;
    }
    *shared.welcome.lock().expect("welcome mutex poisoned") = welcome;
    if max_frame > 0 {
        shared.max_frame.store(max_frame, Ordering::Relaxed);
    }
    {
        let mut ctl = shared.reader_ctl.lock().expect("reader_ctl mutex poisoned");
        if shared.closed_by_client.load(Ordering::SeqCst) {
            let _ = new_sock.shutdown(Shutdown::Both);
            return Ok(None);
        }
        *ctl = Some(ctl_clone);
    }
    *shared.writer.lock().expect("writer mutex poisoned") = Some(writer_clone);
    {
        let mut state = shared.conn.lock().expect("conn mutex poisoned");
        state.reconnecting = false;
        shared.conn_cv.notify_all();
    }

    Ok(Some((
        new_sock,
        new_decoder,
        instance,
        generation,
        closed_handles,
        role_changes,
        early_frames,
    )))
}

fn sync_request_on_socket<T: DeserializeOwned>(
    shared: &Shared,
    sock: &mut UnixStream,
    decoder: &mut FrameDecoder,
    early_frames: &mut VecDeque<Frame>,
    op: WireOp<'_>,
) -> Result<T, Error> {
    let op_name = op.name();
    let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
    let wire_bytes = frame::encode_json(ty::REQUEST, 0, &WireRequest { req, op });
    sock.write_all(&wire_bytes)?;
    loop {
        let frame = read_next_frame(sock, decoder)?;
        if frame.ty == ty::REPLY {
            let head: ReplyHead = serde_json::from_slice(&frame.payload)
                .map_err(|err| Error::Protocol(format!("REPLY JSON: {err}")))?;
            if head.req == req {
                if !head.ok {
                    let wire_err = head.error.unwrap_or_else(|| {
                        WireError::new("unknown", "reply ok=false without error object")
                    });
                    return Err(Error::Wire(wire_err));
                }
                return serde_json::from_slice(&frame.payload)
                    .map_err(|err| Error::Protocol(format!("{op_name} reply JSON: {err}")));
            }
        }
        early_frames.push_back(frame);
    }
}

/// Applies subscription-table updates for a completed `REPLY` strictly on the reader thread in
/// wire order, before any following `EVENT` (`role`, `closed`) or `ERROR restart` / reconnect
/// snapshot runs.
fn apply_pending_effect(
    shared: &Shared,
    effect: PendingEffect,
    outcome: &Result<Vec<u8>, Error>,
    wire_seq: u64,
) -> bool {
    match effect {
        PendingEffect::None => {}
        PendingEffect::Subscribe {
            id,
            mode,
            history_rows,
            flow,
            transient,
            viewport,
        } => {
            if let Ok(payload) = outcome {
                if let Ok(sub) = serde_json::from_slice::<Subscription>(payload) {
                    let recorded_size = if sub.role == Role::Own && sub.cols > 0 && sub.rows > 0 {
                        Some((sub.cols, sub.rows))
                    } else {
                        None
                    };
                    let is_transient = sub.role == Role::Own && sub.transient.unwrap_or(transient);
                    let is_mux = shared
                        .welcome
                        .lock()
                        .expect("welcome mutex poisoned")
                        .has_feature("mux");
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    table.by_handle.insert(
                        sub.handle,
                        TrackedSub {
                            id,
                            handle: sub.handle,
                            mode,
                            role: sub.role,
                            history_rows,
                            flow,
                            size: recorded_size,
                            transient: is_transient,
                            lease: if is_transient { sub.lease } else { None },
                            viewport,
                            role_seq: wire_seq,
                            link_live: !is_mux || (sub.cols > 0 && sub.rows > 0),
                        },
                    );
                }
            }
        }
        PendingEffect::Unsubscribe { handle } => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.by_handle.remove(&handle);
            }
        }
        PendingEffect::Take {
            handle,
            size,
            transient,
            lease,
        } => {
            if let Ok(payload) = outcome {
                if let Ok(reply) = serde_json::from_slice::<TakeReply>(payload) {
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    if let Some(tracked) = table.by_handle.get_mut(&handle) {
                        tracked.role = reply.role;
                        tracked.role_seq = wire_seq;
                        if reply.role == Role::Own {
                            if let Some(dims) = reply.cols.zip(reply.rows).or(size) {
                                tracked.size = Some(dims);
                            }
                            let is_transient = reply.transient.unwrap_or(transient);
                            tracked.transient = is_transient;
                            tracked.lease = if is_transient {
                                reply.lease.or(lease)
                            } else {
                                None
                            };
                        } else {
                            tracked.size = None;
                            tracked.transient = false;
                            tracked.lease = None;
                        }
                    }
                }
            }
        }
        PendingEffect::Release { handle } => match outcome {
            Ok(payload) => {
                if let Ok(reply) = serde_json::from_slice::<ReleaseReply>(payload) {
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    if let Some(tracked) = table.by_handle.get_mut(&handle) {
                        tracked.role = reply.role;
                        tracked.role_seq = wire_seq;
                        if reply.role != Role::Own {
                            tracked.size = None;
                            tracked.transient = false;
                            tracked.lease = None;
                        }
                    }
                }
            }
            Err(err) if err.is_code(code::NOT_OWNER) => {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    // Only demote `Own -> Attach` and advance `role_seq`: a handle already at
                    // `Watch` (or `Attach`) from a preceding `EVENT role` must never be promoted
                    // to `Attach` or have its `role_seq` bumped past that queued event.
                    if tracked.role == Role::Own {
                        tracked.role = Role::Attach;
                        tracked.role_seq = wire_seq;
                    }
                    tracked.size = None;
                    tracked.transient = false;
                    tracked.lease = None;
                }
            }
            Err(_) => {
                // Non-`not_owner` error carries no authoritative role change: drop any cached
                // recall token, preserve `tracked.transient` (so a transient lessee is never
                // escalated to durable `Own` on reconnect), and leave `tracked.role_seq` at the
                // last authoritative role transition (`<= wire_seq`).
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    tracked.lease = None;
                }
            }
        },
        PendingEffect::Viewport { handle, viewport } => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    tracked.viewport = Some(viewport);
                }
            }
        }
        PendingEffect::Resize { handle, cols, rows } => match outcome {
            Ok(_) => {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    if tracked.role == Role::Own {
                        tracked.size = Some((cols, rows));
                    }
                }
            }
            Err(err) if err.is_code(code::NOT_OWNER) => {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    // Only demote `Own -> Attach` and advance `role_seq`: a handle already at
                    // `Watch` (or `Attach`) from a preceding `EVENT role` must never be promoted
                    // to `Attach` or have its `role_seq` bumped past that queued event.
                    if tracked.role == Role::Own {
                        tracked.role = Role::Attach;
                        tracked.role_seq = wire_seq;
                    }
                    tracked.size = None;
                    tracked.transient = false;
                    tracked.lease = None;
                }
            }
            Err(_) => {}
        },
        PendingEffect::Repaint { handle } => {
            let table = shared.subs.lock().expect("subs mutex poisoned");
            return table.by_handle.get(&handle).is_some_and(|t| t.link_live);
        }
        PendingEffect::StatusFollow { interval_ms } => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.status_follow = Some(interval_ms);
            }
        }
        PendingEffect::StatusUnfollow => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.status_follow = None;
            }
        }
    }
    false
}

/// Routes a single decoded frame; returns `false` only if the host dropped its [`Event`] receiver.
fn route_frame(
    shared: &Arc<Shared>,
    frame: Frame,
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
) -> bool {
    match frame.ty {
        ty::REPLY => {
            if let Ok(head) = serde_json::from_slice::<ReplyHead>(&frame.payload) {
                let waiter = {
                    let mut state = shared.conn.lock().expect("conn mutex poisoned");
                    state.pending.remove(&head.req)
                };
                if let Some(pending) = waiter {
                    let outcome = if head.ok {
                        Ok(frame.payload)
                    } else {
                        let wire_err = head.error.unwrap_or_else(|| {
                            WireError::new("unknown", "reply ok=false without error object")
                        });
                        Err(Error::Wire(wire_err))
                    };
                    let seq = shared.wire_seq.fetch_add(1, Ordering::Relaxed);
                    let link_live = apply_pending_effect(shared, pending.effect, &outcome, seq);
                    let _ = pending.tx.send(WireReply {
                        res: outcome,
                        seq,
                        link_live,
                    });
                }
            }
            true
        }
        ty::OUTPUT => {
            if let Some((seq, bytes)) = frame::parse_output(&frame.payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Output {
                        handle: frame.stream,
                        seq,
                        bytes: bytes.to_vec(),
                    },
                );
            }
            true
        }
        ty::REPAINT => {
            if let Some((head, bytes)) = frame::parse_repaint(&frame.payload) {
                let is_view = (head.flags & frame::REPAINT_FLAG_VIEW) != 0;
                return push_event(
                    events_tx,
                    wake,
                    Event::Repaint {
                        handle: frame.stream,
                        seq: head.seq,
                        cols: head.cols,
                        rows: head.rows,
                        view: is_view,
                        bytes: bytes.to_vec(),
                    },
                );
            }
            true
        }
        ty::EVENT => route_json_event(shared, frame.stream, &frame.payload, events_tx, wake),
        // PROTOCOL.md ("Frame types"): unknown frame types are skipped without error.
        _ => true,
    }
}

#[derive(Deserialize)]
struct EvTag {
    ev: String,
}

#[derive(Deserialize)]
struct SizeEv {
    cols: u16,
    rows: u16,
    seq: u64,
}

#[derive(Deserialize)]
struct TitleEv {
    title: String,
}

#[derive(Deserialize)]
struct ModesEv {
    #[serde(default)]
    alt: bool,
    #[serde(default)]
    mouse: bool,
    #[serde(default)]
    mouse_sgr: bool,
    #[serde(default)]
    bracketed_paste: bool,
    #[serde(default)]
    app_cursor: bool,
    #[serde(default)]
    focus: bool,
}

#[derive(Deserialize)]
struct PwdEv {
    pwd: String,
}

#[derive(Deserialize)]
struct RoleEv {
    role: Role,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct OwnerEv {
    #[serde(default)]
    owner: Option<OwnerInfo>,
}

#[derive(Deserialize)]
struct WriterEv {
    #[serde(default)]
    writer: Option<WriterInfo>,
}

#[derive(Deserialize)]
struct LaggedEv {
    dropped: u64,
    seq: u64,
}

#[derive(Deserialize)]
struct ExitEv {
    #[serde(default)]
    code: Option<i32>,
    #[serde(default)]
    signal: Option<String>,
    seq: u64,
}

#[derive(Deserialize)]
struct UpgradeFailedEv {
    message: String,
}

fn route_json_event(
    shared: &Arc<Shared>,
    handle: u32,
    payload: &[u8],
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
) -> bool {
    let Ok(tag) = serde_json::from_slice::<EvTag>(payload) else {
        return true;
    };
    match tag.ev.as_str() {
        "size" => {
            if let Ok(ev) = serde_json::from_slice::<SizeEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Size {
                        handle,
                        cols: ev.cols,
                        rows: ev.rows,
                        seq: ev.seq,
                    },
                );
            }
        }
        "title" => {
            if let Ok(ev) = serde_json::from_slice::<TitleEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Title {
                        handle,
                        title: ev.title,
                    },
                );
            }
        }
        "modes" => {
            if let Ok(ev) = serde_json::from_slice::<ModesEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Modes {
                        handle,
                        alt: ev.alt,
                        mouse: ev.mouse,
                        mouse_sgr: ev.mouse_sgr,
                        bracketed_paste: ev.bracketed_paste,
                        app_cursor: ev.app_cursor,
                        focus: ev.focus,
                    },
                );
            }
        }
        "bell" => return push_event(events_tx, wake, Event::Bell { handle }),
        "pwd" => {
            if let Ok(ev) = serde_json::from_slice::<PwdEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Pwd {
                        handle,
                        pwd: ev.pwd,
                    },
                );
            }
        }
        "role" => {
            if let Ok(ev) = serde_json::from_slice::<RoleEv>(payload) {
                let seq = shared.wire_seq.fetch_add(1, Ordering::Relaxed);
                {
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    if let Some(tracked) = table.by_handle.get_mut(&handle) {
                        tracked.role = ev.role;
                        tracked.role_seq = seq;
                        if ev.role != Role::Own {
                            tracked.size = None;
                            tracked.transient = false;
                            tracked.lease = None;
                        }
                    }
                }
                return push_event(
                    events_tx,
                    wake,
                    Event::Role {
                        handle,
                        role: ev.role,
                        reason: ev.reason,
                        wire_seq: seq,
                    },
                );
            }
        }
        "owner" => {
            if let Ok(ev) = serde_json::from_slice::<OwnerEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Owner {
                        handle,
                        owner: ev.owner,
                    },
                );
            }
        }
        "writer" => {
            if let Ok(ev) = serde_json::from_slice::<WriterEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Writer {
                        handle,
                        writer: ev.writer,
                    },
                );
            }
        }
        "lagged" => {
            if let Ok(ev) = serde_json::from_slice::<LaggedEv>(payload) {
                let alive = push_event(
                    events_tx,
                    wake,
                    Event::Lagged {
                        handle,
                        dropped: ev.dropped,
                        seq: ev.seq,
                    },
                );
                send_fire_and_forget_repaint(shared, handle);
                return alive;
            }
        }
        "exit" => {
            if let Ok(ev) = serde_json::from_slice::<ExitEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::Exit {
                        handle,
                        code: ev.code,
                        signal: ev.signal,
                        seq: ev.seq,
                    },
                );
            }
        }
        "closed" => {
            {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.by_handle.remove(&handle);
            }
            return push_event(events_tx, wake, Event::Closed { handle });
        }
        "error" => {
            if let Ok(err) = serde_json::from_slice::<WireError>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::TermError {
                        handle,
                        code: err.code,
                        message: err.message,
                    },
                );
            }
        }
        "link" => {
            if let Ok(link) = serde_json::from_slice::<LinkEvent>(payload) {
                let is_live = matches!(link.state, LinkState::Live { .. });
                {
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    if let Some(tracked) = table.by_handle.get_mut(&handle) {
                        tracked.link_live = is_live;
                    }
                }
                return push_event(events_tx, wake, Event::Link { handle, link });
            }
        }
        "status" => {
            if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(payload) {
                // (1.6) A follower's notice that the namespace is leaving; the close is next.
                if doc
                    .pointer("/daemon/exiting")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
                {
                    if let Ok(mut why) = shared.namespace_exit_reason.lock() {
                        *why = doc
                            .pointer("/daemon/exit_reason")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                    }
                    shared.namespace_exiting.store(true, Ordering::Release);
                }
                return push_event(events_tx, wake, Event::Status(doc));
            }
        }
        "upgrade_failed" => {
            if let Ok(ev) = serde_json::from_slice::<UpgradeFailedEv>(payload) {
                return push_event(
                    events_tx,
                    wake,
                    Event::UpgradeFailed {
                        message: ev.message,
                    },
                );
            }
        }
        // Unknown events from future 1.x minors are ignored per PROTOCOL.md ("Events").
        _ => {}
    }
    true
}

fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    if max_bytes >= text.len() {
        return text.len();
    }
    let mut index = max_bytes;
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    if index == 0 {
        // Every UTF-8 scalar is at most 4 bytes; `max_chunk` is clamped >= 4, so this fallback
        // only guards callers passing a sub-character bound in unit tests.
        text.chars().next().map_or(0, char::len_utf8)
    } else {
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let path = PathBuf::from(format!("/tmp/g3d-ut-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("termd-mock.sock")
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mock_welcome(instance: &str, generation: u64, max_frame: u64) -> Welcome {
        Welcome {
            proto: [1, 5],
            daemon: "g3d-termd/mock".into(),
            engine: "mock-vt".into(),
            ns: Some("mock".into()),
            pid: Some(std::process::id()),
            features: vec![
                "raw".into(),
                "view".into(),
                "status".into(),
                "key".into(),
                "paste".into(),
                "option_as_alt".into(),
                "mouse".into(),
                "paste_stream".into(),
            ],
            max_frame,
            instance: Some(instance.into()),
            generation: Some(generation),
            holder: None,
        }
    }

    fn read_raw_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<Frame> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return Some(f);
            }
            match sock.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => dec.feed(&buf[..n]),
                Err(_) => return None,
            }
        }
    }

    #[test]
    fn early_brain_failed_error_before_hello_surfaces_wire_error() {
        let scratch = ScratchDir::new("brainfail");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let err = WireError::new(code::BRAIN_FAILED, "brain crashed 5 times");
            stream
                .write_all(&frame::encode_json(ty::ERROR, 0, &err))
                .unwrap();
            thread::sleep(Duration::from_millis(100));
        });

        let err = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {}))
            .err()
            .expect("must fail with brain_failed");
        assert!(err.is_code(code::BRAIN_FAILED), "got {err:?}");
        server.join().unwrap();
    }

    #[test]
    fn lagged_event_forwards_and_automatically_requests_repaint() {
        let scratch = ScratchDir::new("lagged");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (repaint_tx, repaint_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let hello = read_raw_frame(&mut stream, &mut dec).unwrap();
            assert_eq!(hello.ty, ty::HELLO);
            stream
                .write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 16 << 20),
                ))
                .unwrap();

            // Push a `lagged` event on handle 7.
            let lagged = serde_json::json!({"ev": "lagged", "dropped": 4096, "seq": 8192});
            stream
                .write_all(&frame::encode_json(ty::EVENT, 7, &lagged))
                .unwrap();

            // Expect the client's reader to automatically send a `repaint` request for handle 7.
            let repaint_req = read_raw_frame(&mut stream, &mut dec).unwrap();
            assert_eq!(repaint_req.ty, ty::REQUEST);
            let body: serde_json::Value = serde_json::from_slice(&repaint_req.payload).unwrap();
            assert_eq!(body["op"], "repaint");
            assert_eq!(body["handle"], 7);
            let req_id = body["req"].as_u64().unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": req_id, "ok": true}),
                ))
                .unwrap();
            repaint_tx.send(()).unwrap();
            // Hold open until client drops.
            let _ = read_raw_frame(&mut stream, &mut dec);
        });

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        let client = Termd::connect(
            &Target::socket(scratch.socket()),
            "ut",
            Box::new(move || {
                wakes_clone.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();

        let ev = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev,
            Event::Lagged {
                handle: 7,
                dropped: 4096,
                seq: 8192
            }
        );
        // `push_event` sends on `events_tx` and then invokes `wake` before sending `repaint`,
        // so waiting for `repaint_rx` orders `wake()` strictly before reading `wakes`.
        repaint_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn paste_streams_chunks_with_more_when_frame_limit_is_small() {
        let scratch = ScratchDir::new("paste");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (chunks_tx, chunks_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
            // max_frame = 1084 -> max_chunk = (1084 - 1024) / 6 = 10 bytes per chunk!
            stream
                .write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 1084),
                ))
                .unwrap();

            let mut received = Vec::new();
            while let Some(req_frame) = read_raw_frame(&mut stream, &mut dec) {
                let val: serde_json::Value = serde_json::from_slice(&req_frame.payload).unwrap();
                assert_eq!(val["op"], "paste");
                let text = val["text"].as_str().unwrap().to_owned();
                let more = val
                    .get("more")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let req_id = val["req"].as_u64().unwrap();
                stream
                    .write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": req_id, "ok": true, "written": text.len()}),
                    ))
                    .unwrap();
                received.push((text, more));
                if !more {
                    break;
                }
            }
            chunks_tx.send(received).unwrap();
            let _ = read_raw_frame(&mut stream, &mut dec);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let sample = "héllo-world-from-chunked-paste!";
        client.paste(9, sample).unwrap();

        let chunks = chunks_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            chunks.len() >= 3,
            "expected multiple chunks, got {chunks:?}"
        );
        for (_, more) in &chunks[..chunks.len() - 1] {
            assert!(*more);
        }
        assert!(!chunks.last().unwrap().1);
        let joined: String = chunks.into_iter().map(|(s, _)| s).collect();
        assert_eq!(joined, sample);

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn request_timeout_unblocks_caller_without_wedging_connection() {
        let scratch = ScratchDir::new("timeout");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 16 << 20),
                ))
                .unwrap();
            // Swallow first request without replying; answer second request (`ping`).
            let first = read_raw_frame(&mut stream, &mut dec).unwrap();
            let first_val: serde_json::Value = serde_json::from_slice(&first.payload).unwrap();
            assert_eq!(first_val["op"], "list");

            let second = read_raw_frame(&mut stream, &mut dec).unwrap();
            let second_val: serde_json::Value = serde_json::from_slice(&second.payload).unwrap();
            assert_eq!(second_val["op"], "ping");
            let req_id = second_val["req"].as_u64().unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": req_id, "ok": true}),
                ))
                .unwrap();
            let _ = read_raw_frame(&mut stream, &mut dec);
        });

        let opts = ConnectOptions {
            request_timeout: Duration::from_millis(80),
            ..ConnectOptions::default()
        };
        let client = Termd::connect_with(
            &Target::socket(scratch.socket()),
            "ut",
            opts,
            Box::new(|| {}),
        )
        .unwrap();
        let err = client.list().unwrap_err();
        assert!(
            matches!(err, Error::Timeout { op: "list", .. }),
            "got {err:?}"
        );

        client.set_request_timeout(Duration::from_secs(2));
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn unexpected_drop_reconnects_resubscribes_repaints_and_emits_reconnected() {
        let scratch = ScratchDir::new("reconn");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();

        let server = thread::spawn(move || {
            // Generation 1: accept, subscribe `t1` on handle 4, then drop abruptly!
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("same-inst", 1, 16 << 20),
            ))
            .unwrap();

            let sub_frame = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let sub_val: serde_json::Value = serde_json::from_slice(&sub_frame.payload).unwrap();
            assert_eq!(sub_val["op"], "subscribe");
            let req_id = sub_val["req"].as_u64().unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": req_id, "ok": true, "handle": 4, "role": "own", "seq": 0, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            // Wait until the client thread finishes recording the subscription in `shared.subs`
            // before dropping `s1`, avoiding a race where EOF triggers reconnect before
            // `subscribe_with` inserts the handle.
            drop_s1_rx.recv().unwrap();
            drop(s1); // Simulate unexpected brain crash!

            // Generation 2: accept reconnect, expect re-subscribe and push initial REPAINT
            // directly (no redundant `repaint` request after `subscribe`!).
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("same-inst", 2, 16 << 20),
            ))
            .unwrap();

            let resub = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let resub_val: serde_json::Value = serde_json::from_slice(&resub.payload).unwrap();
            assert_eq!(resub_val["op"], "subscribe");
            assert_eq!(resub_val["id"], "t1");
            assert_eq!(resub_val["role"], "own");
            let resub_req = resub_val["req"].as_u64().unwrap();
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": resub_req, "ok": true, "handle": 4, "role": "own", "seq": 10, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            // Daemon pushes automatic initial REPAINT immediately after subscribe REPLY.
            s2.write_all(&frame::encode_repaint(
                4,
                frame::RepaintHead {
                    seq: 10,
                    cols: 80,
                    rows: 24,
                    flags: 0,
                },
                b"restored",
            ))
            .unwrap();

            // Verify the client does NOT send a redundant `repaint` request; the next frame it
            // sends is the test's `ping` (or EOF on drop).
            let next = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let next_val: serde_json::Value = serde_json::from_slice(&next.payload).unwrap();
            assert_eq!(
                next_val["op"], "ping",
                "unexpected request after reconnect subscribe (redundant repaint?): {next_val}"
            );
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": next_val["req"], "ok": true}),
            ))
            .unwrap();

            let _ = read_raw_frame(&mut s2, &mut dec2);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe("t1", Role::Own, Some((80, 24)), 0)
            .unwrap();
        assert_eq!(sub.handle, 4);
        drop_s1_tx.send(()).unwrap();

        let ev0 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(
            matches!(ev0, Event::Reconnecting { planned: false, .. }),
            "expected Event::Reconnecting first, got {ev0:?}"
        );

        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            ev1,
            Event::Reconnected {
                restart: false,
                instance: Some("same-inst".into()),
                generation: Some(2),
            }
        );

        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            ev2,
            Event::Repaint {
                handle: 4,
                seq: 10,
                cols: 80,
                rows: 24,
                view: false,
                bytes: b"restored".to_vec(),
            }
        );

        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    /// A mock daemon for one client: it answers `HELLO` and the client's first `requests`
    /// requests, runs `script` (what the daemon sends as it leaves), closes, and then counts
    /// the connections made in the next 450 ms: a reconnect attempt (the first comes 100 ms
    /// after a close) would be one. Returns the `HELLO` it was sent and that count.
    fn leaving_daemon(
        listener: UnixListener,
        requests: usize,
        script: impl FnOnce(&mut UnixStream) + Send + 'static,
    ) -> thread::JoinHandle<(serde_json::Value, usize)> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let hello_frame = read_raw_frame(&mut stream, &mut dec).unwrap();
            assert_eq!(hello_frame.ty, ty::HELLO);
            let hello: serde_json::Value = serde_json::from_slice(&hello_frame.payload).unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 16 << 20),
                ))
                .unwrap();
            for _ in 0..requests {
                let request = read_raw_frame(&mut stream, &mut dec).unwrap();
                let body: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
                let reply = match body["op"].as_str() {
                    Some("subscribe") => serde_json::json!({
                        "req": body["req"], "ok": true, "handle": 4, "role": "own",
                        "seq": 0, "cols": 80, "rows": 24
                    }),
                    Some("status_follow") => serde_json::json!({
                        "req": body["req"], "ok": true, "interval_ms": 500
                    }),
                    _ => serde_json::json!({"req": body["req"], "ok": true}),
                };
                stream
                    .write_all(&frame::encode_json(ty::REPLY, 0, &reply))
                    .unwrap();
            }
            script(&mut stream);
            drop(stream);

            listener.set_nonblocking(true).unwrap();
            let until = Instant::now() + Duration::from_millis(450);
            let mut reconnects = 0;
            let mut held = Vec::new();
            while Instant::now() < until {
                match listener.accept() {
                    Ok((conn, _)) => {
                        reconnects += 1;
                        held.push(conn);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
            drop(held);
            (hello, reconnects)
        })
    }

    #[test]
    fn error_exiting_ends_at_once_with_the_daemons_message_and_no_reconnect() {
        const LEAVING: &str =
            "the namespace is leaving (stop): its terminals are ended and nothing will listen here";
        let scratch = ScratchDir::new("exiting");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = leaving_daemon(listener, 1, |stream| {
            // Behind what was already queued for the connection: its terminal's last frame.
            stream
                .write_all(&frame::encode_output(4, 7, b"bye"))
                .unwrap();
            let leaving = WireError::new(code::EXITING, LEAVING);
            stream
                .write_all(&frame::encode_json(ty::ERROR, 0, &leaving))
                .unwrap();
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        client
            .subscribe("t1", Role::Own, Some((80, 24)), 0)
            .unwrap();
        let told = Instant::now();
        let last = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            last,
            Event::Output {
                handle: 4,
                seq: 7,
                bytes: b"bye".to_vec()
            }
        );
        // No backoff before it: the first reconnect attempt would wait 100 ms.
        let ended = client
            .events()
            .recv_timeout(Duration::from_millis(90))
            .unwrap();
        assert_eq!(
            ended,
            Event::Disconnected {
                restart: false,
                code: Some(code::EXITING.to_owned()),
                message: LEAVING.to_owned(),
            },
            "after {:?}",
            told.elapsed()
        );
        // It is permanent: a request fails with the same structured code and words, at once.
        let err = client.list().expect_err("no daemon to ask");
        assert!(err.is_code(code::EXITING), "got {err:?}");
        assert!(
            matches!(
                &err,
                Error::Disconnected {
                    restart: false,
                    code: Some(c),
                    message,
                } if c == code::EXITING && message == LEAVING
            ),
            "got {err:?}"
        );

        let (hello, reconnects) = server.join().unwrap();
        assert_eq!(
            reconnects, 0,
            "`exiting` means there is nothing to reconnect to"
        );
        assert_eq!(
            hello["proto"],
            serde_json::json!(PROTO),
            "the HELLO this client sends"
        );
    }

    /// A connection that follows the status document, closed after a document whose
    /// `daemon.exiting` is `exiting` (with `exit_reason`, when given, beside it): the events
    /// after the documents, and the reconnects tried.
    fn follower_closed_after_a_document(
        tag: &str,
        exiting: bool,
        exit_reason: Option<&'static str>,
    ) -> (Vec<Event>, usize) {
        let scratch = ScratchDir::new(tag);
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = leaving_daemon(listener, 2, move |stream| {
            for last in [false, exiting] {
                let mut doc = serde_json::json!({
                    "ev": "status", "at": 1, "terminals": [], "errors": [],
                    "daemon": {"ns": "mock", "instance": "inst-1", "exiting": last},
                });
                if let (true, Some(why)) = (last, exit_reason) {
                    doc["daemon"]["exit_reason"] = serde_json::json!(why);
                }
                stream
                    .write_all(&frame::encode_json(ty::EVENT, 0, &doc))
                    .unwrap();
            }
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        client
            .subscribe("t1", Role::Own, Some((80, 24)), 0)
            .unwrap();
        client.status_follow(Some(500)).unwrap();
        for _ in 0..2 {
            let doc = client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            assert!(matches!(doc, Event::Status(_)), "got {doc:?}");
        }
        let mut after = Vec::new();
        while let Ok(ev) = client.events().recv_timeout(Duration::from_millis(90)) {
            after.push(ev);
        }
        let (_, reconnects) = server.join().unwrap();
        drop(client);
        (after, reconnects)
    }

    #[test]
    fn a_status_follower_ends_on_the_close_after_its_exiting_document() {
        // The follower's notice is its last document: no `ERROR` follows it, only the close.
        // A daemon from before `daemon.exit_reason` says it is leaving and not which way.
        let (after, reconnects) = follower_closed_after_a_document("exitdoc", true, None);
        assert_eq!(
            after,
            vec![Event::Disconnected {
                restart: false,
                code: Some(code::EXITING.to_owned()),
                message: NAMESPACE_LEFT.to_owned(),
            }]
        );
        assert_eq!(
            reconnects, 0,
            "a namespace that said it was leaving is not redialled"
        );

        // With the reason, the message carries it as the daemon's own `ERROR` does.
        for (tag, why) in [
            ("exitstop", "stop"),
            ("exitterm", "sigterm"),
            ("exitidle", "idle"),
        ] {
            let (after, reconnects) = follower_closed_after_a_document(tag, true, Some(why));
            assert_eq!(
                after,
                vec![Event::Disconnected {
                    restart: false,
                    code: Some(code::EXITING.to_owned()),
                    message: format!(
                        "the namespace left on purpose ({why}): its terminals are ended and nothing listens there now"
                    ),
                }]
            );
            assert_eq!(reconnects, 0, "{why}");
        }
        // Not a word: left out, and still an end on purpose.
        assert_eq!(namespace_left(Some("two words")), NAMESPACE_LEFT);
        assert_eq!(namespace_left(Some("")), NAMESPACE_LEFT);

        // The same close after a document that did not say so is a crash: emit Reconnecting
        // immediately and dial the holder directly (waiting in its backlog with no verdict yet).
        let (after, reconnects) = follower_closed_after_a_document("crashdoc", false, None);
        assert!(
            after.len() == 1 && matches!(after[0], Event::Reconnecting { planned: false, .. }),
            "expected immediate Event::Reconnecting while waiting on holder, got {after:?}"
        );
        assert_eq!(
            reconnects, 1,
            "direct holder connect opens one connection and waits cleanly: {reconnects}"
        );
    }

    #[test]
    fn any_1_x_welcome_is_accepted_and_another_major_is_not() {
        for (tag, proto, accepted) in [
            ("w15", [1, 5], true),
            ("w19", [1, 9], true),
            ("w20", [2, 0], false),
        ] {
            let scratch = ScratchDir::new(tag);
            let listener = UnixListener::bind(scratch.socket()).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut dec = FrameDecoder::default();
                let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
                let welcome = Welcome {
                    proto,
                    ..mock_welcome("inst-1", 1, 16 << 20)
                };
                stream
                    .write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                    .unwrap();
                let _ = read_raw_frame(&mut stream, &mut dec);
            });
            let outcome = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {}));
            match outcome {
                Ok(client) => {
                    assert!(accepted, "a {proto:?} WELCOME was accepted");
                    assert_eq!(client.welcome().proto, proto);
                    drop(client);
                }
                Err(err) => {
                    assert!(!accepted, "a {proto:?} WELCOME was refused: {err}");
                    assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
                }
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn reconnect_preserves_brain_failed_unavailable_and_namespace_reset_codes() {
        // 1. `brain_failed` on reconnect preserves `code::BRAIN_FAILED` without timeout flattening.
        {
            let scratch = ScratchDir::new("bfrec");
            let listener = UnixListener::bind(scratch.socket()).unwrap();
            let server = thread::spawn(move || {
                let (mut s1, _) = listener.accept().unwrap();
                let mut dec = FrameDecoder::default();
                let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
                s1.write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 16 << 20),
                ))
                .unwrap();
                let _ = read_raw_frame(&mut s1, &mut dec); // wait for ping before dropping
                s1.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &WireError::new(code::RESTART, "replacing brain"),
                ))
                .unwrap();
                drop(s1);

                let (mut s2, _) = listener.accept().unwrap();
                s2.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &WireError::new(code::BRAIN_FAILED, "brain crashed 5 times"),
                ))
                .unwrap();
                thread::sleep(Duration::from_millis(50));
            });

            let client =
                Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
            let _ = client.ping();

            let ev1 = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(
                matches!(
                    &ev1,
                    Event::Reconnecting {
                        planned: true,
                        code: Some(c),
                        ..
                    } if c == code::RESTART
                ),
                "got {ev1:?}"
            );
            let ev2 = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                ev2,
                Event::Disconnected {
                    restart: false,
                    code: Some(code::BRAIN_FAILED.to_owned()),
                    message: "brain crashed 5 times".into(),
                }
            );
            let rpc_err = client.list().unwrap_err();
            assert!(rpc_err.is_code(code::BRAIN_FAILED), "got {rpc_err:?}");
            drop(client);
            server.join().unwrap();
        }

        // 2. `unavailable` on reconnect preserves `code::UNAVAILABLE`.
        {
            let scratch = ScratchDir::new("unavail");
            let listener = UnixListener::bind(scratch.socket()).unwrap();
            let server = thread::spawn(move || {
                let (mut s1, _) = listener.accept().unwrap();
                let mut dec = FrameDecoder::default();
                let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
                s1.write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 16 << 20),
                ))
                .unwrap();
                s1.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &WireError::new(code::UNAVAILABLE, "remote host offline"),
                ))
                .unwrap();
                drop(s1);
            });
            let client =
                Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
            let ev = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                ev,
                Event::Disconnected {
                    restart: false,
                    code: Some(code::UNAVAILABLE.to_owned()),
                    message: "remote host offline".into(),
                }
            );
            assert!(client.list().unwrap_err().is_code(code::UNAVAILABLE));
            drop(client);
            server.join().unwrap();
        }

        // 3. Different `WELCOME.instance` on reconnect preserves `code::NAMESPACE_RESET`.
        {
            let scratch = ScratchDir::new("nsreset");
            let listener = UnixListener::bind(scratch.socket()).unwrap();
            let server = thread::spawn(move || {
                let (mut s1, _) = listener.accept().unwrap();
                let mut dec = FrameDecoder::default();
                let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
                s1.write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-old", 1, 16 << 20),
                ))
                .unwrap();
                drop(s1);

                let (mut s2, _) = listener.accept().unwrap();
                let mut dec2 = FrameDecoder::default();
                let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
                s2.write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-new", 1, 16 << 20),
                ))
                .unwrap();
            });
            let client =
                Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
            let ev1 = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(matches!(ev1, Event::Reconnecting { planned: false, .. }));
            let ev2 = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(
                matches!(
                    &ev2,
                    Event::Disconnected {
                        restart: false,
                        code: Some(c),
                        ..
                    } if c == code::NAMESPACE_RESET
                ),
                "got {ev2:?}"
            );
            assert!(client.list().unwrap_err().is_code(code::NAMESPACE_RESET));
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn direct_holder_connect_waits_without_timeout_cliff_and_unblocks_on_drop() {
        let scratch = ScratchDir::new("holddrop");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (reconn_tx, reconn_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-hold", 1, 16 << 20),
            ))
            .unwrap();
            drop(s1);

            // Simulate a holder accepting into backlog without answering `WELCOME` yet.
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let hello = read_raw_frame(&mut s2, &mut dec2).unwrap();
            assert_eq!(hello.ty, ty::HELLO);
            reconn_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let ev = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(ev, Event::Reconnecting { planned: false, .. }));
        reconn_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Dropping the client while blocked waiting for `WELCOME` must unblock promptly.
        let started = Instant::now();
        drop(client);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "drop stalled for {:?}",
            started.elapsed()
        );
        let _ = release_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn mux_subscribe_accepts_remote_ids_missing_dims_and_routes_link_and_probe() {
        let scratch = ScratchDir::new("mux");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
            let mut welcome = mock_welcome("mux-inst", 1, 16 << 20);
            welcome.features.push("mux".into());
            welcome.features.push("link_state".into());
            stream
                .write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();

            // Subscribe while remote host is offline: REPLY omits seq/cols/rows, followed by
            // `EVENT link {state:"reconnecting"}`.
            let sub_frame = read_raw_frame(&mut stream, &mut dec).unwrap();
            let sub_val: serde_json::Value = serde_json::from_slice(&sub_frame.payload).unwrap();
            assert_eq!(sub_val["op"], "subscribe");
            assert_eq!(sub_val["id"], "peer-a/rs-wall/t1");
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": sub_val["req"], "ok": true, "handle": 11, "role": "attach"}),
                ))
                .unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::EVENT,
                    11,
                    &serde_json::json!({
                        "ev": "link",
                        "state": "reconnecting",
                        "host": "peer-a",
                        "ns": "rs-wall",
                        "terminal": "t1",
                        "reason": "host_offline"
                    }),
                ))
                .unwrap();

            // Receive `probe` on stream 0 and answer with `link live` + `REPAINT`.
            let probe_frame = read_raw_frame(&mut stream, &mut dec).unwrap();
            let probe_val: serde_json::Value =
                serde_json::from_slice(&probe_frame.payload).unwrap();
            assert_eq!(probe_val["op"], "probe");
            assert_eq!(probe_val["reason"], "wake");
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": probe_val["req"], "ok": true}),
                ))
                .unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::EVENT,
                    11,
                    &serde_json::json!({
                        "ev": "link",
                        "state": "live",
                        "host": "peer-a",
                        "ns": "rs-wall",
                        "terminal": "t1",
                        "instance": "remote-inst",
                        "generation": 4
                    }),
                ))
                .unwrap();
            stream
                .write_all(&frame::encode_repaint(
                    11,
                    frame::RepaintHead {
                        seq: 99,
                        cols: 100,
                        rows: 30,
                        flags: 0,
                    },
                    b"hello-remote",
                ))
                .unwrap();
            let _ = read_raw_frame(&mut stream, &mut dec);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe_with(&Subscribe {
                flow: Some(Flow::Lossy),
                ..Subscribe::raw("peer-a/rs-wall/t1", Role::Attach)
            })
            .unwrap();
        assert_eq!(sub.handle, 11);
        assert_eq!((sub.cols, sub.rows), (0, 0));

        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev1,
            Event::Link {
                handle: 11,
                link: LinkEvent {
                    host: Some("peer-a".into()),
                    ns: Some("rs-wall".into()),
                    terminal: Some("t1".into()),
                    state: LinkState::Reconnecting {
                        reason: Some("host_offline".into()),
                    },
                },
            }
        );

        client.probe(Some("wake")).unwrap();
        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev2,
            Event::Link {
                handle: 11,
                link: LinkEvent {
                    host: Some("peer-a".into()),
                    ns: Some("rs-wall".into()),
                    terminal: Some("t1".into()),
                    state: LinkState::Live {
                        instance: Some("remote-inst".into()),
                        generation: Some(4),
                    },
                },
            }
        );
        let ev3 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            ev3,
            Event::Repaint {
                handle: 11,
                cols: 100,
                rows: 30,
                ..
            }
        ));

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn redial_aborts_blocked_holder_dial_and_reconnects_fresh() {
        let scratch = ScratchDir::new("redial-hung");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (hung_tx, hung_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            // Connection 1: live, then unplanned EOF to trigger direct reconnect.
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-redial", 1, 0),
            ))
            .unwrap();
            drop(s1);

            // Connection 2: silent holder that accepts and reads HELLO, then blocks forever.
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            hung_tx.send(()).unwrap();

            // Connection 3: fresh dial after `redial()` answers WELCOME immediately.
            let (mut s3, _) = listener.accept().unwrap();
            let mut dec3 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
            s3.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-redial", 2, 0),
            ))
            .unwrap();
            // Keep both alive until the client drops.
            let _ = read_raw_frame(&mut s3, &mut dec3);
            drop(s2);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        // Calling `redial()` on a live connection is a no-op.
        assert!(!client.handle().redial());

        // Wait until connection 1 dropped and connection 2 is hung inside `dial_for_reconnect`.
        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(ev1, Event::Reconnecting { .. }));
        hung_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // `redial()` aborts the hung dial and immediately connects on connection 3.
        assert!(client.handle().redial());
        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(
            ev2,
            Event::Reconnected {
                generation: Some(2),
                ..
            }
        ));

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn dial_for_reconnect_redial_wins_over_late_welcome_on_shut_down_socket() {
        let welcome_frame = Frame {
            ty: ty::WELCOME,
            flags: 0,
            stream: 0,
            payload: serde_json::to_vec(&mock_welcome("inst-race", 2, 0)).unwrap(),
        };
        let decision = decide_dial_frame(false, true, Ok(welcome_frame), Ok(())).unwrap();
        assert!(
            matches!(decision, Err(DialOutcome::Redial)),
            "redial() shutting down the socket after read_next_frame returned WELCOME must force Redial, not Connected"
        );

        let closed_decision = decide_dial_frame(
            true,
            true,
            Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof",
            ))),
            Ok(()),
        )
        .unwrap();
        assert!(matches!(closed_decision, Err(DialOutcome::Closed)));
    }

    #[test]
    fn list_remote_round_trips_host_and_ns_against_mux_bridge() {
        let scratch = ScratchDir::new("list-remote");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s, &mut dec).unwrap();
            let mut welcome = mock_welcome("mux-inst", 1, 0);
            welcome.ns = None;
            welcome.features.push("mux".into());
            welcome.features.push("link_state".into());
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();

            let req = read_raw_frame(&mut s, &mut dec).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&req.payload).unwrap();
            assert_eq!(v["op"], "list");
            assert_eq!(v["host"], "peer-a");
            assert_eq!(v["ns"], "rs-wall");
            s.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v["req"],
                    "ok": true,
                    "terminals": [
                        {"ns": "rs-wall", "id": "t1", "title": "shell", "cols": 120, "rows": 40},
                        {"ns": "rs-wall", "id": "t2", "cols": 80, "rows": 24, "exited": false}
                    ]
                }),
            ))
            .unwrap();
            let _ = read_raw_frame(&mut s, &mut dec);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let terms = client.handle().list_remote("peer-a", "rs-wall").unwrap();
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[0].id, "t1");
        assert_eq!(terms[0].title.as_deref(), Some("shell"));
        assert_eq!((terms[0].cols, terms[0].rows), (120, 40));
        assert_eq!(terms[1].id, "t2");

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn protocol_1_9_take_release_viewport_sync_and_owner_writer_events() {
        let scratch = ScratchDir::new("p19-ops");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s, &mut dec).unwrap();
            let mut welcome = mock_welcome("inst-19", 2, 0);
            welcome.proto = [1, 9];
            for feat in [
                "take_if_vacant",
                "release",
                "transient_take",
                "lease_recall",
                "viewport",
                "sync",
                "owner_meta",
                "writer_meta",
            ] {
                welcome.features.push(feat.into());
            }
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();

            while let Some(req_frame) = read_raw_frame(&mut s, &mut dec) {
                let v: serde_json::Value = serde_json::from_slice(&req_frame.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req,
                                "ok": true,
                                "handle": 4,
                                "role": "attach",
                                "seq": 10,
                                "cols": 100,
                                "rows": 30
                            }),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            4,
                            &serde_json::json!({
                                "ev": "owner",
                                "owner": {"conn": 3, "client": "wall-a", "transient": false}
                            }),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            4,
                            &serde_json::json!({
                                "ev": "writer",
                                "writer": {"conn": 3, "client": "wall-a"}
                            }),
                        ))
                        .unwrap();
                    }
                    Some("take") => {
                        if v.get("if_vacant").and_then(|x| x.as_bool()) == Some(true)
                            && v.get("lease").is_none()
                        {
                            s.write_all(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req,
                                    "ok": false,
                                    "error": {
                                        "code": "owned",
                                        "message": "owned by wall-a",
                                        "owner": {"conn": 3, "client": "wall-a", "transient": false}
                                    }
                                }),
                            ))
                            .unwrap();
                        } else {
                            assert_eq!(v["transient"], true);
                            s.write_all(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req,
                                    "ok": true,
                                    "role": "own",
                                    "cols": 50,
                                    "rows": 20,
                                    "transient": true,
                                    "generation": 2,
                                    "lease": "tok-2"
                                }),
                            ))
                            .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                4,
                                &serde_json::json!({
                                    "ev": "owner",
                                    "owner": {"conn": 4, "client": "ut-19", "transient": true}
                                }),
                            ))
                            .unwrap();
                        }
                    }
                    Some("viewport") => {
                        assert_eq!(
                            (v["cols"].as_u64(), v["rows"].as_u64()),
                            (Some(64), Some(22))
                        );
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({"req": req, "ok": true}),
                        ))
                        .unwrap();
                    }
                    Some("sync") => {
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({"req": req, "ok": true, "seq": 99}),
                        ))
                        .unwrap();
                    }
                    Some("release") => {
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req,
                                "ok": true,
                                "role": "attach",
                                "cols": 100,
                                "rows": 30
                            }),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            4,
                            &serde_json::json!({"ev": "owner", "owner": null}),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            4,
                            &serde_json::json!({"ev": "writer", "writer": null}),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            4,
                            &serde_json::json!({"ev": "role", "role": "attach", "reason": "upgrade"}),
                        ))
                        .unwrap();
                    }
                    _ => break,
                }
            }
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut-19", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe("t1", Role::Attach, None, 0)
            .expect("subscribe");
        assert_eq!(sub.handle, 4);

        let ev_owner = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev_owner,
            Event::Owner {
                handle: 4,
                owner: Some(OwnerInfo {
                    conn: 3,
                    client: "wall-a".into(),
                    transient: false,
                }),
            }
        );
        let ev_writer = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev_writer,
            Event::Writer {
                handle: 4,
                writer: Some(WriterInfo {
                    conn: 3,
                    client: "wall-a".into(),
                }),
            }
        );

        let refused = client
            .take_with(
                4,
                &TakeOptions {
                    size: Some((50, 20)),
                    if_vacant: true,
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .expect_err("if_vacant must refuse when owned");
        assert!(refused.is_code(code::OWNED));
        assert_eq!(refused.owner().map(|o| o.client.as_str()), Some("wall-a"));

        let taken = client
            .take_with(
                4,
                &TakeOptions {
                    size: Some((50, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .expect("transient take");
        assert_eq!(taken.role, Role::Own);
        assert_eq!(taken.transient, Some(true));
        assert_eq!(taken.generation, Some(2));
        assert_eq!(taken.lease.as_deref(), Some("tok-2"));

        let ev_owner2 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev_owner2,
            Event::Owner {
                handle: 4,
                owner: Some(OwnerInfo {
                    conn: 4,
                    client: "ut-19".into(),
                    transient: true,
                }),
            }
        );

        client.viewport(4, 64, 22).expect("viewport");
        let synced = client.sync(4).expect("sync");
        assert_eq!(synced.seq, 99);

        let rel = client.release(4, None).expect("release");
        assert_eq!(
            (rel.role, rel.cols, rel.rows),
            (Role::Attach, Some(100), Some(30))
        );

        assert_eq!(
            client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            Event::Owner {
                handle: 4,
                owner: None,
            }
        );
        assert_eq!(
            client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            Event::Writer {
                handle: 4,
                writer: None,
            }
        );
        assert!(matches!(
            client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            Event::Role {
                handle: 4,
                role: Role::Attach,
                reason: Some(ref r),
                wire_seq,
            } if r == "upgrade" && wire_seq > 0
        ));

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn reconnect_drops_transient_lease_on_generation_upgrade_and_recalls_on_same_gen() {
        let scratch = ScratchDir::new("p19-recon");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            // Connection 1 (generation 1): subscribe attach, take transient lease "L1", then EOF
            // (same-generation drop -> client must re-subscribe attach and send recall: true).
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let mut w1 = mock_welcome("inst-rec", 1, 0);
            w1.proto = [1, 9];
            w1.features.push("lease_recall".into());
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w1))
                .unwrap();

            let r1 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&r1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 1, "cols": 100, "rows": 30
                }),
            ))
            .unwrap();
            let r2 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v2: serde_json::Value = serde_json::from_slice(&r2.payload).unwrap();
            assert_eq!(v2["op"], "take");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v2["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L1"
                }),
            ))
            .unwrap();
            drop(s1);

            // Connection 2 (still generation 1): expects subscribe(attach) then take(recall: true, lease: "L1").
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w1))
                .unwrap();

            let r3 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v3: serde_json::Value = serde_json::from_slice(&r3.payload).unwrap();
            assert_eq!(v3["op"], "subscribe");
            assert_eq!(
                v3["role"], "attach",
                "transient reconnect must subscribe attach first"
            );
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v3["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 2, "cols": 100, "rows": 30
                }),
            ))
            .unwrap();

            let r4 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v4: serde_json::Value = serde_json::from_slice(&r4.payload).unwrap();
            assert_eq!(v4["op"], "take");
            assert_eq!(v4["transient"], true);
            assert_eq!(v4["recall"], true);
            assert_eq!(v4["if_vacant"], true);
            assert_eq!(v4["lease"], "L1");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v4["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L1"
                }),
            ))
            .unwrap();

            // Planned restart -> generation 2!
            s2.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "upgrading"),
            ))
            .unwrap();
            drop(s2);

            // Connection 3 (generation 2): transient lease MUST be dropped, subscribe(attach), NO take!
            let (mut s3, _) = listener.accept().unwrap();
            let mut dec3 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let mut w2 = w1.clone();
            w2.generation = Some(2);
            s3.write_all(&frame::encode_json(ty::WELCOME, 0, &w2))
                .unwrap();

            let r5 = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let v5: serde_json::Value = serde_json::from_slice(&r5.payload).unwrap();
            assert_eq!(v5["op"], "subscribe");
            assert_eq!(v5["role"], "attach");
            s3.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v5["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 3, "cols": 100, "rows": 30
                }),
            ))
            .unwrap();

            // Next request should be ping (proving no `take` was issued across generation bump).
            let r6 = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let v6: serde_json::Value = serde_json::from_slice(&r6.payload).unwrap();
            assert_eq!(
                v6["op"], "ping",
                "must not recall transient lease across generation bump"
            );
            s3.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": v6["req"], "ok": true}),
            ))
            .unwrap();
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut-rec", Box::new(|| {})).unwrap();
        let sub = client.subscribe("t1", Role::Attach, None, 0).unwrap();
        let taken = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        assert_eq!(taken.lease.as_deref(), Some("L1"));

        // Wait for gen-1 reconnect (same generation -> recalled) and then gen-2 upgrade demotion.
        let mut saw_gen1_reconnected = false;
        let mut saw_gen2_reconnected = false;
        let mut saw_upgrade_demote = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_gen1_reconnected && saw_gen2_reconnected && saw_upgrade_demote) {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for reconnects");
            match client.events().recv_timeout(rem).unwrap() {
                Event::Reconnected {
                    generation: Some(1),
                    ..
                } => saw_gen1_reconnected = true,
                Event::Reconnected {
                    generation: Some(2),
                    ..
                } => saw_gen2_reconnected = true,
                Event::Role {
                    handle: 7,
                    role: Role::Attach,
                    reason,
                    ..
                } if reason.as_deref() == Some("upgrade") => saw_upgrade_demote = true,
                _ => {}
            }
        }
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn failed_release_and_not_owner_resize_clear_tracked_ownership_and_lease() {
        let scratch = ScratchDir::new("p19-rel-err");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            let w = Welcome {
                proto: [1, 9],
                daemon: "mock-mux/1.9".into(),
                engine: "relay".into(),
                ns: None,
                pid: Some(1),
                features: vec![
                    "raw".into(),
                    "take_if_vacant".into(),
                    "release".into(),
                    "transient_take".into(),
                    "lease_recall".into(),
                ],
                max_frame: 1 << 20,
                instance: Some("inst-rel".into()),
                generation: Some(1),
                holder: None,
            };
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();

            // 1. subscribe -> attach
            let f1 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 9, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();

            // 2. transient take -> lease "L-DROP"
            let f2 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v2: serde_json::Value = serde_json::from_slice(&f2.payload).unwrap();
            assert_eq!(v2["op"], "take");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v2["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L-DROP"
                }),
            ))
            .unwrap();

            // 3. release fails with non-not_owner error (round-4 release-fail-close: emits
            //    EVENT role attach, then replies with error).
            let f3 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v3: serde_json::Value = serde_json::from_slice(&f3.payload).unwrap();
            assert_eq!(v3["op"], "release");
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                9,
                &serde_json::json!({"ev": "role", "role": "attach"}),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v3["req"], "ok": false,
                    "error": {"code": "unavailable", "message": "release failed"}
                }),
            ))
            .unwrap();

            // 4. take again, then resize fails with not_owner (no EVENT role attach).
            let f4 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v4: serde_json::Value = serde_json::from_slice(&f4.payload).unwrap();
            assert_eq!(v4["op"], "take");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v4["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L-NOOWN"
                }),
            ))
            .unwrap();

            let f5 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v5: serde_json::Value = serde_json::from_slice(&f5.payload).unwrap();
            assert_eq!(v5["op"], "resize");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v5["req"], "ok": false,
                    "error": {"code": "not_owner", "message": "not owner"}
                }),
            ))
            .unwrap();

            // 5. Planned restart in same generation: reconnect must subscribe(attach) and NOT
            //    attempt any lease recall take because not_owner cleared tracked role/lease.
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "restart"),
            ))
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let f6 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v6: serde_json::Value = serde_json::from_slice(&f6.payload).unwrap();
            assert_eq!(v6["op"], "subscribe");
            assert_eq!(v6["role"], "attach");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v6["req"], "ok": true, "handle": 9, "role": "attach",
                    "seq": 2, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            // Next op must be ping (proving zero spurious recall take).
            let f7 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v7: serde_json::Value = serde_json::from_slice(&f7.payload).unwrap();
            assert_eq!(v7["op"], "ping");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": v7["req"], "ok": true}),
            ))
            .unwrap();
        });

        let client = Termd::connect(&Target::socket(scratch.socket()), "t", Box::new(|| {}))
            .expect("connect");
        let sub = client
            .subscribe_with(&Subscribe::raw("t1", Role::Attach))
            .unwrap();
        let _ = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        let err = client.release(sub.handle, None).unwrap_err();
        assert!(err.is_code(code::UNAVAILABLE));
        let _ = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        let err = client.resize(sub.handle, 90, 30).unwrap_err();
        assert!(err.is_code(code::NOT_OWNER));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Reconnected { .. }
            ) {
                break;
            }
        }
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn take_reply_followed_by_role_event_and_restart_preserves_wire_order() {
        let scratch = ScratchDir::new("p19-take-race");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            let w = Welcome {
                proto: [1, 9],
                daemon: "mock-mux/1.9".into(),
                engine: "relay".into(),
                ns: None,
                pid: Some(1),
                features: vec![
                    "raw".into(),
                    "take_if_vacant".into(),
                    "release".into(),
                    "transient_take".into(),
                    "lease_recall".into(),
                ],
                max_frame: 1 << 20,
                instance: Some("inst-race".into()),
                generation: Some(1),
                holder: None,
            };
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();

            let f1 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();

            // Write REPLY(take ok, transient) + EVENT role attach + ERROR restart back-to-back
            // in one burst so the reader thread processes all three in wire order before the
            // caller thread wakes from `take_with`.
            let f2 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v2: serde_json::Value = serde_json::from_slice(&f2.payload).unwrap();
            assert_eq!(v2["op"], "take");
            let mut burst = frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v2["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L-RACED"
                }),
            );
            burst.extend_from_slice(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({"ev": "role", "role": "attach", "reason": "taken"}),
            ));
            burst.extend_from_slice(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "restart"),
            ));
            s1.write_all(&burst).unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let f3 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v3: serde_json::Value = serde_json::from_slice(&f3.payload).unwrap();
            assert_eq!(v3["op"], "subscribe");
            assert_eq!(v3["role"], "attach");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v3["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 2, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            // Next op must be ping: the preempting `EVENT role attach` won over `REPLY(take)`,
            // so reconnect must NOT attempt a recall take for "L-RACED".
            let f4 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v4: serde_json::Value = serde_json::from_slice(&f4.payload).unwrap();
            assert_eq!(v4["op"], "ping");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": v4["req"], "ok": true}),
            ))
            .unwrap();
        });

        let client = Termd::connect(&Target::socket(scratch.socket()), "t", Box::new(|| {}))
            .expect("connect");
        let sub = client
            .subscribe_with(&Subscribe::raw("t1", Role::Attach))
            .unwrap();
        let reply = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        assert_eq!(reply.role, Role::Own);
        let mut saw_role_attach = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect");
            match client.events().recv_timeout(rem).unwrap() {
                Event::Role {
                    role: Role::Attach, ..
                } => saw_role_attach = true,
                Event::Reconnected { .. } => break,
                _ => {}
            }
        }
        assert!(saw_role_attach);
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn release_drop_or_too_large_never_escalates_transient_lease_to_durable_own() {
        let scratch = ScratchDir::new("p19-rel-no-esc");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let w = Welcome {
                proto: [1, 9],
                daemon: "mock-termd/1.9".into(),
                engine: "direct".into(),
                ns: Some("test".into()),
                pid: Some(1),
                features: vec![
                    "raw".into(),
                    "take_if_vacant".into(),
                    "release".into(),
                    "transient_take".into(),
                    "lease_recall".into(),
                ],
                max_frame: 1 << 20,
                instance: Some("inst-no-esc".into()),
                generation: Some(1),
                holder: None,
            };

            // Session 1: subscribe(attach), transient take(48x20, lease L1), release -> too_large,
            // then planned restart (must resubscribe as `attach`, NEVER `own`, and NEVER recall).
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();

            let f1 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 3, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();

            let f2 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v2: serde_json::Value = serde_json::from_slice(&f2.payload).unwrap();
            assert_eq!(v2["op"], "take");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v2["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L1"
                }),
            ))
            .unwrap();

            let f3 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v3: serde_json::Value = serde_json::from_slice(&f3.payload).unwrap();
            assert_eq!(v3["op"], "release");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v3["req"], "ok": false,
                    "error": {"code": "too_large", "message": "restore too large"}
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "restart"),
            ))
            .unwrap();
            drop(s1);

            // Session 2: must subscribe(attach) with NO durable `own` and NO recall `take`.
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let f4 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v4: serde_json::Value = serde_json::from_slice(&f4.payload).unwrap();
            assert_eq!(v4["op"], "subscribe");
            assert_eq!(
                v4["role"], "attach",
                "transient release error must never escalate to durable own: {v4}"
            );
            assert!(v4.get("cols").is_none());
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v4["req"], "ok": true, "handle": 3, "role": "attach",
                    "seq": 2, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();

            // Take transient again, then drop connection BEFORE answering `release`.
            let f5 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v5: serde_json::Value = serde_json::from_slice(&f5.payload).unwrap();
            assert_eq!(v5["op"], "take");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v5["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "generation": 1, "lease": "L2"
                }),
            ))
            .unwrap();
            let f6 = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v6: serde_json::Value = serde_json::from_slice(&f6.payload).unwrap();
            assert_eq!(v6["op"], "release");
            drop(s2); // Unanswered release EOF!

            // Session 3: must again subscribe(attach) with NO durable `own` and NO recall `take`.
            let (mut s3, _) = listener.accept().unwrap();
            let mut dec3 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
            s3.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let f7 = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let v7: serde_json::Value = serde_json::from_slice(&f7.payload).unwrap();
            assert_eq!(v7["op"], "subscribe");
            assert_eq!(
                v7["role"], "attach",
                "unanswered release drop must never escalate to durable own: {v7}"
            );
            s3.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v7["req"], "ok": true, "handle": 3, "role": "attach",
                    "seq": 3, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            let f8 = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let v8: serde_json::Value = serde_json::from_slice(&f8.payload).unwrap();
            assert_eq!(v8["op"], "ping");
            s3.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": v8["req"], "ok": true}),
            ))
            .unwrap();
        });

        let client = Termd::connect(&Target::socket(scratch.socket()), "t", Box::new(|| {}))
            .expect("connect");
        let sub = client
            .subscribe_with(&Subscribe::raw("t1", Role::Attach))
            .unwrap();
        let _ = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        let err = client.release(sub.handle, Some((9999, 9999))).unwrap_err();
        assert!(err.is_code(code::TOO_LARGE));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect 1");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Reconnected { .. }
            ) {
                break;
            }
        }
        let _ = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        let err = client.release(sub.handle, None).unwrap_err();
        assert!(matches!(err, Error::Disconnected { .. }));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect 2");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Reconnected { .. }
            ) {
                break;
            }
        }
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn repaint_with_link_live_samples_non_live_before_same_batch_link_live() {
        let scratch = ScratchDir::new("repaint-link-live");
        let listener = UnixListener::bind(scratch.socket()).unwrap();

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s, &mut dec).unwrap();
            let welcome = Welcome {
                proto: [1, 10],
                daemon: "mock-mux/1.10".into(),
                engine: "mux".into(),
                ns: Some("mux".into()),
                pid: Some(1),
                features: vec!["mux".into(), "take".into(), "release".into()],
                max_frame: 65536,
                instance: Some("inst-mux".into()),
                generation: Some(1),
                holder: None,
            };
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();

            while let Some(f) = read_raw_frame(&mut s, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let reply = serde_json::json!({
                            "req": req,
                            "ok": true,
                            "handle": 7,
                            "role": "attach",
                            "cols": 80,
                            "rows": 24,
                            "seq": 1,
                        });
                        let mut burst = frame::encode_json(ty::REPLY, 0, &reply);
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            7,
                            &serde_json::json!({
                                "ev": "link",
                                "state": "live",
                                "host": "peer-a",
                                "ns": "rs-wall",
                                "terminal": "t1",
                                "generation": 1,
                            }),
                        ));
                        s.write_all(&burst).unwrap();
                    }
                    Some("repaint") => {
                        // Send `EVENT link reconnecting`, `REPLY unavailable`, AND `EVENT link
                        // live` in a single write so the reader thread flips `link_live` back to
                        // `true` right after routing `REPLY`.
                        let mut burst = frame::encode_json(
                            ty::EVENT,
                            7,
                            &serde_json::json!({
                                "ev": "link",
                                "state": "reconnecting",
                                "reason": "host_offline",
                                "host": "peer-a",
                                "ns": "rs-wall",
                                "terminal": "t1",
                            }),
                        );
                        burst.extend_from_slice(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req,
                                "ok": false,
                                "error": {
                                    "code": "unavailable",
                                    "message": "terminal handle is not live",
                                },
                            }),
                        ));
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            7,
                            &serde_json::json!({
                                "ev": "link",
                                "state": "live",
                                "host": "peer-a",
                                "ns": "rs-wall",
                                "terminal": "t1",
                                "generation": 1,
                            }),
                        ));
                        s.write_all(&burst).unwrap();
                    }
                    _ => {
                        let reply = serde_json::json!({ "req": req, "ok": true });
                        s.write_all(&frame::encode_json(ty::REPLY, 0, &reply))
                            .unwrap();
                    }
                }
            }
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "test", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe("peer-a/rs-wall/t1", Role::Attach, None, 0)
            .unwrap();
        let (err, link_live_at_reply) = client
            .repaint_with_link_live(sub.handle)
            .expect_err("expected unavailable error");
        assert!(err.is_code(code::UNAVAILABLE), "unexpected error: {err:?}");
        assert!(
            !link_live_at_reply,
            "repaint_with_link_live must capture link_live=false at the wire point of REPLY even when EVENT link live follows in the same write"
        );
        // Confirm the following `EVENT link live` actually arrived and flipped current state back
        // to true (the race that fooled post-return `handle_link_is_live`).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_live_after_reconnecting = false;
        let mut saw_reconnecting = false;
        while !saw_live_after_reconnecting {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait for link live after reconnecting");
            if let Event::Link { link, .. } = client.events().recv_timeout(rem).unwrap() {
                if matches!(link.state, LinkState::Reconnecting { .. }) {
                    saw_reconnecting = true;
                } else if saw_reconnecting && matches!(link.state, LinkState::Live { .. }) {
                    saw_live_after_reconnecting = true;
                }
            }
        }
        assert!(client.handle_link_is_live(sub.handle));
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn not_owner_release_and_resize_preserve_watch_role_and_reconnect_as_watch() {
        let scratch = ScratchDir::new("p19-watch-noown");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let w = Welcome {
                proto: [1, 9],
                daemon: "mock-mux/1.9".into(),
                engine: "relay".into(),
                ns: None,
                pid: Some(1),
                features: vec!["raw".into(), "release".into(), "transient_take".into()],
                max_frame: 1 << 20,
                instance: Some("inst-wn".into()),
                generation: Some(1),
                holder: None,
            };
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();

            // 1. Subscribe as Attach, then server downgrades to Watch via EVENT role.
            let f1 = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({"ev": "role", "role": "watch"}),
            ))
            .unwrap();

            // 2. Release and resize while Watch both answer `not_owner`: tracked role MUST stay
            //    `Role::Watch` (never promoted back to `Role::Attach`).
            for expected_op in ["release", "resize"] {
                let f = read_raw_frame(&mut s1, &mut dec).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(v["op"], expected_op);
                s1.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": v["req"], "ok": false,
                        "error": {"code": "not_owner", "message": "read-only watch handle"}
                    }),
                ))
                .unwrap();
            }

            // 3. Wait for `ping` barrier (so the client checks `handle_role_seq` before restart),
            //    then trigger planned restart: reconnect MUST subscribe as `watch` (proving
            //    `not_owner` never promoted `tracked.role` to `attach`).
            let f_gate = read_raw_frame(&mut s1, &mut dec).unwrap();
            let v_gate: serde_json::Value = serde_json::from_slice(&f_gate.payload).unwrap();
            assert_eq!(v_gate["op"], "ping");
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "restart"),
            ))
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let f_sub = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v_sub: serde_json::Value = serde_json::from_slice(&f_sub.payload).unwrap();
            assert_eq!(v_sub["op"], "subscribe");
            assert_eq!(
                v_sub["role"], "watch",
                "not_owner on release/resize must not promote Watch to Attach"
            );
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v_sub["req"], "ok": true, "handle": 7, "role": "watch",
                    "seq": 2, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();
            let f_ping = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v_ping: serde_json::Value = serde_json::from_slice(&f_ping.payload).unwrap();
            assert_eq!(v_ping["op"], "ping");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": v_ping["req"], "ok": true}),
            ))
            .unwrap();
        });

        let client = Termd::connect(&Target::socket(scratch.socket()), "t", Box::new(|| {}))
            .expect("connect");
        let sub = client
            .subscribe_with(&Subscribe::raw("t1", Role::Attach))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait watch role");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Role {
                    role: Role::Watch,
                    ..
                }
            ) {
                break;
            }
        }
        assert_eq!(client.handle_role(sub.handle), Some(Role::Watch));
        let seq_at_watch = client.handle_role_seq(sub.handle);

        let err = client.release(sub.handle, None).unwrap_err();
        assert!(err.is_code(code::NOT_OWNER));
        assert_eq!(client.handle_role(sub.handle), Some(Role::Watch));
        assert_eq!(client.handle_role_seq(sub.handle), seq_at_watch);

        let err = client.resize(sub.handle, 90, 30).unwrap_err();
        assert!(err.is_code(code::NOT_OWNER));
        assert_eq!(client.handle_role(sub.handle), Some(Role::Watch));
        assert_eq!(client.handle_role_seq(sub.handle), seq_at_watch);

        // Trigger the planned restart now that `handle_role_seq` has been verified.
        let err = client.ping().unwrap_err();
        assert!(matches!(err, Error::Disconnected { restart: true, .. }));

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Reconnected { .. }
            ) {
                break;
            }
        }
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn reconnect_restore_skips_recall_take_when_resubscribe_returns_watch() {
        let scratch = ScratchDir::new("p19-rec-watch");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let saw_take_on_restore = Arc::new(AtomicBool::new(false));
        let saw_take_srv = Arc::clone(&saw_take_on_restore);

        let server = thread::spawn(move || {
            let w = Welcome {
                proto: [1, 9],
                daemon: "mock-termd/1.9".into(),
                engine: "direct".into(),
                ns: Some("test".into()),
                pid: Some(1),
                features: vec![
                    "raw".into(),
                    "take_if_vacant".into(),
                    "release".into(),
                    "transient_take".into(),
                    "lease_recall".into(),
                ],
                max_frame: 1 << 20,
                instance: Some("inst-rec-watch".into()),
                generation: Some(1),
                holder: None,
            };

            // Session 1: subscribe(attach) -> transient take(own, lease L1) -> planned restart.
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();

            let f1 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v1["req"], "ok": true, "handle": 3, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24
                }),
            ))
            .unwrap();

            let f2 = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v2: serde_json::Value = serde_json::from_slice(&f2.payload).unwrap();
            assert_eq!(v2["op"], "take");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v2["req"], "ok": true, "role": "own",
                    "cols": 48, "rows": 20, "transient": true, "lease": "lease-rec-watch"
                }),
            ))
            .unwrap();

            // Wait for ping, then trigger planned restart with same instance + generation.
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &serde_json::json!({"code": "restart", "message": "brain restarting"}),
            ))
            .unwrap();
            drop(s1);

            // Session 2: same instance & generation, but subscribe now downgrades to `watch`:
            // reconnect_and_restore must NOT send a doomed `take { recall: true }`.
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            while let Some(f) = read_raw_frame(&mut s2, &mut dec2) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        s2.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": true, "handle": 3, "role": "watch",
                                "seq": 1, "cols": 80, "rows": 24
                            }),
                        ))
                        .unwrap();
                    }
                    Some("take") => {
                        saw_take_srv.store(true, Ordering::Release);
                        s2.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "read_only", "message": "watch handle"}
                            }),
                        ))
                        .unwrap();
                    }
                    _ => {
                        s2.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({"req": req, "ok": true}),
                        ))
                        .unwrap();
                    }
                }
            }
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "test", Box::new(|| {})).unwrap();
        let sub = client.subscribe("t1", Role::Attach, None, 0).unwrap();
        let _ = client
            .take_with(
                sub.handle,
                &TakeOptions {
                    size: Some((48, 20)),
                    transient: true,
                    ..TakeOptions::default()
                },
            )
            .unwrap();
        let err = client.ping().unwrap_err();
        assert!(matches!(err, Error::Disconnected { restart: true, .. }));

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_role_watch = false;
        while !saw_role_watch {
            let rem = deadline
                .checked_duration_since(Instant::now())
                .expect("wait reconnect role watch");
            if matches!(
                client.events().recv_timeout(rem).unwrap(),
                Event::Role {
                    role: Role::Watch,
                    ..
                }
            ) {
                saw_role_watch = true;
            }
        }
        client.ping().unwrap();
        assert_eq!(client.handle_role(sub.handle), Some(Role::Watch));
        assert!(
            !saw_take_on_restore.load(Ordering::Acquire),
            "reconnect_and_restore must skip recall take when resubscribe returns Role::Watch"
        );
        drop(client);
        server.join().unwrap();
    }
}
