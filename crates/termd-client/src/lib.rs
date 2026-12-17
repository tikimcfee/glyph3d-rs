//! Non-blocking client for `g3d-termd` wire protocol 1.12.
//!
//! Protocol 1.11 adds `subscribe.mode = "cells"` (feature `cells`): the daemon pushes binary
//! `CELLS` (`0x86`) frames, surfaced undecoded as [`Event::Cells`] and decoded by callers with
//! [`cells::decode_cells`] off the reader thread. Protocol 1.12 adds write-only `EVENT clipboard`
//! (feature `clipboard`), surfaced as [`Event::Clipboard`].
//!
//! All wire types and framing come directly from `g3d-wire` (`g3d-termd`); this crate owns only
//! transport (`Target::{Namespace, NamespaceIn, Socket, BusStream}`), the framing reader thread,
//! pipelined reconnect/resubscribe, and per-caller blocking RPCs.

mod client;
pub mod paths;

pub use g3d_wire::cells;
pub use g3d_wire::frame;
pub use g3d_wire::msg;

/// Wire error codes from `g3d-wire` plus client-side disconnect/bus-dial codes.
pub mod code {
    pub use g3d_wire::msg::code::*;

    /// Transport/link unavailable (e.g. remote host offline or bus stopped).
    pub const UNAVAILABLE: &str = "unavailable";
    /// Remote host refused the stream or request.
    pub const REFUSED: &str = "refused";
    /// Reconnect landed on a different `g3d-termd` namespace instance (prior terminals gone).
    pub const NAMESPACE_RESET: &str = "namespace_reset";
    /// Nothing listens on the `g3d-termd` socket any more (holder exited).
    pub const HOLDER_LOST: &str = "holder_lost";
    /// Bus `stream.sock` dial timed out (manual retry only, never auto-redial).
    pub const TIMEOUT: &str = "timeout";
    /// Local bus is down (`stream.sock` `dial` code `"bus_down"`).
    pub const BUS_DOWN: &str = "bus_down";
    /// Remote host is offline (`stream.sock` `dial` code `"host_offline"`).
    pub const HOST_OFFLINE: &str = "host_offline";
    /// Remote host has not published `serves/stream` yet (`stream.sock` `dial` code `"not_ready"`).
    pub const NOT_READY: &str = "not_ready";
    /// Target host is not linked on the bus (`stream.sock` `dial` code `"no_host"`).
    pub const NO_HOST: &str = "no_host";
    /// Target service was not found on the remote host (`stream.sock` `dial` code `"not_found"`).
    pub const NOT_FOUND: &str = "not_found";
}

pub use client::{
    namespace_left, subscribe_cells, subscribe_raw, BusDialError, ConnectOptions, Error, Event,
    SubscribeExt, TakeOptions, Termd, TermdHandle, TerminalsFollow, TerminalsFollowEvent, View,
    WelcomeExt, DEFAULT_REQUEST_TIMEOUT, NAMESPACE_LEFT,
};
pub use g3d_wire::msg::{
    exit_reason, Capture, CaptureFormat, CaptureGridReply, CaptureReply, Colors, Create,
    CreateReply, EndedInfo, EnvQuery, EnvReply, EnvSource, EnvVar, ExitStatus, Flow, GridAttr,
    GridColor, GridCursor, GridRow, GridRun, HandleOnly, Hello, HolderInfo, IfExists, Key,
    KeyAction, Kill, ListReply, Mode, Modes, Mouse, MouseAction, MouseButton, MouseFormat,
    MouseTracking, Op, OptionAsAlt, OwnerInfo, Paste, Release, ReleaseReply, RepaintOp, Request,
    Resize, Role, SetLabel, SetLabelReply, Size, StateEvent, StateReason, StateYou, StatusFollow,
    StatusFollowReply, Subscribe, SubscribeReply, SubscriberCounts, Suspend, SyncReply, Take,
    TakeReply, TermInfo, TerminalChange, TerminalsFollowReply, Upgrade, UpgradeReply, ViewReply,
    Viewport, Welcome, WireError, WriterInfo, WrittenReply, DAEMON_FEATURES, FEATURES,
    MAX_CLIPBOARD_BYTES, PROTO,
};
pub use g3d_wire::{sanitize_label, MAX_LABEL_BYTES};
pub use paths::{
    find_termd, scan_local_namespaces, try_scan_local_namespaces, validate_name, Target,
    MAX_SOCKET_PATH_BYTES,
};

/// Alias for [`SubscribeReply`] preserved for callers migrating from pre-1.10 `termd-client`.
pub type Subscription = SubscribeReply;
