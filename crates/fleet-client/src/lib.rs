//! Persistent event-driven client for `rmuxai`'s local `<bus_dir>/control.sock`.
//!
//! [`ControlClient`] is the one `control.sock` transport (peer-UID/parent-dir check, NDJSON
//! framing, `SocketWatcher` reconnect). [`Fleet`] drives one `agent_manager_core::Model` from it
//! for every app that shows the fleet (Stage, tinytab, the agent manager).

pub mod control;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_bus;
mod fleet;

#[cfg(test)]
mod tests;

pub use control::{
    control_socket_for, default_control_socket_path, find_agent_binary, resolve_agent_binary,
    ControlClient, ControlNote, ControlSink, FocusOutcome, FocusRecord, CLIENT_NAME,
    CONTROL_SOCKET_FILE,
};
pub use fleet::{
    Act, Fleet, LinkedHost, Reply, Snapshot, Wake, MAX_QUEUED_EVENTS, MAX_RPC_IN_FLIGHT,
};
