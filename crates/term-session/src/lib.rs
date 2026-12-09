//! Live terminal sessions over `g3d-termd` 1.10 (`out/wall-port/briefs/S-term-session.md`).
//!
//! Joins [`termd_client`] (Unix socket / `stream.sock` transport, reader thread, pipelined
//! reconnect), [`glyph_vt`] (pure-Rust Ghostty VT emulator producing [`term_cells::Screen`]
//! grids), and [`wall_core`]'s input/mode types without any window or GPU dependency.

pub mod bus_links;
pub mod coalesce;
pub mod fs_watch;
mod hub;
mod inbox;
mod session;
pub mod sessions;
pub mod trace;

pub use bus_links::{
    bus_status_stream_serving, default_stream_socket_path, discover_stream_socket,
    parse_stream_socket_from_bus_status, probe_bus_stream, BusLinkEvent, RemoteAttachError,
};
pub use coalesce::{
    CoalescePolicy, DEFAULT_COALESCE_INTERVAL, DEFAULT_FEED_QUANTUM_BYTES,
    DEFAULT_GROW_REPAINT_SETTLE, DEFAULT_INBOX_MAX_BYTES, DEFAULT_SYNC_TIMEOUT,
};
pub use glyph_vt::Theme;
pub use hub::{DaemonEvent, DaemonState, HubOptions, SessionHub, SessionSeed, SpawnOptions};
pub use session::{
    merge_wire_modes, CachedLease, ExitInfo, ScreenFillDelta, ScrollbackState, SessionStats,
    StateCursor, TakeRefusal, TerminalSession,
};
pub use sessions::{wall_id_for_extra, News, RemoteAttachOutcome, Sessions, NAMESPACE};
pub use term_cells::{Modes, MouseTracking, Screen};
pub use termd_client::{
    code, subscribe_raw, BusDialError, Capture, CaptureFormat, CaptureReply, Colors,
    ConnectOptions, EndedInfo, Error, Flow, IfExists, Key, KeyAction, Mode, Modes as WireModes,
    Mouse, MouseAction, MouseButton, OptionAsAlt, OwnerInfo, ReleaseReply, Role, Size, StateEvent,
    StateReason, StateYou, Subscribe, SubscribeExt, Suspend, SyncReply, TakeOptions, TakeReply,
    Target, TermInfo, View, ViewReply, Welcome, WelcomeExt, WireError, WriterInfo,
};
pub use wall_core::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};
