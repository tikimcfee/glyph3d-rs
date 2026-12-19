//! Persistent event-driven client for `rmuxai`'s local `<bus_dir>/control.sock`.
//!
//! [`ControlClient`] is the one `control.sock` transport (peer-UID/parent-dir check, NDJSON
//! framing, `SocketWatcher` reconnect). [`Fleet`] drives one `agent_manager_core::Model` from it
//! for every app that shows the fleet (Stage, tinytab, the agent manager).

pub mod control;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_bus;
mod fleet;
pub mod manager;
pub mod transcript;

#[cfg(test)]
mod tests;

pub use control::{
    control_socket_for, default_control_socket_path, find_agent_binary, ControlClient, ControlNote,
    ControlSink, CONTROL_SOCKET_FILE,
};
pub use fleet::{
    decode_read_file_reply, decode_send_reply, Fleet, LinkedHost, ReadFileOutcome, Reply,
    SendOutcome, Snapshot, Wake, DEFAULT_TRANSCRIPT_MAX_BYTES, MAX_QUEUED_EVENTS,
    MAX_RPC_IN_FLIGHT, OP_SEND,
};
pub use manager::{
    AgentCardRow, AgentCounts, AgentFilter, ManagerAction, ManagerConfirm, ManagerRow,
    ManagerState, ManagerTab, SessionCardRow, TerminalCardRow, TerminalSummary,
};
pub use transcript::{
    is_read_action_tool, latest_agent_reply, parse_transcript_events, project_agents,
    project_agents_with, short_time, sort_agents, sort_agents_with, visible_entries, AgentInfo,
    ChatEntry, EntryKind, RespondKind,
};
