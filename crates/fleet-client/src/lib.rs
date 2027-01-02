//! Persistent event-driven client for `rmuxai`'s local `<bus_dir>/control.sock`.
//!
//! [`ControlClient`] is the one `control.sock` transport (peer-UID/parent-dir check, NDJSON
//! framing, `SocketWatcher` reconnect). [`Fleet`] drives one `agent_manager_core::Model` from it
//! for every app that shows the fleet (Stage, tinytab, phone bridge).

pub mod control;
#[cfg(any(test, feature = "test-support"))]
pub mod fake_bus;
mod fleet;
pub mod spawn;
pub mod transcript;
pub mod transcript_fold;
pub mod transcript_stream;

#[cfg(test)]
mod tests;

pub use agent_manager_core;
pub use agent_wire;
pub use agent_wire::{RosterView, RosterViewEntry, SpawnRequest, SpawnResponse, OP_SEND, OP_SPAWN};
pub use control::{
    control_socket_for, default_control_socket_path, find_agent_binary, ControlClient, ControlNote,
    ControlSink, CONTROL_SOCKET_FILE,
};
pub use fleet::{
    decode_read_file_reply, decode_send_reply, decode_spawn_reply, Fleet, LinkedHost,
    ReadFileOutcome, Reply, SendOutcome, Snapshot, Wake, DEFAULT_TRANSCRIPT_MAX_BYTES,
    MAX_QUEUED_EVENTS, MAX_RPC_IN_FLIGHT,
};
pub use spawn::{
    build_spawn_request, count_ended_agents, ended_agents_in_scope, host_names_in_view,
    record_recent_spawn_model, resolve_auto_pick, sanitize_recent_spawn_models, suggest_agent_name,
    validate_spawn, SavedSpawnChoice, SpawnRequestDraft, MAX_RECENT_SPAWN_HARNESSES,
    MAX_RECENT_SPAWN_MODELS_PER_HARNESS,
};
pub use transcript::{
    is_read_action_tool, latest_agent_reply, parse_transcript_events, project_agents,
    project_agents_with, short_time, sort_agents, sort_agents_with, visible_entries, AgentInfo,
    ChatEntry, EntryKind, RespondKind,
};
pub use transcript_fold::{
    classify_prompt_origin, clean_local_command_text, extract_human_source_and_body,
    is_reconciler_prompt, is_sys_notice_subtype, parse_peer_sender, summarize_notice_subtype,
    summarize_system_prompt, system_prompt_badge, FoldEntry, FoldEntryKind, FoldToolCall,
    FoldToolCategory, FoldToolStatus, PromptOriginClass, TranscriptFold,
};
pub use transcript_stream::{TranscriptFollowState, TranscriptFollower, TranscriptTarget};
