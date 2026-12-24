//! Public client types, option builders, errors, events, and `terminals_follow` handle.

use super::TermdHandle;
use crate::code;
use crate::msg::{
    EndedInfo, Mode, OwnerInfo, Role, StateEvent, Subscribe, TermInfo, Welcome, WireError,
    WriterInfo,
};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

/// Default timeout for a single request/reply round trip.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Extension helper on [`Welcome`] for feature checks.
pub trait WelcomeExt {
    /// Reports whether `WELCOME.features` advertises `feature`.
    fn has_feature(&self, feature: &str) -> bool;

    /// Whether this daemon streams screens (`Mode::Cells`) the way this client reads them:
    /// feature `cells` at protocol 1.15 or newer (leading-edge `pace_hz` token bucket + IO
    /// sliding-window [`TermdHandle::frame_ack`]). Subscribing or reconnecting a cells handle
    /// against an older daemon is an error.
    fn paces_cells(&self) -> bool;
}

impl WelcomeExt for Welcome {
    fn has_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }

    fn paces_cells(&self) -> bool {
        self.has_feature("cells")
            && (self.proto[0] > 1 || (self.proto[0] == 1 && self.proto[1] >= 15))
    }
}

/// Constructs a `Mode::Raw` [`Subscribe`] request with all 1.9/1.10/1.15 optional fields unset.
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
        pace_hz: None,
    }
}

/// Constructs a protocol 1.15 `Mode::Cells` [`Subscribe`] request (features `cells`, `pace`):
/// the daemon pushes binary `CELLS` frames ([`Event::Cells`]) paced at `pace_hz` (`1..=1000`,
/// daemon default `60` when `None`) over an IO sliding window replenished via
/// [`TermdHandle::frame_ack`].
///
/// `history_rows` stays unset (the daemon ignores it for `cells`; scrollback is pulled with
/// `Op::View`) and `flow` keeps the daemon's role-based default.
pub fn subscribe_cells(id: impl Into<String>, role: Role, pace_hz: Option<u16>) -> Subscribe {
    Subscribe {
        mode: Mode::Cells,
        pace_hz,
        ..subscribe_raw(id, role)
    }
}

/// Extension constructors on [`Subscribe`] for raw- and cells-mode subscriptions.
pub trait SubscribeExt {
    /// Builds a `Mode::Raw` [`Subscribe`] request with all optional fields unset.
    fn raw(id: impl Into<String>, role: Role) -> Subscribe;
    /// Builds a `Mode::Cells` [`Subscribe`] request with optional `pace_hz`.
    fn cells(id: impl Into<String>, role: Role, pace_hz: Option<u16>) -> Subscribe;
}

impl SubscribeExt for Subscribe {
    fn raw(id: impl Into<String>, role: Role) -> Subscribe {
        subscribe_raw(id, role)
    }

    fn cells(id: impl Into<String>, role: Role, pace_hz: Option<u16>) -> Subscribe {
        subscribe_cells(id, role, pace_hz)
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
    /// (1.12, feature `clipboard`) Write-only clipboard update from the program (e.g. OSC 52)
    /// delivered on `mode: "cells"` subscriptions (`text` is `""` for an explicit clear).
    Clipboard {
        handle: u32,
        selection: String,
        text: String,
    },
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
    /// (1.13) A terminal's label was set, changed, or cleared (`""`).
    Labeled {
        id: String,
        handle: u32,
        label: String,
    },
    /// This follower fell behind the daemon's queue bound; call `terminals_follow` again to resync.
    Lagged,
    /// The followed namespace is leaving on purpose (`exit_reason`: `stop`, `sigterm`, `idle`, ...).
    NamespaceExiting { exit_reason: Option<String> },
}

/// Active `terminals_follow` subscription on a [`Termd`](crate::Termd) / [`TermdHandle`]
/// connection.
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
    pub(super) fn new(
        initial: Vec<TermInfo>,
        rx: mpsc::Receiver<TerminalsFollowEvent>,
        handle: TermdHandle,
    ) -> Self {
        Self {
            initial,
            rx,
            handle,
        }
    }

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
