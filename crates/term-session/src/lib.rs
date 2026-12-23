//! Live terminal sessions over `g3d-termd` (protocol 1.15 for `cells`; explicit `raw` via [`SubscribeMode::Raw`]).
//!
//! Joins [`termd_client`] (Unix socket / `stream.sock` transport, reader thread, pipelined
//! reconnect), [`glyph_vt`] (pure-Rust Ghostty VT emulator producing [`term_cells::Screen`]
//! grids for `raw` subscriptions), the protocol 1.11 `CELLS` consumer (`cells`: a semantic
//! cell mirror filled by `g3d-termd`, no local VT parse), and app-agnostic connection state
//! ([`conn`]) without any window or GPU dependency. [`SubscribeMode`] picks `cells` or `raw`
//! per hub. [`TerminalDirectory`] owns an app's termd connections and publishes what each
//! namespace holds.

pub mod bus_links;
pub mod capture;
mod cells;
pub mod coalesce;
pub mod conn;
mod directory;
mod hub;
mod inbox;
pub mod links;
mod screen_text;
pub mod scroll;
pub mod selection;
mod session;
pub mod spawn;

pub use bus_links::default_stream_socket_path;
pub use capture::{
    estimate_vt_line_cols, hash_scrollback, parse_vt_capture, w3c_code_for_char, ParsedScrollback,
};
pub use coalesce::{
    CoalescePolicy, DEFAULT_FEED_QUANTUM_BYTES, DEFAULT_GROW_REPAINT_SETTLE,
    DEFAULT_INBOX_MAX_BYTES, DEFAULT_SYNC_TIMEOUT,
};
pub use conn::{PanelConnState, PanelExitInfo};
pub use directory::{Acked, Captured, Done, NsState, Snapshot, TerminalDirectory, Ticket};
pub use glyph_vt::Theme;
pub use hub::{DaemonState, HubOptions, SessionHub, SpawnOptions, SubscribeMode};
pub use links::{find_screen_link_with, PlainLinkMatch, ScreenLinkMatch};
pub use local_sock::fs_watch;
pub use scroll::{plan_scroll_dispatch, uses_tui_wheel, ScrollDetentAccum, ScrollDispatch};
pub use selection::{SelectionBounds, SelectionMode, TerminalSelection, WORD_BOUNDARY_DEFAULT};
pub use session::{
    merge_wire_modes, merge_wire_modes_for_proto, CachedLease, ClipboardWrite, ExitInfo,
    ScreenFillDelta, ScrollbackState, SessionStats, StateCursor, TakeRefusal, TerminalSession,
    MAX_CLIPBOARD_WRITE_BYTES,
};
pub use spawn::{
    build_remote_shell_spawn, build_shell_spawn_options, normalize_remote_cwd, validate_shell_name,
    MAX_COMMAND_LEN, MAX_CWD_LEN, MAX_SEGMENT_LEN,
};
pub use term_cells::{Modes, MouseTracking, Screen};
pub use termd_client::{
    code, sanitize_label, subscribe_cells, subscribe_raw, BusDialError, Capture, CaptureFormat,
    CaptureReply, Colors, ConnectOptions, EndedInfo, Error, Flow, IfExists, Key, KeyAction, Mode,
    Modes as WireModes, Mouse, MouseAction, MouseButton, OptionAsAlt, OwnerInfo, ReleaseReply,
    Role, SetLabel, SetLabelReply, SetPace, Size, StateEvent, StateReason, StateYou, Subscribe,
    SubscribeExt, Suspend, SyncReply, TakeOptions, TakeReply, Target, TermInfo, View, ViewReply,
    Welcome, WelcomeExt, WireError, WriterInfo, CELLS_INFLIGHT_WINDOW, DEFAULT_PACE_HZ,
    MAX_LABEL_BYTES, MAX_PACE_HZ, MIN_PACE_HZ,
};
