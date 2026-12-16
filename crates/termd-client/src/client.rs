//! Non-blocking event-stream + per-caller blocking RPC client for `g3d-termd` (protocol 1.10).
//!
//! Architecture:
//! - One Unix stream socket (either a local `termd-<ns>.sock` or a `rmuxai` `stream.sock` dialed
//!   with 1-line JSON `{"op":"dial","host":H,"service":"termd/<ns>"}\n`), split into a
//!   `Mutex<Option<UnixStream>>` write handle and a dedicated background reader thread.
//! - Callers from any thread allocate a `req` id, register a one-shot reply channel in a
//!   lock-only map (never held across socket I/O), write the request frame, and block only
//!   themselves on `recv_timeout`.
//! - All wire types and framing come directly from `g3d-wire`; this crate holds zero synthetic
//!   `wire_seq`, zero `PendingEffect` role/lease guessing, and zero client-side recall.
//! - On `ERROR restart` or unexpected socket drop:
//!   - Local sockets dial the holder directly, verify `WELCOME.instance`, and pipeline all `N`
//!     active `subscribe` requests in ONE write burst (`1 RTT`).
//!   - `Target::BusStream` connections try ONE redial of `stream.sock` (seamlessly riding a remote
//!     `g3d-termd` upgrade while host & bus stay up), and immediately surface any `BusDialError`
//!     (`host_offline`, `not_ready`, `bus_down`, `timeout`, `refused`, etc.) or `ENOENT`/`ECONNREFUSED`
//!     as `Event::Disconnected` with zero retry loop so `BusLinkWatcher` drives recovery.

use crate::code;
use crate::frame::{self, ty, Frame, FrameDecoder};
use crate::msg::{
    Capture, CaptureReply, Create, CreateReply, Empty, EndedInfo, Event as WireEvent, HandleOnly,
    Hello, Key, Kill, ListReply, Mode, Mouse, Op, OwnerInfo, Paste, Release, ReleaseReply,
    RepaintOp, ReplyHead, Request, Resize, Role, Size, StateEvent, StatusFollow, StatusFollowReply,
    Subscribe, SubscribeReply, Suspend, SyncReply, Take, TakeReply, TermInfo, TerminalChange,
    TerminalsFollowReply, Upgrade, UpgradeReply, View as WireView, ViewReply, Viewport, Welcome,
    WireError, WriterInfo, WrittenReply, PROTO,
};
use crate::paths::{self, Target};
use crate::Subscription;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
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

/// Bound on consecutive immediate bare-EOF handshake drops during local reconnect before giving up
/// against a non-termd peer that accepts and closes immediately.
const MAX_HANDSHAKE_EOF_RETRIES: usize = 8;

/// Maximum `paste` text chunk size under normal 16 MiB frames (1 MiB, matching `g3d paste`).
const MAX_PASTE_CHUNK_CAP: usize = 1 << 20;

/// Read/write timeout during the initial `stream.sock` `dial` + `HELLO`/`WELCOME` handshake
/// (exceeds `stream.sock`'s 10 s dial cap so the bus's structured `timeout` JSON reply arrives
/// cleanly).
const BUS_DIAL_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum length of the single JSON reply line from `stream.sock` `dial`.
const MAX_BUS_DIAL_LINE_BYTES: usize = 4096;

/// Extension helper on [`Welcome`] for feature checks.
pub trait WelcomeExt {
    /// Reports whether `WELCOME.features` advertises `feature`.
    fn has_feature(&self, feature: &str) -> bool;
}

impl WelcomeExt for Welcome {
    fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// Constructs a `Mode::Raw` [`Subscribe`] request with all 1.9/1.10 optional fields unset.
pub fn subscribe_raw(id: impl Into<String>, role: Role) -> Subscribe {
    Subscribe {
        id: id.into(),
        mode: Mode::Raw,
        role,
        history_rows: None,
        flow: None,
        cols: None,
        rows: None,
        if_vacant: None,
        transient: None,
        lease: None,
        viewport: None,
        state_events: None,
        suspended: None,
        last_created_at: None,
    }
}

/// Constructs a protocol 1.11 `Mode::Cells` [`Subscribe`] request (feature `cells`): the daemon
/// pushes binary `CELLS` frames ([`Event::Cells`]) instead of `OUTPUT`/`REPAINT`.
///
/// `history_rows` stays unset (the daemon ignores it for `cells`; scrollback is pulled with
/// `Op::View`) and `flow` keeps the daemon's role-based default.
pub fn subscribe_cells(id: impl Into<String>, role: Role) -> Subscribe {
    Subscribe {
        mode: Mode::Cells,
        ..subscribe_raw(id, role)
    }
}

/// Extension constructors on [`Subscribe`] for raw- and cells-mode subscriptions.
pub trait SubscribeExt {
    /// Builds a `Mode::Raw` [`Subscribe`] request with all optional fields unset.
    fn raw(id: impl Into<String>, role: Role) -> Subscribe;
    /// Builds a `Mode::Cells` [`Subscribe`] request with all optional fields unset.
    fn cells(id: impl Into<String>, role: Role) -> Subscribe;
}

impl SubscribeExt for Subscribe {
    fn raw(id: impl Into<String>, role: Role) -> Subscribe {
        subscribe_raw(id, role)
    }

    fn cells(id: impl Into<String>, role: Role) -> Subscribe {
        subscribe_cells(id, role)
    }
}

/// High-level scrollback view target passed to [`TermdHandle::view`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// Move scrollback offset by `rows` (positive moves further into history).
    Delta(i64),
    /// Jump immediately back to the live screen.
    Live,
}

/// Client-side builder for protocol 1.9/1.10 `take` options passed to [`TermdHandle::take_with`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakeOptions {
    pub size: Option<(u16, u16)>,
    pub if_vacant: bool,
    pub transient: bool,
    pub lease: Option<String>,
    pub recall: bool,
}

/// Structured refusal returned by `rmuxai`'s `stream.sock` `dial` handshake
/// (`{"ok":false,"code":"...","message":"..."}\n`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusDialError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for BusDialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "bus stream dial refused ({})", self.code)
        } else {
            write!(
                f,
                "bus stream dial refused ({}): {}",
                self.code, self.message
            )
        }
    }
}

impl std::error::Error for BusDialError {}

/// Client error returned by connection setup and RPC operations.
#[derive(Debug)]
pub enum Error {
    /// Socket or OS-level I/O failure.
    Io(io::Error),
    /// Structured protocol refusal (`REPLY` with `ok: false` or connection `ERROR` frame).
    Wire(WireError),
    /// Structured refusal from `rmuxai` `stream.sock` `dial` (`no_host`, `host_offline`,
    /// `not_ready`, `bus_down`, `timeout`, `refused`, `not_found`, `too_many`, `bad_request`).
    BusDial(BusDialError),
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
    /// Wire/bus error code when the refusal came from `g3d-termd`, `stream.sock`, or a structured
    /// disconnect.
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Wire(err) => Some(err.code.as_str()),
            Error::BusDial(err) => Some(err.code.as_str()),
            Error::Disconnected {
                code: Some(code), ..
            } => Some(code.as_str()),
            Error::Disconnected { restart: true, .. } => Some(code::RESTART),
            _ => None,
        }
    }

    /// Reports whether this error carries the given wire/bus error `code`.
    pub fn is_code(&self, code: &str) -> bool {
        self.code() == Some(code)
    }

    /// Current terminal owner reported with `code: "owned"` (`if_vacant: true` refusal).
    pub fn owner(&self) -> Option<&OwnerInfo> {
        match self {
            Error::Wire(err) => err.owner.as_ref(),
            _ => None,
        }
    }

    /// Exact offline-exit metadata reported with `code: "no_terminal"` when `last_created_at`
    /// matched `g3d-termd` 1.10's bounded recent-close ring.
    pub fn ended(&self) -> Option<&EndedInfo> {
        match self {
            Error::Wire(err) => err.ended.as_deref(),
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
            Error::BusDial(err) => write!(f, "{err}"),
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
    /// (1.10, feature `state_table`) Authoritative per-terminal state snapshot (`EVENT state`).
    State { handle: u32, state: Box<StateEvent> },
    /// Raw PTY bytes starting at byte cursor `seq`.
    Output {
        handle: u32,
        seq: u64,
        bytes: Vec<u8>,
    },
    /// (1.11, feature `cells`) One undecoded `CELLS` (`0x86`) payload for a `mode: "cells"`
    /// subscription. Decoding stays off the reader thread ([`crate::cells::decode_cells`]), so
    /// the reader stays lock-free and inbox byte budgets weigh the real wire size.
    Cells { handle: u32, payload: Vec<u8> },
    /// Full VT screen redraw up to `seq` (`view` is true when showing scrollback).
    Repaint {
        handle: u32,
        seq: u64,
        cols: u16,
        rows: u16,
        view: bool,
        bytes: Vec<u8>,
    },
    /// Owner resized the terminal (legacy pre-1.10 event when `state_events` is not opted in).
    Size {
        handle: u32,
        cols: u16,
        rows: u16,
        seq: u64,
    },
    /// Program changed its window title (legacy pre-1.10 event).
    Title { handle: u32, title: String },
    /// Terminal input/screen mode flags changed (legacy pre-1.10 event).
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
    /// Program reported its working directory (legacy pre-1.10 event).
    Pwd { handle: u32, pwd: String },
    /// Subscription's role changed (legacy pre-1.10 event).
    Role {
        handle: u32,
        role: Role,
        reason: Option<String>,
    },
    /// Current terminal owner changed (legacy 1.9 event).
    Owner {
        handle: u32,
        owner: Option<OwnerInfo>,
    },
    /// Most recent interactive writer changed (legacy 1.9 event).
    Writer {
        handle: u32,
        writer: Option<WriterInfo>,
    },
    /// Lossy subscriber fell behind by `dropped` bytes and is resyncing at `seq` (for `raw`
    /// handles the client also requests a fresh repaint automatically; a 1.11 daemon follows
    /// `lagged` on a `cells` handle with its own `EVENT state` + `CELLS (FULL)`, so none is sent).
    Lagged { handle: u32, dropped: u64, seq: u64 },
    /// Terminal's program exited at output position `seq`.
    Exit {
        handle: u32,
        code: Option<i32>,
        signal: Option<String>,
        seq: u64,
    },
    /// Terminal has been torn down; `handle` will produce no further frames.
    /// `ended` is populated when a reconnect re-subscribe hit `no_terminal` with 1.10
    /// `WireError.ended`.
    Closed {
        handle: u32,
        ended: Option<EndedInfo>,
    },
    /// Asynchronous terminal-scoped error (e.g. `read_only`, `input_full`, `panic`).
    TermError {
        handle: u32,
        code: String,
        message: String,
    },
    /// Pushed daemon status document from `status_follow`.
    Status(serde_json::Value),
    /// Daemon upgrade requested on this connection failed; the existing brain continues.
    UpgradeFailed { message: String },
    /// Connection dropped recoverably (`ERROR restart` when `planned` is true, or bare EOF) and
    /// the reader is dialing to restore subscriptions.
    Reconnecting {
        planned: bool,
        code: Option<String>,
        reason: String,
    },
    /// Client rode a daemon restart and re-subscribed active terminals in a pipelined burst.
    Reconnected {
        restart: bool,
        instance: Option<String>,
        generation: Option<u64>,
    },
    /// Connection ended permanently (namespace stopped, `brain_failed`, instance changed, bus dial
    /// error, or no holder listening).
    Disconnected {
        restart: bool,
        code: Option<String>,
        message: String,
    },
}

/// Typed push event from `g3d-termd`'s `terminals_follow` feed (protocol 1.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalsFollowEvent {
    /// Fresh full terminal set received after a transparent daemon reconnect.
    Snapshot(Vec<TermInfo>),
    /// A new terminal started in the followed namespace.
    Created(Box<TermInfo>),
    /// A terminal's program exited (`code` or `signal`, output byte cursor `seq`).
    Exited {
        id: String,
        handle: u32,
        code: Option<i32>,
        signal: Option<String>,
        seq: u64,
    },
    /// A terminal closed and its handle was retired (final event for this terminal).
    Closed { id: String, handle: u32 },
    /// This follower fell behind the daemon's queue bound; call `terminals_follow` again to resync.
    Lagged,
    /// The followed namespace is leaving on purpose (`exit_reason`: `stop`, `sigterm`, `idle`, ...).
    NamespaceExiting { exit_reason: Option<String> },
}

/// Active `terminals_follow` subscription on a [`Termd`] / [`TermdHandle`] connection.
///
/// Carries the atomic initial terminal snapshot returned by `Op::TerminalsFollow` alongside the
/// push channel for subsequent [`TerminalsFollowEvent`] changes (zero polling timers). Dropping
/// this handle does not block on socket I/O; call [`TerminalsFollow::unfollow`] (or
/// [`TermdHandle::terminals_unfollow`]) to send `Op::TerminalsUnfollow` explicitly.
pub struct TerminalsFollow {
    initial: Vec<TermInfo>,
    rx: mpsc::Receiver<TerminalsFollowEvent>,
    handle: TermdHandle,
}

impl TerminalsFollow {
    /// Atomic terminal set at the moment `terminals_follow` began.
    #[must_use]
    pub fn initial(&self) -> &[TermInfo] {
        &self.initial
    }

    /// Takes ownership of the initial terminal snapshot, leaving an empty slice behind.
    pub fn take_initial(&mut self) -> Vec<TermInfo> {
        std::mem::take(&mut self.initial)
    }

    /// Borrowing access to the pushed [`TerminalsFollowEvent`] channel.
    #[must_use]
    pub fn events(&self) -> &mpsc::Receiver<TerminalsFollowEvent> {
        &self.rx
    }

    /// Non-blocking receive of the next [`TerminalsFollowEvent`].
    pub fn try_recv(&self) -> Result<TerminalsFollowEvent, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    /// Blocking receive of the next [`TerminalsFollowEvent`].
    pub fn recv(&self) -> Result<TerminalsFollowEvent, mpsc::RecvError> {
        self.rx.recv()
    }

    /// Blocking receive with timeout for the next [`TerminalsFollowEvent`].
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<TerminalsFollowEvent, mpsc::RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Consumes the handle and returns `(initial_snapshot, events_rx)` without unfollowing.
    #[must_use]
    pub fn into_parts(self) -> (Vec<TermInfo>, mpsc::Receiver<TerminalsFollowEvent>) {
        (self.initial, self.rx)
    }

    /// Stops pushed terminal lifecycle events on the underlying connection (`Op::TerminalsUnfollow`).
    pub fn unfollow(self) -> Result<(), Error> {
        self.handle.terminals_unfollow()
    }
}

/// What [`Event::Disconnected`] says for a status follower whose namespace left on purpose
/// without saying which way.
pub const NAMESPACE_LEFT: &str =
    "the namespace left on purpose: its terminals are ended and nothing listens there now";

/// Formats [`NAMESPACE_LEFT`] with `exit_reason` (`stop`, `sigterm`, `idle`) when present.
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
    /// Role requested at subscribe time. For `state_events == true` handles, reconnect always
    /// re-subscribes as `Role::Watch` (if `Watch`) or `Role::Attach` so `term-session`'s single
    /// ownership-recovery controller decides transient recall or durable-owner reclaim.
    role: Role,
    history_rows: u32,
    flow: Option<crate::Flow>,
    viewport: Option<Size>,
    state_events: bool,
    /// Per-handle suspend flag ONLY (`wall.hide` / `Op::Suspend { handle }`). Orthogonal to
    /// `SubTable.conn_suspended` (`Op::Suspend { all: true }`), matching `g3d-termd`
    /// (`is_suspended = handle_suspended || conn_suspended`).
    handle_suspended: bool,
    last_created_at: Option<u64>,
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

/// Pure transport-level subscription table effects applied in wire order on `REPLY`.
/// Never guesses or mutates role, owner, lease, or PTY size.
enum PendingEffect {
    None,
    Subscribe {
        id: String,
        mode: Mode,
        role: Role,
        history_rows: u32,
        flow: Option<crate::Flow>,
        viewport: Option<Size>,
        state_events: bool,
        suspended: bool,
        last_created_at: Option<u64>,
    },
    Unsubscribe {
        handle: u32,
    },
    Viewport {
        handle: u32,
        viewport: Size,
    },
    Suspend {
        handle: Option<u32>,
        all: bool,
        suspended: bool,
    },
    StatusFollow {
        interval_ms: Option<u64>,
    },
    StatusUnfollow,
    TerminalsFollow {
        tx: mpsc::Sender<TerminalsFollowEvent>,
    },
    TerminalsUnfollow,
}

struct PendingReq {
    tx: mpsc::SyncSender<Result<Vec<u8>, Error>>,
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
    terminals_follow: bool,
    /// Connection-wide suspend flag (`Op::Suspend { all: Some(true), suspended }`), orthogonal to
    /// per-handle [`TrackedSub::handle_suspended`].
    conn_suspended: bool,
}

struct Shared {
    writer: Mutex<Option<UnixStream>>,
    reader_ctl: Mutex<Option<UnixStream>>,
    welcome: Mutex<Welcome>,
    max_frame: AtomicU64,
    next_req: AtomicU64,
    conn: Mutex<ConnState>,
    conn_cv: Condvar,
    subs: Mutex<SubTable>,
    terminals_follow_tx: Mutex<Option<mpsc::Sender<TerminalsFollowEvent>>>,
    closed_by_client: AtomicBool,
    dialing: AtomicBool,
    redial_requested: AtomicBool,
    namespace_exiting: AtomicBool,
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

#[derive(Deserialize)]
struct RawStatusReply {
    status: serde_json::Value,
}

#[derive(Serialize)]
struct BusDialReq<'a> {
    op: &'static str,
    host: &'a str,
    service: String,
}

#[derive(Deserialize)]
struct BusDialReply {
    ok: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn op_name(op: &Op) -> &'static str {
    match op {
        Op::Create(_) => "create",
        Op::List => "list",
        Op::Kill(_) => "kill",
        Op::Subscribe(_) => "subscribe",
        Op::Unsubscribe(_) => "unsubscribe",
        Op::Take(_) => "take",
        Op::Resize(_) => "resize",
        Op::Repaint(_) => "repaint",
        Op::View(_) => "view",
        Op::Capture(_) => "capture",
        Op::Ping => "ping",
        Op::Stop => "stop",
        Op::Upgrade(_) => "upgrade",
        Op::Status => "status",
        Op::StatusFollow(_) => "status_follow",
        Op::StatusUnfollow => "status_unfollow",
        Op::Env(_) => "env",
        Op::Key(_) => "key",
        Op::Paste(_) => "paste",
        Op::Mouse(_) => "mouse",
        Op::TerminalsFollow => "terminals_follow",
        Op::TerminalsUnfollow => "terminals_unfollow",
        Op::Release(_) => "release",
        Op::Viewport(_) => "viewport",
        Op::Sync(_) => "sync",
        Op::Suspend(_) => "suspend",
    }
}

/// Thread-safe (`Clone + Send + Sync`) request handle onto a [`Termd`] connection.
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

    /// Lists all live terminals in the connected namespace.
    pub fn list(&self) -> Result<Vec<TermInfo>, Error> {
        let reply: ListReply = self.request(Op::List)?;
        Ok(reply.terminals)
    }

    /// Starts (or adopts, with [`IfExists::Adopt`](crate::IfExists::Adopt)) a terminal.
    pub fn create(&self, opts: &Create) -> Result<CreateReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(Op::Create(opts.clone()))
    }

    /// Pipelines `create` and `subscribe` in a single atomic socket write so startup `BEL`, mode,
    /// and title events are never missed in a client RTT gap.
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
            &Request {
                req: req_create,
                op: Op::Create(create_opts.clone()),
            },
        );
        let sub_bytes = frame::encode_json(
            ty::REQUEST,
            0,
            &Request {
                req: req_sub,
                op: Op::Subscribe(sub_opts.clone()),
            },
        );

        let max_frame = self.shared.max_frame_bytes();
        for (name, bytes) in [("create", &create_bytes), ("subscribe", &sub_bytes)] {
            let payload_len = bytes.len() - frame::HEADER_LEN;
            if payload_len > max_frame {
                return Err(Error::Wire(WireError::new(
                    code::TOO_LARGE,
                    format!(
                        "the `{name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                    ),
                )));
            }
        }

        let mut combined = Vec::with_capacity(create_bytes.len() + sub_bytes.len());
        combined.extend_from_slice(&create_bytes);
        combined.extend_from_slice(&sub_bytes);

        let (create_tx, create_rx) = mpsc::sync_channel(1);
        let (sub_tx, sub_rx) = mpsc::sync_channel(1);
        let sub_effect = subscribe_pending_effect(sub_opts);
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

        let recv_reply = |rx: mpsc::Receiver<Result<Vec<u8>, Error>>,
                          req: u64,
                          name: &'static str|
         -> Result<Vec<u8>, Error> {
            let remaining = timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1));
            match rx.recv_timeout(remaining) {
                Ok(Ok(payload)) => Ok(payload),
                Ok(Err(err)) => Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                    state.pending.remove(&req);
                    Err(Error::Timeout { op: name, timeout })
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
    pub fn subscribe(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
    ) -> Result<Subscription, Error> {
        let opts = Subscribe {
            history_rows: (history_rows > 0).then_some(history_rows),
            cols: size.map(|pair| pair.0),
            rows: size.map(|pair| pair.1),
            ..subscribe_raw(id, role)
        };
        self.subscribe_with(&opts)
    }

    /// Subscribes with explicit [`Mode`], [`Flow`](crate::Flow), and 1.9/1.10 options.
    pub fn subscribe_with(&self, opts: &Subscribe) -> Result<Subscription, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request_with_effect(Op::Subscribe(opts.clone()), subscribe_pending_effect(opts))
    }

    /// Subscribes to every request in `reqs` in one write burst (one result each), optionally
    /// prepending `Op::Suspend { all: Some(true),
    /// suspended: true }` as the first request in the same 1-RTT write burst when `conn_suspended`
    /// is true and the daemon advertises `suspend`. Each `Subscribe` in `reqs` carries ONLY its
    /// orthogonal per-handle `suspended` flag.
    pub fn subscribe_batch_with_conn_suspend(
        &self,
        reqs: &[Subscribe],
        conn_suspended: bool,
    ) -> Result<Vec<Result<Subscription, Error>>, Error> {
        let prepend_conn_suspend = conn_suspended && self.welcome().has_feature("suspend");
        if reqs.is_empty() && !prepend_conn_suspend {
            return Ok(Vec::new());
        }
        for opts in reqs {
            paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        }

        let timeout = self.shared.request_timeout();
        let start = Instant::now();
        self.wait_until_writable()?;

        let count = reqs.len() as u64 + u64::from(prepend_conn_suspend);
        let mut next_req = self.shared.next_req.fetch_add(count, Ordering::Relaxed);
        let max_frame = self.shared.max_frame_bytes();

        type ReplyWaiter = (u64, mpsc::Receiver<Result<Vec<u8>, Error>>);
        let mut combined = Vec::with_capacity(reqs.len() * 192 + 96);
        let mut suspend_chan: Option<ReplyWaiter> = None;
        let mut channels = Vec::with_capacity(reqs.len());
        let mut pending_entries =
            Vec::with_capacity(reqs.len() + usize::from(prepend_conn_suspend));

        if prepend_conn_suspend {
            let req = next_req;
            next_req += 1;
            let bytes = frame::encode_json(
                ty::REQUEST,
                0,
                &Request {
                    req,
                    op: Op::Suspend(Suspend {
                        handle: None,
                        all: Some(true),
                        suspended: true,
                    }),
                },
            );
            combined.extend_from_slice(&bytes);
            let (tx, rx) = mpsc::sync_channel(1);
            suspend_chan = Some((req, rx));
            pending_entries.push((
                req,
                PendingReq {
                    tx,
                    effect: PendingEffect::Suspend {
                        handle: None,
                        all: true,
                        suspended: true,
                    },
                },
            ));
        }

        for opts in reqs {
            let req = next_req;
            next_req += 1;
            let bytes = frame::encode_json(
                ty::REQUEST,
                0,
                &Request {
                    req,
                    op: Op::Subscribe(opts.clone()),
                },
            );
            let payload_len = bytes.len() - frame::HEADER_LEN;
            if payload_len > max_frame {
                return Err(Error::Wire(WireError::new(
                    code::TOO_LARGE,
                    format!(
                        "the `subscribe` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                    ),
                )));
            }
            combined.extend_from_slice(&bytes);
            let (tx, rx) = mpsc::sync_channel(1);
            channels.push((req, rx));
            pending_entries.push((
                req,
                PendingReq {
                    tx,
                    effect: subscribe_pending_effect(opts),
                },
            ));
        }

        {
            let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
            }
            for (req, entry) in pending_entries {
                state.pending.insert(req, entry);
            }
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
                if let Some((sreq, _)) = &suspend_chan {
                    state.pending.remove(sreq);
                }
                for (req, _) in &channels {
                    state.pending.remove(req);
                }
                state.fatal.clone()
            };
            if let Some(fatal) = fatal {
                return Err(fatal.to_error());
            }
            return Err(Error::Io(io_err));
        }

        if let Some((sreq, srx)) = suspend_chan {
            let remaining = timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1));
            match srx.recv_timeout(remaining) {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    if matches!(err, Error::Disconnected { .. } | Error::Io(_)) {
                        return Err(err);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                    state.pending.remove(&sreq);
                    return Err(Error::Timeout {
                        op: "suspend",
                        timeout,
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.disconnected_err()),
            }
        }

        let mut results = Vec::with_capacity(channels.len());
        for (req, rx) in channels {
            let remaining = timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(1));
            let item = match rx.recv_timeout(remaining) {
                Ok(Ok(payload)) => serde_json::from_slice::<Subscription>(&payload)
                    .map_err(|err| Error::Protocol(format!("subscribe reply: {err}"))),
                Ok(Err(err)) => {
                    if matches!(err, Error::Disconnected { .. } | Error::Io(_)) {
                        return Err(err);
                    }
                    Err(err)
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                    state.pending.remove(&req);
                    Err(Error::Timeout {
                        op: "subscribe",
                        timeout,
                    })
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.disconnected_err()),
            };
            results.push(item);
        }
        Ok(results)
    }

    /// Ends this connection's subscription on `handle`.
    pub fn unsubscribe(&self, handle: u32) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Unsubscribe(HandleOnly { handle }),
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

    /// Promotes an `attach` subscription on `handle` to `own` with protocol 1.9/1.10 options
    /// (`if_vacant`, `transient`, `lease`, `recall`, and optional atomic resize).
    pub fn take_with(&self, handle: u32, opts: &TakeOptions) -> Result<TakeReply, Error> {
        self.request(Op::Take(Take {
            handle,
            cols: opts.size.map(|pair| pair.0),
            rows: opts.size.map(|pair| pair.1),
            if_vacant: opts.if_vacant.then_some(true),
            transient: opts.transient.then_some(true),
            lease: opts.lease.clone(),
            recall: opts.recall.then_some(true),
        }))
    }

    /// (1.9, feature `release`) Gives up ownership on `handle` in place, demoting to `attach`
    /// (`lossy`), optionally restoring `restore`.
    pub fn release(&self, handle: u32, restore: Option<(u16, u16)>) -> Result<ReleaseReply, Error> {
        self.request(Op::Release(Release {
            handle,
            restore: restore.map(|(cols, rows)| Size { cols, rows }),
        }))
    }

    /// (1.9, feature `viewport`) Reports advisory viewer dimensions `(cols, rows)` without
    /// resizing the PTY.
    pub fn viewport(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Viewport(Viewport { handle, cols, rows }),
            PendingEffect::Viewport {
                handle,
                viewport: Size { cols, rows },
            },
        )?;
        Ok(())
    }

    /// (1.10, feature `suspend`) Suspends or unsuspends frame delivery for a single handle or all
    /// handles on this connection (`all: Some(true)`).
    pub fn suspend(&self, req: &Suspend) -> Result<(), Error> {
        let _: Empty = self.request_with_effect(
            Op::Suspend(req.clone()),
            PendingEffect::Suspend {
                handle: req.handle,
                all: req.all.unwrap_or(false),
                suspended: req.suspended,
            },
        )?;
        Ok(())
    }

    /// (1.9, feature `sync`) Input-ordered barrier answering with the terminal's `seq` once all
    /// earlier input on `handle` has entered its input queue.
    pub fn sync(&self, handle: u32) -> Result<SyncReply, Error> {
        self.request(Op::Sync(HandleOnly { handle }))
    }

    /// Resizes `handle` (requires [`Role::Own`]).
    pub fn resize(&self, handle: u32, cols: u16, rows: u16) -> Result<(), Error> {
        let _: Empty = self.request(Op::Resize(Resize { handle, cols, rows }))?;
        Ok(())
    }

    /// Requests a fresh `REPAINT` frame on `handle` (`mode: "raw"` subscriptions only).
    pub fn repaint(&self, handle: u32) -> Result<(), Error> {
        let _: Empty = self.request(Op::Repaint(RepaintOp {
            handle,
            history_rows: None,
        }))?;
        Ok(())
    }

    /// Captures terminal `opts.id`'s server-side screen (and optional scrollback).
    pub fn capture(&self, opts: &Capture) -> Result<CaptureReply, Error> {
        paths::validate_name("terminal id", &opts.id).map_err(Error::Start)?;
        self.request(Op::Capture(opts.clone()))
    }

    /// Scrolls this connection's view into scrollback or returns to the live screen.
    pub fn view(&self, handle: u32, view: View) -> Result<ViewReply, Error> {
        let (delta, live) = match view {
            View::Delta(rows) => (Some(rows), None),
            View::Live => (None, Some(true)),
        };
        self.request(Op::View(WireView {
            handle,
            delta,
            live,
        }))
    }

    /// Sends one W3C key event for `g3d-termd` to encode against the terminal's live modes.
    pub fn key(&self, handle: u32, key: &Key) -> Result<(), Error> {
        let mut wire_key = key.clone();
        wire_key.handle = handle;
        let _: WrittenReply = self.request(Op::Key(wire_key))?;
        Ok(())
    }

    /// Pastes `text` into `handle` (`allow_unsafe: true`), streaming in chunks with `more: true`
    /// when `text` exceeds a single frame's budget.
    pub fn paste(&self, handle: u32, text: &str) -> Result<(), Error> {
        self.paste_checked(handle, text, true)
    }

    /// Pastes `text` into `handle` with explicit `allow_unsafe`.
    pub fn paste_checked(&self, handle: u32, text: &str, allow_unsafe: bool) -> Result<(), Error> {
        let welcome = self.welcome();
        let max_frame = self.shared.max_frame_bytes();
        let max_chunk = (max_frame.saturating_sub(1024) / 6).clamp(4, MAX_PASTE_CHUNK_CAP);

        if text.len() <= max_chunk || !welcome.has_feature("paste_stream") {
            let _: WrittenReply = self.request(Op::Paste(Paste {
                handle,
                text: text.to_owned(),
                allow_unsafe: allow_unsafe.then_some(true),
                more: None,
            }))?;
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
            let result: Result<WrittenReply, Error> = self.request(Op::Paste(Paste {
                handle,
                text: chunk.to_owned(),
                allow_unsafe: allow,
                more: has_more.then_some(true),
            }));
            if let Err(err) = result {
                if has_more && matches!(err, Error::Wire(_)) {
                    let _: Result<WrittenReply, Error> = self.request(Op::Paste(Paste {
                        handle,
                        text: String::new(),
                        allow_unsafe: None,
                        more: None,
                    }));
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Sends one pointer event on `handle`.
    pub fn mouse(&self, handle: u32, ev: &Mouse) -> Result<(), Error> {
        let mut wire_mouse = ev.clone();
        wire_mouse.handle = handle;
        let _: WrittenReply = self.request(Op::Mouse(wire_mouse))?;
        Ok(())
    }

    /// Writes raw PTY input bytes to `handle` (`INPUT` data frames, chunked under `max_frame`).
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

    /// Reports whether the connection is up (not reconnecting, not fatally disconnected, and not
    /// closed by the client) from its state alone: never waits on the writer, which a stalled
    /// daemon can hold for as long as it stops reading.
    pub fn is_writable(&self) -> bool {
        !self.shared.closed_by_client.load(Ordering::Acquire)
            && self
                .shared
                .conn
                .lock()
                .is_ok_and(|state| !state.reconnecting && state.fatal.is_none())
    }

    /// Kills terminal `id` by the daemon's process-tree close rule.
    pub fn kill(&self, id: &str) -> Result<(), Error> {
        let _: Empty = self.request(Op::Kill(Kill {
            id: id.to_owned(),
            signal: None,
        }))?;
        Ok(())
    }

    /// Kills terminal `id` starting with `signal` (`"HUP"`, `"TERM"`, or `"KILL"`).
    pub fn kill_with_signal(&self, id: &str, signal: &str) -> Result<(), Error> {
        let _: Empty = self.request(Op::Kill(Kill {
            id: id.to_owned(),
            signal: Some(signal.to_owned()),
        }))?;
        Ok(())
    }

    /// Fetches the daemon's status document once.
    pub fn status(&self) -> Result<serde_json::Value, Error> {
        let reply: RawStatusReply = self.request(Op::Status)?;
        Ok(reply.status)
    }

    /// Subscribes to pushed [`Event::Status`] documents, returning the clamped interval in ms.
    pub fn status_follow(&self, interval_ms: Option<u64>) -> Result<u64, Error> {
        let reply: StatusFollowReply = self.request_with_effect(
            Op::StatusFollow(StatusFollow { interval_ms }),
            PendingEffect::StatusFollow { interval_ms },
        )?;
        Ok(reply.interval_ms)
    }

    /// Stops pushed [`Event::Status`] documents on this connection.
    pub fn status_unfollow(&self) -> Result<(), Error> {
        let _: Empty =
            self.request_with_effect(Op::StatusUnfollow, PendingEffect::StatusUnfollow)?;
        Ok(())
    }

    /// Subscribes to pushed terminal lifecycle events (`Op::TerminalsFollow`, protocol 1.8),
    /// returning the atomic initial terminal snapshot paired with a typed push receiver
    /// ([`TerminalsFollow`]).
    ///
    /// Automatically restores the subscription in the 1-RTT reconnect burst after a daemon
    /// restart, emitting [`TerminalsFollowEvent::Snapshot`] with the fresh terminal set.
    pub fn terminals_follow(&self) -> Result<TerminalsFollow, Error> {
        let (tx, rx) = mpsc::channel();
        let reply: TerminalsFollowReply =
            self.request_with_effect(Op::TerminalsFollow, PendingEffect::TerminalsFollow { tx })?;
        Ok(TerminalsFollow {
            initial: reply.terminals,
            rx,
            handle: self.clone(),
        })
    }

    /// Stops pushed terminal lifecycle events (`Op::TerminalsUnfollow`) and closes any active
    /// [`TerminalsFollow`] channel on this connection.
    pub fn terminals_unfollow(&self) -> Result<(), Error> {
        let _: Empty =
            self.request_with_effect(Op::TerminalsUnfollow, PendingEffect::TerminalsUnfollow)?;
        Ok(())
    }

    /// Liveness round trip (`ping`).
    pub fn ping(&self) -> Result<(), Error> {
        let _: Empty = self.request(Op::Ping)?;
        Ok(())
    }

    /// Aborts an in-flight reconnect dial (`dial_for_reconnect`) that is blocked waiting on a
    /// silent holder, causing the reader thread to close that socket and immediately dial fresh.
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

    /// Immediately closes this client connection without waiting for [`Termd`] to drop.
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
    /// Marked closed by this client while the stop is out (the daemon's EOF that follows is no
    /// loss); a refused stop leaves the connection writable.
    pub fn stop(&self) -> Result<(), Error> {
        self.shared.closed_by_client.store(true, Ordering::Release);
        let reply: Result<Empty, Error> = self.request(Op::Stop);
        if reply.is_err() {
            self.shared.closed_by_client.store(false, Ordering::Release);
        }
        reply.map(|_| ())
    }

    /// Starts an in-place daemon brain upgrade (or holder + brain with `holder = true`).
    pub fn upgrade(&self, binary: Option<&Path>, holder: bool) -> Result<u64, Error> {
        let reply: UpgradeReply = self.request(Op::Upgrade(Upgrade {
            binary: binary.map(|path| path.display().to_string()),
            holder: holder.then_some(true),
        }))?;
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

    fn request<T: DeserializeOwned>(&self, op: Op) -> Result<T, Error> {
        self.request_with_effect(op, PendingEffect::None)
    }

    fn request_with_effect<T: DeserializeOwned>(
        &self,
        op: Op,
        effect: PendingEffect,
    ) -> Result<T, Error> {
        let name = op_name(&op);
        let timeout = self.shared.request_timeout();
        let start = Instant::now();
        self.wait_until_writable()?;

        let req = self.shared.next_req.fetch_add(1, Ordering::Relaxed);
        let wire_bytes = frame::encode_json(ty::REQUEST, 0, &Request { req, op });
        let payload_len = wire_bytes.len() - frame::HEADER_LEN;
        let max_frame = self.shared.max_frame_bytes();
        if payload_len > max_frame {
            return Err(Error::Wire(WireError::new(
                code::TOO_LARGE,
                format!(
                    "the `{name}` request is {payload_len} B as JSON; daemon max_frame is {max_frame} B"
                ),
            )));
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
            if let Some(ref fatal) = state.fatal {
                return Err(fatal.to_error());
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
                let removed = state.pending.remove(&req).is_some();
                (removed, state.fatal.clone())
            };
            if !removed {
                if let Ok(reply) = reply_rx.try_recv() {
                    return reply.and_then(|payload| {
                        serde_json::from_slice(&payload)
                            .map_err(|err| Error::Protocol(format!("{name} reply: {err}")))
                    });
                }
            }
            if let Some(fatal) = fatal {
                return Err(fatal.to_error());
            }
            return Err(Error::Io(io_err));
        }

        let remaining = timeout
            .saturating_sub(start.elapsed())
            .max(Duration::from_millis(1));
        match reply_rx.recv_timeout(remaining) {
            Ok(Ok(payload)) => serde_json::from_slice(&payload)
                .map_err(|err| Error::Protocol(format!("{name} reply: {err}"))),
            Ok(Err(err)) => Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut state = self.shared.conn.lock().expect("conn mutex poisoned");
                state.pending.remove(&req);
                Err(Error::Timeout { op: name, timeout })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.disconnected_err()),
        }
    }
}

fn subscribe_pending_effect(opts: &Subscribe) -> PendingEffect {
    PendingEffect::Subscribe {
        id: opts.id.clone(),
        mode: opts.mode,
        role: opts.role,
        history_rows: opts.history_rows.unwrap_or(0),
        flow: opts.flow,
        viewport: opts.viewport,
        state_events: opts.state_events.unwrap_or(false),
        suspended: opts.suspended.unwrap_or(false),
        last_created_at: opts.last_created_at,
    }
}

/// Live client connection to `g3d-termd` owning the event receiver and reader thread.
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
        if target.bus_stream_target().is_some() {
            return Err(Error::Start(
                "cannot spawn local g3d-termd for Target::BusStream; use Termd::connect_with"
                    .into(),
            ));
        }
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        match dial_once(target, &socket_path, client_name) {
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

        let (bin, output) = Self::start_daemon(target, &options)?;
        let stderr_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        let deadline = Instant::now() + options.startup_timeout;
        let mut sleep_dur = Duration::from_millis(20);
        loop {
            match dial_once(target, &socket_path, client_name) {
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

    /// Runs `g3d-termd --daemon` for a local `target` and waits for that command (not the
    /// daemon) to exit. The holder binds its socket before it detaches, so once this returns
    /// `Ok` a fresh daemon is listening; a concurrent starter's daemon may still be binding.
    pub fn start_daemon(
        target: &Target,
        options: &ConnectOptions,
    ) -> Result<(PathBuf, std::process::Output), Error> {
        if target.bus_stream_target().is_some() {
            return Err(Error::Start(
                "cannot spawn local g3d-termd for Target::BusStream".into(),
            ));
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
        Ok((bin, output))
    }

    /// Connects to an already-running daemon (or `Target::BusStream`) without starting one.
    pub fn connect(
        target: &Target,
        client_name: &str,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        Self::connect_with(target, client_name, ConnectOptions::default(), wake)
    }

    /// Connects to an already-running daemon (or `Target::BusStream`) with custom [`ConnectOptions`].
    pub fn connect_with(
        target: &Target,
        client_name: &str,
        options: ConnectOptions,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        let (sock, decoder, welcome) = dial_once(target, &socket_path, client_name)?;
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
            conn: Mutex::new(ConnState {
                pending: HashMap::new(),
                reconnecting: false,
                fatal: None,
            }),
            conn_cv: Condvar::new(),
            subs: Mutex::new(SubTable {
                by_handle: BTreeMap::new(),
                status_follow: None,
                terminals_follow: false,
                conn_suspended: false,
            }),
            terminals_follow_tx: Mutex::new(None),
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

/// Reads one newline-terminated UTF-8 line from `sock` one byte at a time so zero post-`\n`
/// `g3d-termd` binary frame bytes are consumed before [`FrameDecoder`] takes over.
fn read_json_line_exact(sock: &mut UnixStream) -> Result<Vec<u8>, Error> {
    let mut line = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        match sock.read(&mut byte) {
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream.sock closed before dial reply",
                )));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Ok(line);
                }
                if line.len() >= MAX_BUS_DIAL_LINE_BYTES {
                    return Err(Error::Protocol(format!(
                        "stream.sock dial reply exceeded {MAX_BUS_DIAL_LINE_BYTES} bytes"
                    )));
                }
                line.push(byte[0]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
}

/// Runs the 1-line JSON `dial` handshake on an already-connected `stream.sock` `UnixStream`.
fn perform_bus_stream_dial(sock: &mut UnixStream, host: &str, ns: &str) -> Result<(), Error> {
    let req = BusDialReq {
        op: "dial",
        host,
        service: format!("termd/{ns}"),
    };
    let mut line = serde_json::to_vec(&req)
        .map_err(|err| Error::Protocol(format!("bus dial encode: {err}")))?;
    line.push(b'\n');
    sock.write_all(&line)?;

    let reply_bytes = read_json_line_exact(sock)?;
    let reply: BusDialReply = serde_json::from_slice(&reply_bytes)
        .map_err(|err| Error::Protocol(format!("stream.sock dial reply JSON: {err}")))?;
    if reply.ok {
        return Ok(());
    }
    Err(Error::BusDial(BusDialError {
        code: reply.code.unwrap_or_else(|| "unknown".to_owned()),
        message: reply.message.unwrap_or_default(),
    }))
}

/// Connects to `socket_path`, verifies directory ownership/mode and peer UID, runs the optional
/// `Target::BusStream` `dial` line, and completes the `HELLO` / `WELCOME` handshake.
fn dial_once(
    target: &Target,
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

    let is_bus = target.bus_stream_target().is_some();
    let handshake_limit = Some(if is_bus {
        BUS_DIAL_HANDSHAKE_TIMEOUT
    } else {
        Duration::from_secs(5)
    });
    let _ = sock.set_read_timeout(handshake_limit);
    let _ = sock.set_write_timeout(handshake_limit);

    if let Some((_, host, ns)) = target.bus_stream_target() {
        if let Err(err) = perform_bus_stream_dial(&mut sock, host, ns) {
            let _ = sock.shutdown(Shutdown::Both);
            return Err(err);
        }
    }

    let hello = Hello {
        proto: PROTO,
        client: client_name.to_owned(),
    };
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

fn dial_for_reconnect(
    shared: &Shared,
    target: &Target,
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

    let dial_res = if let Some((_, host, ns)) = target.bus_stream_target() {
        let _ = sock.set_read_timeout(Some(BUS_DIAL_HANDSHAKE_TIMEOUT));
        let _ = sock.set_write_timeout(Some(BUS_DIAL_HANDSHAKE_TIMEOUT));
        let res = perform_bus_stream_dial(&mut sock, host, ns);
        let _ = sock.set_read_timeout(None);
        let _ = sock.set_write_timeout(None);
        res
    } else {
        Ok(())
    };

    let (write_res, read_res, mut decoder) = match dial_res {
        Ok(()) => {
            let hello = Hello {
                proto: PROTO,
                client: client_name.to_owned(),
            };
            let write_res = sock.write_all(&frame::encode_json(ty::HELLO, 0, &hello));
            let mut decoder = FrameDecoder::default();
            let read_res = read_next_frame(&mut sock, &mut decoder);
            (write_res, read_res, decoder)
        }
        Err(dial_err) => (Ok(()), Err(dial_err), FrameDecoder::default()),
    };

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
        (Err(err @ (Error::Wire(_) | Error::BusDial(_))), _) => Err(err),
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

/// Writes `op` without waiting for its reply (the reader drops replies nobody waits on).
fn send_fire_and_forget(shared: &Arc<Shared>, op: Op) {
    let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
    let wire_bytes = frame::encode_json(ty::REQUEST, 0, &Request { req, op });
    if let Ok(mut guard) = shared.writer.try_lock() {
        if let Some(stream) = guard.as_mut() {
            let _ = stream.write_all(&wire_bytes);
        }
        return;
    }
    let shared_clone = Arc::clone(shared);
    let _ = thread::Builder::new()
        .name("termd-fire-and-forget".into())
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
                if let Ok(mut writer_guard) = shared.writer.lock() {
                    *writer_guard = None;
                }
                if let Ok(mut ctl_guard) = shared.reader_ctl.lock() {
                    *ctl_guard = None;
                }
                // On `Target::BusStream`, with nothing registered to restore, end the connection:
                // the caller (term-session's `TerminalDirectory`) owns redialing.
                let bus_stream_nothing_to_restore = target.bus_stream_target().is_some() && {
                    let table = shared.subs.lock().expect("subs mutex poisoned");
                    table.by_handle.is_empty()
                        && table.status_follow.is_none()
                        && !table.terminals_follow
                };
                if !verdict.recoverable || bus_stream_nothing_to_restore {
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
                let prev_instance = shared
                    .welcome
                    .lock()
                    .expect("welcome mutex poisoned")
                    .instance
                    .clone();

                match reconnect_and_restore(
                    &shared,
                    &target,
                    &client_name,
                    prev_instance.as_deref(),
                ) {
                    Ok(Some(restored)) => {
                        sock = restored.sock;
                        decoder = restored.decoder;
                        buffered = restored.early_frames;
                        if !push_event(
                            &events_tx,
                            wake.as_ref(),
                            Event::Reconnected {
                                restart: verdict.planned,
                                instance: restored.instance,
                                generation: restored.generation,
                            },
                        ) {
                            return;
                        }
                        if let Some(terminals) = restored.terminals_snapshot {
                            push_terminals_follow_event(
                                &shared,
                                wake.as_ref(),
                                TerminalsFollowEvent::Snapshot(terminals),
                            );
                        }
                        for (dead_handle, ended) in restored.closed_handles {
                            if !push_event(
                                &events_tx,
                                wake.as_ref(),
                                Event::Closed {
                                    handle: dead_handle,
                                    ended,
                                },
                            ) {
                                return;
                            }
                        }
                        continue;
                    }
                    Ok(None) => {
                        fail_all_pending(&shared, false, None, "client closed", true);
                        return;
                    }
                    Err(fatal) => {
                        if let Ok(mut ctl_guard) = shared.reader_ctl.lock() {
                            *ctl_guard = None;
                        }
                        if shared.closed_by_client.load(Ordering::Acquire) {
                            fail_all_pending(&shared, false, None, "client closed", true);
                            return;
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
        let _ = pending.tx.send(Err(Error::Disconnected {
            restart,
            code: code.map(str::to_owned),
            message: message.to_owned(),
        }));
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
        let _ = pending.tx.send(Err(Error::Disconnected {
            restart,
            code: code_owned.clone(),
            message: message.to_owned(),
        }));
    }
    shared.conn_cv.notify_all();
    drop(state);
    if permanent {
        if let Ok(mut tx_slot) = shared.terminals_follow_tx.lock() {
            *tx_slot = None;
        }
    }
}

type ClosedHandleNotice = (u32, Option<EndedInfo>);

struct RestoreOutcome {
    sock: UnixStream,
    decoder: FrameDecoder,
    instance: Option<String>,
    generation: Option<u64>,
    closed_handles: Vec<ClosedHandleNotice>,
    terminals_snapshot: Option<Vec<TermInfo>>,
    early_frames: VecDeque<Frame>,
}

fn reconnect_and_restore(
    shared: &Arc<Shared>,
    target: &Target,
    client_name: &str,
    prev_instance: Option<&str>,
) -> Result<Option<RestoreOutcome>, DisconnectFatal> {
    let socket_path = target.resolve_socket().map_err(|msg| DisconnectFatal {
        restart: false,
        code: None,
        message: msg,
    })?;
    let is_bus = target.bus_stream_target().is_some();
    let max_eof_retries = if is_bus { 1 } else { MAX_HANDSHAKE_EOF_RETRIES };

    let mut eof_retries = 0usize;
    let (mut new_sock, mut new_decoder, welcome) = loop {
        match dial_for_reconnect(shared, target, &socket_path, client_name) {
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
            Err(Error::BusDial(dial_err)) => {
                // `stream.sock` answered with a structured bus error (`host_offline`, `not_ready`,
                // `bus_down`, `timeout`, `refused`, ...): fail immediately with zero retry loop so
                // `BusLinkWatcher` (or manual Retry on `timeout`) drives recovery.
                return Err(DisconnectFatal {
                    restart: false,
                    code: Some(dial_err.code),
                    message: dial_err.message,
                });
            }
            Err(err) if err.is_not_running() => {
                return Err(DisconnectFatal {
                    restart: false,
                    code: Some(if is_bus {
                        code::BUS_DOWN.to_owned()
                    } else {
                        code::HOLDER_LOST.to_owned()
                    }),
                    message: if is_bus {
                        "bus stream socket is unavailable".into()
                    } else {
                        "nothing listens any more: the namespace and its terminals are gone".into()
                    },
                });
            }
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
            Err(Error::Io(ref io_err))
                if matches!(
                    io_err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                eof_retries += 1;
                if eof_retries >= max_eof_retries {
                    // For `Target::BusStream`, `stream.sock` already answered `{"ok":true}` before
                    // this EOF (the remote `g3d-termd` closed before `WELCOME`), so do NOT mislabel
                    // it as `BUS_DOWN`: the bus itself is up and no `Bus(up)` edge will arrive.
                    return Err(DisconnectFatal {
                        restart: false,
                        code: Some(code::HOLDER_LOST.to_owned()),
                        message: format!("daemon closed during reconnect handshake: {io_err}"),
                    });
                }
            }
            Err(Error::Io(ref io_err))
                if matches!(
                    io_err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(DisconnectFatal {
                    restart: false,
                    code: Some(code::TIMEOUT.to_owned()),
                    message: format!("reconnect handshake timed out: {io_err}"),
                });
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

    // Pipeline ALL `N` re-subscribes (plus `status_follow` if active) in ONE write burst (`1 RTT`)
    // before reading replies, buffering any interleaved frames (`EVENT state`, `REPAINT`, `OUTPUT`)
    // in exact arrival order.
    let _ = new_sock.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = new_sock.set_write_timeout(Some(Duration::from_secs(10)));

    let (subs_snapshot, status_follow, terminals_follow, conn_suspended) = {
        let table = shared.subs.lock().expect("subs mutex poisoned");
        (
            table.by_handle.values().cloned().collect::<Vec<_>>(),
            table.status_follow,
            table.terminals_follow,
            table.conn_suspended,
        )
    };

    let supports_viewport = welcome.has_feature("viewport");
    let supports_state_table = welcome.has_feature("state_table");
    let supports_suspend = welcome.has_feature("suspend");
    let supports_cells = welcome.has_feature("cells");
    let supports_terminals_follow = welcome.has_feature("terminals_follow");

    let mut burst = Vec::with_capacity(subs_snapshot.len() * 192 + 128);
    let mut suspend_req: Option<u64> = None;
    if conn_suspended && supports_suspend {
        // Restore the orthogonal connection-wide suspend flag BEFORE the N pipelined `Subscribe`
        // frames so `g3d-termd` inherits `conn_suspended = true` onto every re-subscribed handle
        // without polluting per-handle `handle_suspended` (which `all: false` cannot clear).
        let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
        burst.extend_from_slice(&frame::encode_json(
            ty::REQUEST,
            0,
            &Request {
                req,
                op: Op::Suspend(Suspend {
                    handle: None,
                    all: Some(true),
                    suspended: true,
                }),
            },
        ));
        suspend_req = Some(req);
    }
    let mut pending_subs: HashMap<u64, TrackedSub> = HashMap::with_capacity(subs_snapshot.len());
    for mut tracked in subs_snapshot {
        if tracked.mode == Mode::Cells && !supports_cells {
            // Reconnected to a pre-1.11 daemon (downgrade): `mode: "cells"` would be refused,
            // so resubscribe raw. The session sees `REPAINT`/`OUTPUT` again and falls back to
            // its own VT; the tracked mode stays raw for every later reconnect.
            eprintln!(
                "termd-client: daemon {:?} lacks feature \"cells\"; resubscribing `{}` in raw mode",
                welcome.proto, tracked.id
            );
            tracked.mode = Mode::Raw;
        }
        let want_role = if tracked.role == Role::Watch {
            Role::Watch
        } else if tracked.state_events {
            // 1.10 handles always re-subscribe `Attach` so they repaint cleanly without stealing
            // ownership; `term-session`'s single ownership-recovery controller decides recall or
            // vacant durable reclaim from the authoritative `EVENT state`.
            Role::Attach
        } else {
            tracked.role
        };
        let sub_req = Subscribe {
            id: tracked.id.clone(),
            mode: tracked.mode,
            role: want_role,
            history_rows: (tracked.mode != Mode::Cells && tracked.history_rows > 0)
                .then_some(tracked.history_rows),
            flow: tracked.flow,
            cols: None,
            rows: None,
            if_vacant: None,
            transient: None,
            lease: None,
            viewport: supports_viewport.then_some(tracked.viewport).flatten(),
            state_events: (tracked.state_events && supports_state_table).then_some(true),
            suspended: (tracked.handle_suspended && supports_suspend).then_some(true),
            last_created_at: tracked.last_created_at,
        };
        let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
        burst.extend_from_slice(&frame::encode_json(
            ty::REQUEST,
            0,
            &Request {
                req,
                op: Op::Subscribe(sub_req),
            },
        ));
        pending_subs.insert(req, tracked);
    }

    let mut status_req: Option<u64> = None;
    if let Some(interval_ms) = status_follow {
        let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
        burst.extend_from_slice(&frame::encode_json(
            ty::REQUEST,
            0,
            &Request {
                req,
                op: Op::StatusFollow(StatusFollow { interval_ms }),
            },
        ));
        status_req = Some(req);
    }

    let mut terminals_follow_req: Option<u64> = None;
    if terminals_follow && supports_terminals_follow {
        let req = shared.next_req.fetch_add(1, Ordering::Relaxed);
        burst.extend_from_slice(&frame::encode_json(
            ty::REQUEST,
            0,
            &Request {
                req,
                op: Op::TerminalsFollow,
            },
        ));
        terminals_follow_req = Some(req);
    }

    if !burst.is_empty() {
        if let Err(io_err) = new_sock.write_all(&burst) {
            let _ = new_sock.shutdown(Shutdown::Both);
            return Err(DisconnectFatal {
                restart: false,
                code: None,
                message: format!("pipelined re-subscribe write failed: {io_err}"),
            });
        }
    }

    let mut early_frames = VecDeque::new();
    let mut closed_handles = Vec::new();
    let mut updated_subs = BTreeMap::new();
    let mut terminals_snapshot: Option<Vec<TermInfo>> = None;

    while !pending_subs.is_empty()
        || status_req.is_some()
        || terminals_follow_req.is_some()
        || suspend_req.is_some()
    {
        let frame = match read_next_frame(&mut new_sock, &mut new_decoder) {
            Ok(f) => f,
            Err(err) => {
                let _ = new_sock.shutdown(Shutdown::Both);
                let code = match &err {
                    Error::Io(io_err)
                        if matches!(
                            io_err.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) =>
                    {
                        Some(code::TIMEOUT.to_owned())
                    }
                    _ => err.code().map(str::to_owned),
                };
                return Err(DisconnectFatal {
                    restart: false,
                    code,
                    message: format!("pipelined re-subscribe read failed: {err}"),
                });
            }
        };
        if frame.ty == ty::REPLY {
            let head: ReplyHead = match serde_json::from_slice(&frame.payload) {
                Ok(h) => h,
                Err(err) => {
                    let _ = new_sock.shutdown(Shutdown::Both);
                    return Err(DisconnectFatal {
                        restart: false,
                        code: None,
                        message: format!("REPLY JSON during reconnect: {err}"),
                    });
                }
            };
            if suspend_req == Some(head.req) {
                suspend_req = None;
                continue;
            }
            if status_req == Some(head.req) {
                status_req = None;
                continue;
            }
            if terminals_follow_req == Some(head.req) {
                terminals_follow_req = None;
                if head.ok {
                    if let Ok(reply) =
                        serde_json::from_slice::<TerminalsFollowReply>(&frame.payload)
                    {
                        terminals_snapshot = Some(reply.terminals);
                    }
                }
                continue;
            }
            if let Some(mut tracked) = pending_subs.remove(&head.req) {
                if head.ok {
                    let reply: SubscribeReply = match serde_json::from_slice(&frame.payload) {
                        Ok(r) => r,
                        Err(err) => {
                            let _ = new_sock.shutdown(Shutdown::Both);
                            return Err(DisconnectFatal {
                                restart: false,
                                code: None,
                                message: format!("subscribe reply JSON during reconnect: {err}"),
                            });
                        }
                    };
                    tracked.handle = reply.handle;
                    if let Some(created_at) = reply.created_at {
                        tracked.last_created_at = Some(created_at);
                    }
                    updated_subs.insert(reply.handle, tracked);
                } else {
                    let wire_err = head.error.unwrap_or_else(|| {
                        WireError::new("unknown", "reply ok=false without error object")
                    });
                    if wire_err.code == code::NO_TERMINAL {
                        closed_handles.push((tracked.handle, wire_err.ended.map(|e| *e)));
                    } else {
                        let _ = new_sock.shutdown(Shutdown::Both);
                        return Err(DisconnectFatal {
                            restart: false,
                            code: Some(wire_err.code.clone()),
                            message: format!("re-subscribe `{}` failed: {wire_err}", tracked.id),
                        });
                    }
                }
                continue;
            }
        }
        early_frames.push_back(frame);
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
        if terminals_follow && terminals_snapshot.is_none() {
            // The new daemon lacks `terminals_follow` or refused it: end the follower's channel
            // so it sees `Disconnected` instead of waiting on a feed that will never come.
            table.terminals_follow = false;
        }
    }
    if terminals_follow && terminals_snapshot.is_none() {
        if let Ok(mut slot) = shared.terminals_follow_tx.lock() {
            *slot = None;
        }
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

    Ok(Some(RestoreOutcome {
        sock: new_sock,
        decoder: new_decoder,
        instance,
        generation,
        closed_handles,
        terminals_snapshot,
        early_frames,
    }))
}

fn apply_pending_effect(shared: &Shared, effect: PendingEffect, outcome: &Result<Vec<u8>, Error>) {
    match effect {
        PendingEffect::None => {}
        PendingEffect::Subscribe {
            id,
            mode,
            role,
            history_rows,
            flow,
            viewport,
            state_events,
            suspended,
            last_created_at,
        } => {
            if let Ok(payload) = outcome {
                if let Ok(sub) = serde_json::from_slice::<Subscription>(payload) {
                    let mut table = shared.subs.lock().expect("subs mutex poisoned");
                    table.by_handle.insert(
                        sub.handle,
                        TrackedSub {
                            id,
                            handle: sub.handle,
                            mode,
                            role: if state_events { role } else { sub.role },
                            history_rows,
                            flow,
                            viewport,
                            state_events,
                            handle_suspended: suspended,
                            last_created_at: sub.created_at.or(last_created_at),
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
        PendingEffect::Viewport { handle, viewport } => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    tracked.viewport = Some(viewport);
                }
            }
        }
        PendingEffect::Suspend {
            handle,
            all,
            suspended,
        } => {
            if outcome.is_ok() {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if all {
                    table.conn_suspended = suspended;
                } else if let Some(h) = handle {
                    if let Some(tracked) = table.by_handle.get_mut(&h) {
                        tracked.handle_suspended = suspended;
                    }
                }
            }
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
        PendingEffect::TerminalsFollow { tx } => {
            if outcome.is_ok() {
                if let Ok(mut slot) = shared.terminals_follow_tx.lock() {
                    *slot = Some(tx);
                }
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.terminals_follow = true;
            }
        }
        PendingEffect::TerminalsUnfollow => {
            if outcome.is_ok() {
                if let Ok(mut slot) = shared.terminals_follow_tx.lock() {
                    *slot = None;
                }
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.terminals_follow = false;
            }
        }
    }
}

fn push_terminals_follow_event(
    shared: &Arc<Shared>,
    wake: &(dyn Fn() + Send),
    ev: TerminalsFollowEvent,
) {
    let mut slot = match shared.terminals_follow_tx.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(tx) = slot.as_ref() {
        if tx.send(ev).is_ok() {
            drop(slot);
            wake();
        } else {
            // The follower dropped its receiver: stop the daemon's feed so it is not re-followed
            // on every reconnect.
            *slot = None;
            drop(slot);
            shared
                .subs
                .lock()
                .expect("subs mutex poisoned")
                .terminals_follow = false;
            send_fire_and_forget(shared, Op::TerminalsUnfollow);
        }
    }
}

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
                    apply_pending_effect(shared, pending.effect, &outcome);
                    let _ = pending.tx.send(outcome);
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
        ty::CELLS => push_event(
            events_tx,
            wake,
            Event::Cells {
                handle: frame.stream,
                payload: frame.payload,
            },
        ),
        ty::EVENT => route_json_event(shared, frame.stream, &frame.payload, events_tx, wake),
        _ => true,
    }
}

#[derive(Deserialize)]
struct EvTag {
    ev: String,
}

fn route_json_event(
    shared: &Arc<Shared>,
    handle: u32,
    payload: &[u8],
    events_tx: &mpsc::Sender<Event>,
    wake: &(dyn Fn() + Send),
) -> bool {
    // Keep `Event::Status` as untyped `serde_json::Value` so callers and partial-status tests
    // continue consuming arbitrary status fields without strict schema coupling.
    if let Ok(tag) = serde_json::from_slice::<EvTag>(payload) {
        if tag.ev == "status" {
            if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(payload) {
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
            return true;
        }
    }

    let Ok(ev) = serde_json::from_slice::<WireEvent>(payload) else {
        return true;
    };
    match ev {
        WireEvent::State(state) => {
            {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    tracked.last_created_at = Some(state.created_at);
                    // Do NOT copy `state.you.suspended` into `handle_suspended`: `you.suspended`
                    // is the effective `handle_suspended || conn_suspended` OR.
                    tracked.viewport = state.you.viewport;
                }
            }
            push_event(events_tx, wake, Event::State { handle, state })
        }
        WireEvent::Size { cols, rows, seq } => push_event(
            events_tx,
            wake,
            Event::Size {
                handle,
                cols,
                rows,
                seq,
            },
        ),
        WireEvent::Title { title } => push_event(events_tx, wake, Event::Title { handle, title }),
        WireEvent::Modes(m) => push_event(
            events_tx,
            wake,
            Event::Modes {
                handle,
                alt: m.alt,
                mouse: m.mouse,
                mouse_sgr: m.mouse_sgr,
                bracketed_paste: m.bracketed_paste,
                app_cursor: m.app_cursor,
                focus: m.focus,
            },
        ),
        WireEvent::Bell => push_event(events_tx, wake, Event::Bell { handle }),
        WireEvent::Pwd { pwd } => push_event(events_tx, wake, Event::Pwd { handle, pwd }),
        WireEvent::Role { role, reason } => {
            {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                if let Some(tracked) = table.by_handle.get_mut(&handle) {
                    if !tracked.state_events {
                        tracked.role = role;
                    }
                }
            }
            push_event(
                events_tx,
                wake,
                Event::Role {
                    handle,
                    role,
                    reason,
                },
            )
        }
        WireEvent::Owner { owner, .. } => {
            push_event(events_tx, wake, Event::Owner { handle, owner })
        }
        WireEvent::Writer { writer } => {
            push_event(events_tx, wake, Event::Writer { handle, writer })
        }
        WireEvent::Lagged { dropped, seq } => {
            let alive = push_event(
                events_tx,
                wake,
                Event::Lagged {
                    handle,
                    dropped,
                    seq,
                },
            );
            // A 1.11 daemon resyncs a lagged `cells` subscriber itself (`EVENT lagged` ->
            // `EVENT state` -> `CELLS (FULL)`); an extra `Op::Repaint` would only send a second
            // FULL frame.
            let is_cells = shared
                .subs
                .lock()
                .expect("subs mutex poisoned")
                .by_handle
                .get(&handle)
                .is_some_and(|t| t.mode == Mode::Cells);
            if !is_cells {
                send_fire_and_forget(
                    shared,
                    Op::Repaint(RepaintOp {
                        handle,
                        history_rows: None,
                    }),
                );
            }
            alive
        }
        WireEvent::Exit {
            code, signal, seq, ..
        } => push_event(
            events_tx,
            wake,
            Event::Exit {
                handle,
                code,
                signal,
                seq,
            },
        ),
        WireEvent::Closed { .. } => {
            {
                let mut table = shared.subs.lock().expect("subs mutex poisoned");
                table.by_handle.remove(&handle);
            }
            push_event(
                events_tx,
                wake,
                Event::Closed {
                    handle,
                    ended: None,
                },
            )
        }
        WireEvent::Error { code, message } => push_event(
            events_tx,
            wake,
            Event::TermError {
                handle,
                code,
                message,
            },
        ),
        WireEvent::UpgradeFailed { message } => {
            push_event(events_tx, wake, Event::UpgradeFailed { message })
        }
        WireEvent::Namespace {
            exiting: true,
            exit_reason,
        } => {
            if let Ok(mut why) = shared.namespace_exit_reason.lock() {
                *why = exit_reason.clone();
            }
            shared.namespace_exiting.store(true, Ordering::Release);
            push_terminals_follow_event(
                shared,
                wake,
                TerminalsFollowEvent::NamespaceExiting { exit_reason },
            );
            true
        }
        WireEvent::Terminal(change) => {
            let ev = match change {
                TerminalChange::Created(info) => {
                    Some(TerminalsFollowEvent::Created(Box::new(info)))
                }
                TerminalChange::Exited {
                    id,
                    handle,
                    code,
                    signal,
                    seq,
                } => Some(TerminalsFollowEvent::Exited {
                    id,
                    handle,
                    code,
                    signal,
                    seq,
                }),
                TerminalChange::Closed { id, handle } => {
                    Some(TerminalsFollowEvent::Closed { id, handle })
                }
                TerminalChange::Unknown => None,
            };
            if let Some(ev) = ev {
                push_terminals_follow_event(shared, wake, ev);
            }
            true
        }
        WireEvent::TerminalsLagged => {
            push_terminals_follow_event(shared, wake, TerminalsFollowEvent::Lagged);
            true
        }
        WireEvent::Status(_) | WireEvent::Namespace { exiting: false, .. } | WireEvent::Unknown => {
            true
        }
    }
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
        text.chars().next().map_or(0, char::len_utf8)
    } else {
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{ExitStatus, Modes, StateReason, StateYou};
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    impl TermdHandle {
        /// Adjusts the per-request reply timeout for subsequent calls.
        pub(crate) fn set_request_timeout(&self, timeout: Duration) {
            let millis = u64::try_from(timeout.as_millis())
                .unwrap_or(u64::MAX)
                .max(1);
            self.shared
                .request_timeout_ms
                .store(millis, Ordering::Relaxed);
        }

        /// Pipelines all `N` `subscribe` requests in ONE socket write burst (`1 RTT` total), returning
        /// each subscription's individual reply in input order.
        pub(crate) fn subscribe_batch(
            &self,
            reqs: &[Subscribe],
        ) -> Result<Vec<Result<Subscription, Error>>, Error> {
            self.subscribe_batch_with_conn_suspend(reqs, false)
        }
    }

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
            proto: PROTO,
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
                "take_if_vacant".into(),
                "release".into(),
                "transient_take".into(),
                "lease_recall".into(),
                "viewport".into(),
                "sync".into(),
                "owner_meta".into(),
                "writer_meta".into(),
                "state_table".into(),
                "suspend".into(),
                "terminals_follow".into(),
            ],
            max_frame,
            instance: Some(instance.into()),
            generation: Some(generation),
            holder: None,
            conn: Some(1),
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
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let err = WireError::new(code::BRAIN_FAILED, "brain crashed 5 times");
            stream
                .write_all(&frame::encode_json(ty::ERROR, 0, &err))
                .unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        });

        let err = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {}))
            .err()
            .expect("must fail with brain_failed");
        assert!(err.is_code(code::BRAIN_FAILED), "got {err:?}");
        let _ = done_tx.send(());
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

            let lagged = serde_json::json!({"ev": "lagged", "dropped": 4096, "seq": 8192});
            stream
                .write_all(&frame::encode_json(ty::EVENT, 7, &lagged))
                .unwrap();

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
        repaint_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        drop(client);
        server.join().unwrap();
    }

    fn cells_welcome(instance: &str, generation: u64) -> Welcome {
        let mut w = mock_welcome(instance, generation, 16 << 20);
        w.features.push("cells".into());
        w
    }

    fn sample_cells_frame(seq: u64, frame_id: u64, flags: u32) -> crate::cells::CellsFrame {
        use crate::cells::{CellsFrame, CellsHeader, WireCell, WireRow, WireStyle};
        CellsFrame {
            header: CellsHeader {
                seq,
                frame_id,
                cols: 4,
                rows: 2,
                flags,
                cursor_col: 1,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    true,
                    false,
                    false,
                    crate::cells::WireCursorShape::Block,
                    false,
                ),
                format_ver: crate::cells::CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: vec![WireCell {
                    content: u32::from('A'),
                    style_idx: 0,
                    width: 1,
                }],
            }],
            clusters: Vec::new(),
            hyperlinks: None,
        }
    }

    fn reply_subscribe(stream: &mut UnixStream, req: &serde_json::Value, handle: u32) {
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": req["req"], "ok": true, "handle": handle, "role": "attach",
                    "seq": 0, "cols": 4, "rows": 2
                }),
            ))
            .unwrap();
    }

    #[test]
    fn subscribe_cells_builds_a_cells_request_without_history_or_flow() {
        let sub = <Subscribe as SubscribeExt>::cells("t1", Role::Attach);
        assert_eq!(sub.mode, Mode::Cells);
        assert_eq!(sub.history_rows, None);
        assert_eq!(sub.flow, None);
        assert_eq!(
            sub,
            Subscribe {
                mode: Mode::Cells,
                ..subscribe_raw("t1", Role::Attach)
            }
        );
        let json = serde_json::to_value(Op::Subscribe(sub)).unwrap();
        assert_eq!(json["mode"], "cells");
        assert!(json.get("history_rows").is_none(), "{json}");
    }

    #[test]
    fn cells_frames_route_undecoded_and_lagged_cells_handle_sends_no_repaint() {
        let scratch = ScratchDir::new("cellsroute");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let full = sample_cells_frame(10, 1, crate::cells::cells_flags::FULL);
        let wire_full = crate::cells::encode_cells(7, &full).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _hello = read_raw_frame(&mut stream, &mut dec).unwrap();
            stream
                .write_all(&frame::encode_json(ty::WELCOME, 0, &cells_welcome("i", 1)))
                .unwrap();
            let sub = read_raw_frame(&mut stream, &mut dec).unwrap();
            let sub_val: serde_json::Value = serde_json::from_slice(&sub.payload).unwrap();
            assert_eq!(sub_val["op"], "subscribe");
            assert_eq!(sub_val["mode"], "cells");
            reply_subscribe(&mut stream, &sub_val, 7);
            stream.write_all(&wire_full).unwrap();
            let lagged = serde_json::json!({"ev": "lagged", "dropped": 4096, "seq": 8192});
            stream
                .write_all(&frame::encode_json(ty::EVENT, 7, &lagged))
                .unwrap();
            // A trailing event: once the client has it, the reader finished `lagged`.
            stream
                .write_all(&frame::encode_json(
                    ty::EVENT,
                    7,
                    &serde_json::json!({"ev": "bell"}),
                ))
                .unwrap();
            // The very next request must be the client's ping, not an `Op::Repaint`.
            let next = read_raw_frame(&mut stream, &mut dec).unwrap();
            let next_val: serde_json::Value = serde_json::from_slice(&next.payload).unwrap();
            assert_eq!(next_val["op"], "ping", "unexpected request {next_val}");
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": next_val["req"], "ok": true}),
                ))
                .unwrap();
            let _ = read_raw_frame(&mut stream, &mut dec);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe_with(&subscribe_cells("t1", Role::Attach))
            .unwrap();
        assert_eq!(sub.handle, 7);
        let recv = || {
            client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
        };
        let Event::Cells { handle, payload } = recv() else {
            panic!("expected Event::Cells first");
        };
        assert_eq!(handle, 7);
        assert_eq!(payload, wire_full_payload(&full));
        assert_eq!(crate::cells::decode_cells(&payload).unwrap(), full);
        assert_eq!(
            recv(),
            Event::Lagged {
                handle: 7,
                dropped: 4096,
                seq: 8192
            }
        );
        assert_eq!(recv(), Event::Bell { handle: 7 });
        client.ping().unwrap();
        drop(client);
        server.join().unwrap();
    }

    fn wire_full_payload(frame: &crate::cells::CellsFrame) -> Vec<u8> {
        crate::cells::encode_cells_payload(frame).unwrap()
    }

    #[test]
    fn reconnect_to_a_daemon_without_cells_downgrades_the_handle_to_raw_for_good() {
        let scratch = ScratchDir::new("cellsdown");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();
        let (repaint_tx, repaint_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(ty::WELCOME, 0, &cells_welcome("i", 1)))
                .unwrap();
            let sub = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let sub_val: serde_json::Value = serde_json::from_slice(&sub.payload).unwrap();
            assert_eq!(sub_val["mode"], "cells");
            reply_subscribe(&mut s1, &sub_val, 3);
            drop_s1_rx.recv().unwrap();
            drop(s1);

            // A pre-1.11 daemon: no "cells" feature.
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let mut old = mock_welcome("i", 2, 16 << 20);
            old.proto = [1, 10];
            s2.write_all(&frame::encode_json(ty::WELCOME, 0, &old))
                .unwrap();
            let resub = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let resub_val: serde_json::Value = serde_json::from_slice(&resub.payload).unwrap();
            assert_eq!(resub_val["op"], "subscribe");
            assert_eq!(
                resub_val["mode"], "raw",
                "downgraded resubscribe: {resub_val}"
            );
            assert!(resub_val.get("history_rows").is_none(), "{resub_val}");
            reply_subscribe(&mut s2, &resub_val, 3);
            // Raw lag on the downgraded handle: the legacy auto-repaint is back.
            let lagged = serde_json::json!({"ev": "lagged", "dropped": 1, "seq": 2});
            s2.write_all(&frame::encode_json(ty::EVENT, 3, &lagged))
                .unwrap();
            let repaint = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let repaint_val: serde_json::Value = serde_json::from_slice(&repaint.payload).unwrap();
            assert_eq!(repaint_val["op"], "repaint");
            assert_eq!(repaint_val["handle"], 3);
            repaint_tx.send(()).unwrap();
            let _ = read_raw_frame(&mut s2, &mut dec2);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let sub = client
            .subscribe_with(&subscribe_cells("t1", Role::Attach))
            .unwrap();
        assert_eq!(sub.handle, 3);
        drop_s1_tx.send(()).unwrap();
        let mut saw_lagged = false;
        while !saw_lagged {
            match client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
            {
                Event::Lagged { handle: 3, .. } => saw_lagged = true,
                Event::Reconnecting { .. } | Event::Reconnected { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        {
            let table = client.shared.subs.lock().unwrap();
            assert_eq!(table.by_handle.get(&3).map(|t| t.mode), Some(Mode::Raw));
        }
        repaint_rx.recv_timeout(Duration::from_secs(3)).unwrap();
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

    /// A daemon that stopped reading leaves a writer blocked in `write_all` holding the writer
    /// mutex; `is_writable` (what a UI thread asks before queueing a kill) must still answer.
    #[test]
    fn is_writable_never_waits_on_a_writer_stalled_by_a_daemon_that_stopped_reading() {
        let scratch = ScratchDir::new("stalled");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::WELCOME,
                    0,
                    &mock_welcome("inst-1", 1, 1084),
                ))
                .unwrap();
            // Stops reading until the test is done, then hangs up.
            let _ = release_rx.recv();
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let (locked_tx, locked_rx) = mpsc::channel();
        let stalled = {
            let shared = Arc::clone(&client.shared);
            thread::spawn(move || {
                let mut guard = shared.writer.lock().unwrap();
                locked_tx.send(()).unwrap();
                // Far past any socket buffer: blocks until the daemon hangs up.
                let _ = guard.as_mut().unwrap().write_all(&vec![0u8; 64 << 20]);
            })
        };
        locked_rx.recv().unwrap();
        // Before the fix this waited on the writer mutex until the daemon hung up.
        assert!(client.is_writable());

        release_tx.send(()).unwrap();
        server.join().unwrap();
        stalled.join().unwrap();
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
            drop_s1_rx.recv().unwrap();
            drop(s1);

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

            let next = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let next_val: serde_json::Value = serde_json::from_slice(&next.payload).unwrap();
            assert_eq!(next_val["op"], "ping");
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
        assert!(matches!(ev0, Event::Reconnecting { planned: false, .. }));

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
            let until = Instant::now() + Duration::from_millis(250);
            let mut reconnects = 0;
            let mut held = Vec::new();
            while Instant::now() < until {
                match listener.accept() {
                    Ok((conn, _)) => {
                        reconnects += 1;
                        held.push(conn);
                    }
                    Err(_) => thread::yield_now(),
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
        let ended = client
            .events()
            .recv_timeout(Duration::from_millis(500))
            .unwrap();
        assert_eq!(
            ended,
            Event::Disconnected {
                restart: false,
                code: Some(code::EXITING.to_owned()),
                message: LEAVING.to_owned(),
            }
        );
        let err = client.list().expect_err("no daemon to ask");
        assert!(err.is_code(code::EXITING), "got {err:?}");
        let (hello, reconnects) = server.join().unwrap();
        assert_eq!(reconnects, 0);
        assert_eq!(hello["proto"], serde_json::json!(PROTO));
    }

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
        let (after, reconnects) = follower_closed_after_a_document("exitdoc", true, None);
        assert_eq!(
            after,
            vec![Event::Disconnected {
                restart: false,
                code: Some(code::EXITING.to_owned()),
                message: NAMESPACE_LEFT.to_owned(),
            }]
        );
        assert_eq!(reconnects, 0);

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
        assert_eq!(namespace_left(Some("two words")), NAMESPACE_LEFT);
        assert_eq!(namespace_left(Some("")), NAMESPACE_LEFT);

        let (after, reconnects) = follower_closed_after_a_document("crashdoc", false, None);
        assert!(
            after.len() == 1 && matches!(after[0], Event::Reconnecting { planned: false, .. }),
            "expected immediate Event::Reconnecting, got {after:?}"
        );
        assert_eq!(reconnects, 1);
    }

    #[test]
    fn any_1_x_welcome_is_accepted_and_another_major_is_not() {
        for (tag, proto, accepted) in [
            ("w15", [1, 5], true),
            ("w110", [1, 10], true),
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
        {
            let scratch = ScratchDir::new("bfrec");
            let listener = UnixListener::bind(scratch.socket()).unwrap();
            let (done_tx, done_rx) = mpsc::channel();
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
                let _ = read_raw_frame(&mut s1, &mut dec);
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
                let _ = done_rx.recv_timeout(Duration::from_secs(2));
            });

            let client =
                Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
            let _ = client.ping();

            let ev1 = client
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert!(matches!(
                &ev1,
                Event::Reconnecting {
                    planned: true,
                    code: Some(c),
                    ..
                } if c == code::RESTART
            ));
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
            assert!(client.list().unwrap_err().is_code(code::BRAIN_FAILED));
            let _ = done_tx.send(());
            drop(client);
            server.join().unwrap();
        }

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
            assert!(matches!(
                &ev2,
                Event::Disconnected {
                    restart: false,
                    code: Some(c),
                    ..
                } if c == code::NAMESPACE_RESET
            ));
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn redial_aborts_blocked_holder_dial_and_reconnects_fresh() {
        let scratch = ScratchDir::new("redial-hung");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (drop_s1_tx, drop_s1_rx) = mpsc::channel();
        let (hung_tx, hung_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-redial", 1, 0),
            ))
            .unwrap();
            // Hold `s1` open until the client finishes asserting `!redial()` while connected.
            if drop_s1_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                return;
            }
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let _ = hung_tx.send(());

            let (mut s3, _) = listener.accept().unwrap();
            let mut dec3 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
            s3.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-redial", 2, 0),
            ))
            .unwrap();
            let _ = read_raw_frame(&mut s3, &mut dec3);
            drop(s2);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        assert!(!client.handle().redial());
        drop_s1_tx.send(()).unwrap();

        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(ev1, Event::Reconnecting { .. }));
        hung_rx.recv_timeout(Duration::from_secs(5)).unwrap();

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
        assert!(matches!(decision, Err(DialOutcome::Redial)));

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
    fn bus_stream_dial_handshake_and_error_codes_preserve_raw_termd_framing() {
        let scratch = ScratchDir::new("busdial");
        let sock_path = scratch.0.join("stream.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            // Connection 1: `{"ok":false,"code":"timeout","message":"dial timed out"}\n`
            let (mut s1, _) = listener.accept().unwrap();
            let line1 = read_json_line_exact(&mut s1).unwrap();
            let req1: serde_json::Value = serde_json::from_slice(&line1).unwrap();
            assert_eq!(req1["op"], "dial");
            assert_eq!(req1["host"], "peer-a");
            assert_eq!(req1["service"], "termd/agents");
            s1.write_all(b"{\"ok\":false,\"code\":\"timeout\",\"message\":\"dial timed out\"}\n")
                .unwrap();
            drop(s1);

            // Connection 2: `{"ok":true}\n` immediately followed by raw WELCOME + EVENT state in
            // ONE single `write_all` BEFORE reading HELLO so any `BufReader` over-read would
            // consume WELCOME bytes and fail the test!
            let (mut s2, _) = listener.accept().unwrap();
            let line2 = read_json_line_exact(&mut s2).unwrap();
            let req2: serde_json::Value = serde_json::from_slice(&line2).unwrap();
            assert_eq!(req2["service"], "termd/agents");

            let mut combined_reply = b"{\"ok\":true}\n".to_vec();
            combined_reply.extend_from_slice(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-remote", 3, 16 << 20),
            ));
            let state_ev = WireEvent::State(Box::new(StateEvent {
                ver: 7,
                generation: 3,
                created_at: 4242,
                cols: 100,
                rows: 32,
                modes: Modes::default(),
                title: "agent-a".into(),
                pwd: "/work".into(),
                owner: None,
                last_writer: None,
                you: StateYou {
                    conn: 1,
                    role: Role::Attach,
                    transient: false,
                    lease: None,
                    viewport: None,
                    suspended: false,
                },
                reason: Some(StateReason::Take),
            }));
            combined_reply.extend_from_slice(&frame::encode_json(ty::EVENT, 9, &state_ev));
            s2.write_all(&combined_reply).unwrap();

            let mut dec = FrameDecoder::default();
            let hello = read_raw_frame(&mut s2, &mut dec).unwrap();
            assert_eq!(hello.ty, ty::HELLO);

            // Expect `Op::Suspend { all: Some(true), suspended: true }`.
            let susp = read_raw_frame(&mut s2, &mut dec).unwrap();
            let sv: serde_json::Value = serde_json::from_slice(&susp.payload).unwrap();
            assert_eq!(sv["op"], "suspend");
            assert_eq!(sv["all"], true);
            assert_eq!(sv["suspended"], true);
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": sv["req"], "ok": true}),
            ))
            .unwrap();
            let _ = read_raw_frame(&mut s2, &mut dec);
        });

        let target = Target::bus_stream(&sock_path, "peer-a", "agents");
        let err = Termd::connect(&target, "wall", Box::new(|| {}))
            .err()
            .expect("first dial returns timeout");
        assert!(
            matches!(err, Error::BusDial(ref d) if d.code == code::TIMEOUT),
            "got {err:?}"
        );
        assert!(err.is_code(code::TIMEOUT));

        let client = Termd::connect(&target, "wall", Box::new(|| {})).expect("second dial ok");
        assert_eq!(client.welcome().instance.as_deref(), Some("inst-remote"));
        let ev = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            ev,
            Event::State { handle: 9, ref state }
                if state.ver == 7
                    && state.created_at == 4242
                    && state.cols == 100
                    && state.rows == 32
                    && state.reason == Some(StateReason::Take)
        ));

        client
            .suspend(&Suspend {
                handle: None,
                all: Some(true),
                suspended: true,
            })
            .unwrap();
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn pipelined_subscribe_batch_and_reconnect_write_all_24_requests_before_first_reply() {
        const N: usize = 24;
        let scratch = ScratchDir::new("pipe24");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();

        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-pipe", 1, 16 << 20),
            ))
            .unwrap();

            // Read ALL N subscribes BEFORE replying to ANY of them — proves true pipelining (a
            // serialized client would deadlock waiting for reply #1!).
            let mut reqs1 = Vec::with_capacity(N);
            for _ in 0..N {
                let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(v["op"], "subscribe");
                reqs1.push((
                    v["req"].as_u64().unwrap(),
                    v["id"].as_str().unwrap().to_owned(),
                ));
            }
            for (idx, (req, _id)) in reqs1.iter().enumerate() {
                let h = (idx + 1) as u32;
                s1.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": req,
                        "ok": true,
                        "handle": h,
                        "role": "attach",
                        "seq": 1,
                        "cols": 80,
                        "rows": 24,
                        "created_at": 1000 + idx as u64
                    }),
                ))
                .unwrap();
            }

            drop_s1_rx.recv().unwrap();
            // Trigger planned restart.
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "upgrade"),
            ))
            .unwrap();
            drop(s1);

            // Reconnect generation 2: again read ALL N subscribes BEFORE writing ANY reply!
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-pipe", 2, 16 << 20),
            ))
            .unwrap();

            let mut reqs2 = Vec::with_capacity(N);
            for _ in 0..N {
                let f = read_raw_frame(&mut s2, &mut dec2).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(v["op"], "subscribe");
                assert_eq!(
                    v["role"], "attach",
                    "state_events handle re-subscribes Attach"
                );
                assert_eq!(v["state_events"], true);
                assert!(v["last_created_at"].as_u64().is_some());
                reqs2.push((
                    v["req"].as_u64().unwrap(),
                    v["id"].as_str().unwrap().to_owned(),
                ));
            }
            for (idx, (req, id)) in reqs2.iter().enumerate() {
                if id == "t23" {
                    // Simulate offline exit carrying exact 1.10 `WireError.ended`.
                    let ended_err = WireError::no_terminal_ended(
                        "terminal exited offline",
                        EndedInfo {
                            at_ms: 999_000,
                            exit: Some(ExitStatus {
                                code: Some(0),
                                signal: None,
                            }),
                        },
                    );
                    s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": req, "ok": false, "error": ended_err}),
                    ))
                    .unwrap();
                } else {
                    let h = (idx + 1) as u32;
                    s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req,
                            "ok": true,
                            "handle": h,
                            "role": "attach",
                            "seq": 2,
                            "cols": 80,
                            "rows": 24,
                            "created_at": 1000 + idx as u64
                        }),
                    ))
                    .unwrap();
                }
            }
            let _ = read_raw_frame(&mut s2, &mut dec2);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let reqs: Vec<Subscribe> = (0..N)
            .map(|i| Subscribe {
                state_events: Some(true),
                ..subscribe_raw(format!("t{i}"), Role::Own)
            })
            .collect();
        let replies = client.subscribe_batch(&reqs).unwrap();
        assert_eq!(replies.len(), N);
        for (i, r) in replies.into_iter().enumerate() {
            let sub = r.expect("subscribe ok");
            assert_eq!(sub.handle, (i + 1) as u32);
            assert_eq!(sub.created_at, Some(1000 + i as u64));
        }

        drop_s1_tx.send(()).unwrap();
        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(ev1, Event::Reconnecting { planned: true, .. }));
        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(
            ev2,
            Event::Reconnected {
                restart: true,
                generation: Some(2),
                ..
            }
        ));
        let ev3 = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(
            ev3,
            Event::Closed {
                handle: 24,
                ended: Some(EndedInfo {
                    at_ms: 999_000,
                    exit: Some(ExitStatus {
                        code: Some(0),
                        signal: None,
                    }),
                }),
            }
        ));

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn reconnect_while_conn_suspended_pipelines_suspend_all_before_subscribes_and_preserves_handle_flags(
    ) {
        let scratch = ScratchDir::new("susp-ortho");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (restart1_tx, restart1_rx) = mpsc::channel::<()>();
        let (restart2_tx, restart2_rx) = mpsc::channel::<()>();

        let server = thread::spawn(move || {
            // Generation 1: subscribe t1 (visible) and t2 (handle-suspended), receive all:true,
            // send EVENT state with effective you.suspended=true for t1, then ERROR restart.
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-ortho", 1, 0),
            ))
            .unwrap();

            for idx in 1..=2u32 {
                let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                assert_eq!(v["op"], "subscribe");
                if idx == 1 {
                    assert!(v.get("suspended").is_none());
                } else {
                    assert_eq!(v["suspended"], true);
                }
                s1.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": req, "ok": true, "handle": idx, "role": "attach",
                        "seq": 1, "cols": 80, "rows": 24, "created_at": 100 + u64::from(idx)
                    }),
                ))
                .unwrap();
            }

            // Receive Op::Suspend { all: true, suspended: true }.
            let sf = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let sv: serde_json::Value = serde_json::from_slice(&sf.payload).unwrap();
            assert_eq!(sv["op"], "suspend");
            assert_eq!(sv["all"], true);
            assert_eq!(sv["suspended"], true);
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": sv["req"], "ok": true}),
            ))
            .unwrap();

            // Send an EVENT state with effective `you.suspended = true` on handle 1; client MUST
            // NOT copy that effective OR into handle 1's per-handle `handle_suspended` flag!
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                1,
                &serde_json::json!({
                    "ev": "state", "ver": 2, "generation": 1, "created_at": 101,
                    "cols": 80, "rows": 24,
                    "modes": {
                        "alt": false, "mouse": false, "mouse_sgr": false,
                        "bracketed_paste": false, "app_cursor": false, "focus": false
                    },
                    "title": "", "pwd": "", "owner": null, "last_writer": null,
                    "you": { "conn": 10, "role": "attach", "transient": false, "suspended": true }
                }),
            ))
            .unwrap();

            restart1_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "upgrade"),
            ))
            .unwrap();
            drop(s1);

            // Generation 2: reconnect burst MUST send `suspend { all: true, suspended: true }`
            // FIRST, then `t1` with `suspended` unset (visible), then `t2` with `suspended: true`!
            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-ortho", 2, 0),
            ))
            .unwrap();

            let mut burst = Vec::new();
            for _ in 0..3 {
                let f = read_raw_frame(&mut s2, &mut dec2).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                burst.push(v);
            }
            assert_eq!(
                burst[0]["op"], "suspend",
                "first request in conn-suspended reconnect burst must be Op::Suspend(all=true)"
            );
            assert_eq!(burst[0]["all"], true);
            assert_eq!(burst[0]["suspended"], true);
            assert!(burst[0].get("handle").is_none());

            let sub1 = burst.iter().find(|v| v["id"] == "t1").unwrap();
            let sub2 = burst.iter().find(|v| v["id"] == "t2").unwrap();
            assert!(
                sub1.get("suspended").is_none() || sub1["suspended"] == false,
                "visible handle t1 must NOT be resubscribed with handle_suspended=true: {sub1}"
            );
            assert_eq!(
                sub2["suspended"], true,
                "individually hidden handle t2 must keep handle_suspended=true: {sub2}"
            );

            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": burst[0]["req"], "ok": true}),
            ))
            .unwrap();
            for (h, sub) in [(1u32, sub1), (2u32, sub2)] {
                s2.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": sub["req"], "ok": true, "handle": h, "role": "attach",
                        "seq": 2, "cols": 80, "rows": 24, "created_at": 100 + u64::from(h)
                    }),
                ))
                .unwrap();
            }

            // Now receive `suspend { all: true, suspended: false }` -> MUST clear conn_suspended
            // ONLY and MUST NOT clear t2's per-handle `handle_suspended`!
            let uf = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let uv: serde_json::Value = serde_json::from_slice(&uf.payload).unwrap();
            assert_eq!(uv["op"], "suspend");
            assert_eq!(uv["all"], true);
            assert_eq!(uv["suspended"], false);
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": uv["req"], "ok": true}),
            ))
            .unwrap();

            restart2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            s2.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "upgrade2"),
            ))
            .unwrap();
            drop(s2);

            // Generation 3: conn_suspended is now false (no suspend frame in burst), t1 stays
            // unsuspended, and t2 STILL carries per-handle `suspended: true`!
            let (mut s3, _) = listener.accept().unwrap();
            let mut dec3 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
            s3.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-ortho", 3, 0),
            ))
            .unwrap();
            let mut burst3 = Vec::new();
            for _ in 0..2 {
                let f = read_raw_frame(&mut s3, &mut dec3).unwrap();
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                burst3.push(v);
            }
            assert!(
                burst3.iter().all(|v| v["op"] == "subscribe"),
                "no conn_suspended frame expected after all=false: {burst3:?}"
            );
            let s3_t1 = burst3.iter().find(|v| v["id"] == "t1").unwrap();
            let s3_t2 = burst3.iter().find(|v| v["id"] == "t2").unwrap();
            assert!(s3_t1.get("suspended").is_none() || s3_t1["suspended"] == false);
            assert_eq!(
                s3_t2["suspended"], true,
                "all=false must NOT wipe t2's orthogonal per-handle suspended flag: {s3_t2}"
            );
            for (h, sub) in [(1u32, s3_t1), (2u32, s3_t2)] {
                s3.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": sub["req"], "ok": true, "handle": h, "role": "attach",
                        "seq": 3, "cols": 80, "rows": 24, "created_at": 100 + u64::from(h)
                    }),
                ))
                .unwrap();
            }
            let _ = read_raw_frame(&mut s3, &mut dec3);
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let s1 = client
            .subscribe_with(&Subscribe {
                state_events: Some(true),
                ..subscribe_raw("t1", Role::Attach)
            })
            .unwrap();
        assert_eq!(s1.handle, 1);
        let s2 = client
            .subscribe_with(&Subscribe {
                state_events: Some(true),
                suspended: Some(true),
                ..subscribe_raw("t2", Role::Attach)
            })
            .unwrap();
        assert_eq!(s2.handle, 2);

        client
            .suspend(&Suspend {
                handle: None,
                all: Some(true),
                suspended: true,
            })
            .unwrap();
        // Wait for the effective-suspended `EVENT state` on handle 1 before restarting.
        let ev = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(ev, Event::State { handle: 1, .. }));

        restart1_tx.send(()).unwrap();
        loop {
            if let Event::Reconnected {
                generation: Some(2),
                ..
            } = client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
            {
                break;
            }
        }

        client
            .suspend(&Suspend {
                handle: None,
                all: Some(true),
                suspended: false,
            })
            .unwrap();
        restart2_tx.send(()).unwrap();
        loop {
            if let Event::Reconnected {
                generation: Some(3),
                ..
            } = client
                .events()
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
            {
                break;
            }
        }

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn terminals_follow_delivers_snapshot_push_events_and_restores_across_reconnect() {
        let scratch = ScratchDir::new("tfollow");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let wake_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_count = Arc::clone(&wake_hits);

        let term_json = |id: &str, handle: u32| {
            serde_json::json!({
                "id": id,
                "handle": handle,
                "pid": 1000 + handle,
                "argv": ["/bin/sh"],
                "cwd": "/tmp",
                "cols": 80,
                "rows": 24,
                "title": id,
                "alt": false,
                "seq": 0,
                "created_at": 1700000000000u64 + u64::from(handle),
                "subscribers": { "own": 0, "attach": 0, "watch": 0 }
            })
        };

        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec1 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-tf", 1, 0),
            ))
            .unwrap();

            // 1. Op::TerminalsFollow -> initial snapshot with t1, then push Created/Exited/Closed/Lagged.
            let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(v["op"], "terminals_follow");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": v["req"],
                    "ok": true,
                    "terminals": [term_json("t1", 1)]
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({
                    "ev": "terminal",
                    "change": "created",
                    "id": "t2",
                    "handle": 2,
                    "pid": 1002,
                    "argv": ["/bin/sh"],
                    "cwd": "/tmp",
                    "cols": 80,
                    "rows": 24,
                    "title": "t2",
                    "alt": false,
                    "seq": 0,
                    "created_at": 1700000000002u64,
                    "subscribers": { "own": 1, "attach": 0, "watch": 0 }
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({
                    "ev": "terminal",
                    "change": "exited",
                    "id": "t2",
                    "handle": 2,
                    "code": 0,
                    "seq": 42
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({
                    "ev": "terminal",
                    "change": "closed",
                    "id": "t2",
                    "handle": 2
                }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({ "ev": "terminals_lagged" }),
            ))
            .unwrap();

            // 2. Trigger a planned restart -> client must pipeline Op::TerminalsFollow on gen 2.
            let ping = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let pv: serde_json::Value = serde_json::from_slice(&ping.payload).unwrap();
            assert_eq!(pv["op"], "ping");
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({ "req": pv["req"], "ok": true }),
            ))
            .unwrap();
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "brain upgrade"),
            ))
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-tf", 2, 0),
            ))
            .unwrap();
            let rf = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let rv: serde_json::Value = serde_json::from_slice(&rf.payload).unwrap();
            assert_eq!(rv["op"], "terminals_follow");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": rv["req"],
                    "ok": true,
                    "terminals": [term_json("t1", 1), term_json("t3", 3)]
                }),
            ))
            .unwrap();
            s2.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({
                    "ev": "namespace",
                    "exiting": true,
                    "exit_reason": "stop"
                }),
            ))
            .unwrap();

            // 3. Handle explicit terminals_unfollow before EOF.
            let uf = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let uv: serde_json::Value = serde_json::from_slice(&uf.payload).unwrap();
            assert_eq!(uv["op"], "terminals_unfollow");
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({ "req": uv["req"], "ok": true }),
            ))
            .unwrap();
            drop(s2);
        });

        let client = Termd::connect(
            &Target::socket(scratch.socket()),
            "ut",
            Box::new(move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .unwrap();

        let follow = client.terminals_follow().unwrap();
        assert_eq!(follow.initial().len(), 1);
        assert_eq!(follow.initial()[0].id, "t1");

        match follow.recv_timeout(Duration::from_secs(3)).unwrap() {
            TerminalsFollowEvent::Created(info) => assert_eq!(info.id, "t2"),
            other => panic!("expected Created(t2), got {other:?}"),
        }
        assert_eq!(
            follow.recv_timeout(Duration::from_secs(3)).unwrap(),
            TerminalsFollowEvent::Exited {
                id: "t2".into(),
                handle: 2,
                code: Some(0),
                signal: None,
                seq: 42,
            }
        );
        assert_eq!(
            follow.recv_timeout(Duration::from_secs(3)).unwrap(),
            TerminalsFollowEvent::Closed {
                id: "t2".into(),
                handle: 2,
            }
        );
        assert_eq!(
            follow.recv_timeout(Duration::from_secs(3)).unwrap(),
            TerminalsFollowEvent::Lagged
        );
        // The reader wakes after each send; the ping reply follows the lagged frame on the wire,
        // so once it is back every one of those four wakes has run.
        client.ping().unwrap();
        assert!(wake_hits.load(Ordering::Relaxed) >= 4);
        match follow.recv_timeout(Duration::from_secs(3)).unwrap() {
            TerminalsFollowEvent::Snapshot(list) => {
                let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
                assert_eq!(ids, vec!["t1", "t3"]);
            }
            other => panic!("expected reconnect Snapshot, got {other:?}"),
        }
        assert_eq!(
            follow.recv_timeout(Duration::from_secs(3)).unwrap(),
            TerminalsFollowEvent::NamespaceExiting {
                exit_reason: Some("stop".into()),
            }
        );
        follow.unfollow().unwrap();
        drop(client);
        server.join().unwrap();
    }

    /// Mock daemon handshake: reads `HELLO`, sends `WELCOME` built from `welcome`.
    fn mock_accept(listener: &UnixListener, welcome: &Welcome) -> (UnixStream, FrameDecoder) {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s, &mut dec).unwrap();
        s.write_all(&frame::encode_json(ty::WELCOME, 0, welcome))
            .unwrap();
        (s, dec)
    }

    fn read_request(s: &mut UnixStream, dec: &mut FrameDecoder) -> serde_json::Value {
        let f = read_raw_frame(s, dec).expect("request frame");
        serde_json::from_slice(&f.payload).unwrap()
    }

    fn reply_ok(s: &mut UnixStream, req: &serde_json::Value, extra: serde_json::Value) {
        let mut body = serde_json::json!({ "req": req["req"], "ok": true });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            body.extend(extra.clone());
        }
        s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
            .unwrap();
    }

    /// A stop the daemon refuses leaves the connection writable, so later kills still go out.
    #[test]
    fn a_refused_stop_leaves_the_connection_writable() {
        let scratch = ScratchDir::new("stopno");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s, mut dec) = mock_accept(&listener, &mock_welcome("inst-s", 1, 0));
            let req = read_request(&mut s, &mut dec);
            assert_eq!(req["op"], "stop");
            let no = serde_json::json!({"req": req["req"], "ok": false, "error": {"code": "busy", "message": "no"}});
            s.write_all(&frame::encode_json(ty::REPLY, 0, &no)).unwrap();
            let kill = read_request(&mut s, &mut dec);
            assert_eq!(kill["op"], "kill");
            reply_ok(&mut s, &kill, serde_json::json!({}));
        });
        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        assert!(client.stop().is_err());
        assert!(
            client.is_writable(),
            "a refused stop must not close the connection"
        );
        client.kill("t1").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_dropped_terminals_follower_unfollows_on_the_next_event() {
        let scratch = ScratchDir::new("tfdrop");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s, mut dec) = mock_accept(&listener, &mock_welcome("inst-d", 1, 0));
            let req = read_request(&mut s, &mut dec);
            assert_eq!(req["op"], "terminals_follow");
            reply_ok(&mut s, &req, serde_json::json!({ "terminals": [] }));
            dropped_rx.recv().unwrap();
            // A follow event for nobody, then a bell the test waits on: once the bell is out,
            // the reader has handled the follow event before it.
            s.write_all(&frame::encode_json(
                ty::EVENT,
                0,
                &serde_json::json!({ "ev": "terminal", "change": "closed", "id": "t9", "handle": 9 }),
            ))
            .unwrap();
            s.write_all(&frame::encode_json(
                ty::EVENT,
                9,
                &serde_json::json!({ "ev": "bell" }),
            ))
            .unwrap();
            let next = read_request(&mut s, &mut dec);
            assert_eq!(next["op"], "terminals_unfollow", "got {next}");
            let ping = read_request(&mut s, &mut dec);
            assert_eq!(ping["op"], "ping");
            reply_ok(&mut s, &ping, serde_json::json!({}));
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        drop(client.terminals_follow().unwrap());
        dropped_tx.send(()).unwrap();
        assert!(matches!(
            client.events().recv().unwrap(),
            Event::Bell { handle: 9 }
        ));
        client.ping().unwrap();
        assert!(!client.handle.shared.subs.lock().unwrap().terminals_follow);
        server.join().unwrap();
    }

    #[test]
    fn reconnecting_to_a_daemon_without_terminals_follow_ends_the_follower() {
        let scratch = ScratchDir::new("tfgone");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s1, mut dec1) = mock_accept(&listener, &mock_welcome("inst-g", 1, 0));
            let req = read_request(&mut s1, &mut dec1);
            assert_eq!(req["op"], "terminals_follow");
            reply_ok(&mut s1, &req, serde_json::json!({ "terminals": [] }));
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "brain upgrade"),
            ))
            .unwrap();
            drop(s1);
            let mut old = mock_welcome("inst-g", 2, 0);
            old.features.retain(|f| f != "terminals_follow");
            let (_s2, _dec2) = mock_accept(&listener, &old);
            release_rx.recv().unwrap();
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let follow = client.terminals_follow().unwrap();
        loop {
            match client.events().recv().unwrap() {
                Event::Reconnected { .. } => break,
                Event::Reconnecting { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(follow.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        release_tx.send(()).unwrap();
        drop(client);
        server.join().unwrap();
    }
}
