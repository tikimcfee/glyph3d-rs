//! Live `rmuxai` data feeds for the native terminal wall:
//!
//! - [`cli`] locates `~/.local/bin/agent` (or `agent` on `PATH` / an explicit binary path),
//!   writes rmuxai's `--backend-config` JSON when session directories are configured, and builds
//!   the host-configured [`agent_manager_core::AgentCli`].
//! - [`fleet`] projects `agent_manager_core::Model`'s shared [`agent_manage::View`] onto the
//!   exact snapshot, host-grouped, message, and Agent View session shapes `wall_core::bus` and
//!   `wall_core::agent_views` expect (replacing the retired `agent export --follow` stream).
//! - [`sessions`] provides pure session-shape deduplication, subagent nesting, and query
//!   resolution over the `sessions` slice delivered by `agent-manager-core` (replacing the
//!   retired 10 s `agent sessions --json` polling thread).
//! - [`events`] and [`transcript`] parse rmuxai's `EVENTS.md` JSONL stream and follow
//!   `agent transcript <session> --follow` per Agent View with the 256 KiB tail window
//!   ([`transcript::tail_from`]), `load_earlier` paging, `add`/`update` in-place folding, orphan
//!   update adoption across history pages, uncommitted provisional-reply pruning before live
//!   follow, and normalized [`events::EventRecord`] conversion matching `wall_core::agent_view`.

pub mod cli;
pub mod events;
pub mod fleet;
pub mod sessions;
pub mod transcript;

pub use agent_manage::{
    human_age, human_bytes, human_tokens, is_all_slices, validate_stage_text, AgentRow,
    DecisionDetail, DecisionRow, HostView, MessageLine, SessionRow, SessionState, Slice,
    TaskDetail, TaskRow, View,
};
pub use agent_manager_core::{
    commands::{
        address as manager_address, agent_offers as manager_agent_offers, backup as manager_backup,
        cleanup_confirm as manager_cleanup_confirm, decide_answer as manager_decide_answer,
        decide_answer_command as manager_decide_answer_command,
        friction_confirm as manager_friction_confirm, friction_resolve as manager_friction_resolve,
        prune as manager_prune, prune_confirm as manager_prune_confirm,
        prune_dry_run as manager_prune_dry_run, task_block as manager_task_block,
        task_cancel_confirm, task_claim as manager_task_claim, task_offers as manager_task_offers,
        task_release as manager_task_release, task_update_state as manager_task_update_state,
        track as manager_track, untrack_confirm as manager_untrack_confirm,
        Command as ManagerCommand, Offer as ManagerOffer, DECIDE_ANSWER_CLI_PERSON_NOTE,
    },
    data as manager_data,
    decisions::DecisionLine,
    follow::{BusLine, Follow, HostRead, ItemKind, ItemRead, StatusEvent, ViewRead},
    history as manager_history,
    runner::{
        follow_args, item_args, read_host_view_for, read_view_for, read_view_slices, run_cli,
        view_args, view_args_with, AgentCli as ManagerAgentCli, Ended, Follower as BusFollower,
        ItemAnswer,
    },
    sessions::SessionLine,
    state::{Effect as ModelEffect, Model as FleetModel},
    tasks::TaskLine,
    usage as manager_usage,
};
pub use chrono::{Local, Utc};
pub use cli::{
    describe_dirs, expand_home, find_agent_binary, home_dir, parse_rfc3339, parse_rfc3339_ms,
    parse_rfc3339_nanos, AgentCli, AgentCliConfig, SessionDir,
};
pub use events::{
    parse_stream_line, AgentEvent, AgentSession, Applied, EventBody, EventOp, EventPos,
    EventRecord, FileSnapshot, FileText, HarnessKind, ParentSession, PromptEvent, PromptImage,
    PromptOrigin, RequestEvent, SayEvent, SessionInfo, StreamFrame, SystemEvent, ThinkEvent,
    ToolEvent, ToolResult, ToolStatus, TurnInfo, TurnRef, Workgroup, ACTION_NOISE,
};
pub use fleet::{
    agent_row_to_fleet_agent, local_host_of, local_sessions_from_view, message_matches_filter,
    session_row_to_info, view_to_fleet_snapshot, FleetAgent, FleetHostAgent, FleetHostError,
    FleetHostGroup, FleetHostStatus, FleetMessage, FleetSnapshot, HostFilter,
};
pub use sessions::{nest_subagents, resolve_session_in_list, session_shape, ResolveError};
pub use transcript::{
    read_transcript_window, tail_from, FoldOutcome, FoldedEntry, LineBatch, LineFollower,
    LiveAddNotice, TranscriptFollower, TranscriptOptions, TranscriptSnapshot, TranscriptState,
    TranscriptWindow, WindowParams, MAX_READ_BYTES, STREAM_WINDOW_BYTES,
};
