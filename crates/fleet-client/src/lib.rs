//! Persistent event-driven client for `rmuxai`'s local `<bus_dir>/control.sock`.
//!
//! Used by `glyph-host` (Stage): the one `control.sock` transport, peer-UID/parent-dir check,
//! NDJSON framing implementation, and `SocketWatcher` reconnect loop in `glyph3d-rs`.

pub mod control;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_bus;

#[cfg(test)]
mod tests;

pub use control::{
    control_socket_for, default_control_socket_path, find_agent_binary, resolve_agent_binary,
    ControlClient, ControlNote, ControlSink, FocusOutcome, FocusRecord, CLIENT_NAME,
    CONTROL_SOCKET_FILE,
};
