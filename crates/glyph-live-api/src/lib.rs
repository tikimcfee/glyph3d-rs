//! Pure-Rust capability/syscall ABI between Stage (`glyph-host`) and in-process sandboxed
//! resident programs (`glyph-live-api`).
//!
//! Zero GPU, zero windowing, zero `makepad` dependencies. Resident programs always import
//! [`Host`] and [`LiveCtx`] from this crate (never `std::relax::Host`), so the exact same
//! program source executes inside a sandboxed `std::relax::Module` under Relax AND compiles
//! unchanged under `rustc` when promoted into the tree or unit-tested natively.
//!
//! ## Sandbox ABI Rules
//! - Every hook exports a uniform signature: `fn(&mut State, Host<LiveCtx>)` (or `&State`)
//!   with optional `pub fn init() -> Box<State>`, or stateless `fn(Host<LiveCtx>)`.
//! - All read-only snapshots returned to programs (`WindowPoseInfo`, `ProgramSummary`,
//!   `TerminalSummary`, `FleetAgentSummary`, `Text64`, `Text128`, `Text512`) are plain `Copy`
//!   values with inline UTF-8 buffers so zero host-heap pointers ever cross the 4 GiB SFI
//!   arena boundary. Call `.as_str()` on text values inside guests.
//! - Effect emission takes borrowed data (`&str` helpers or [`emit`] by `&LiveEffect`) and
//!   copies/sanitizes into host-owned [`LiveEffect`]s on the host heap.

pub use glyph_plugin_abi::{AbiDigest, ClaimOutcome, FnToken, HotHandle};

#[cfg(relax)]
pub use std::relax::Host;

#[cfg(not(relax))]
mod native_host;
#[cfg(not(relax))]
pub use native_host::Host;

mod abi;
mod ctx;
mod effects;
mod hud_pose;
mod snapshots;
mod world;

#[cfg(all(test, not(relax)))]
mod tests;

pub use abi::{
    state_abi_digest, HookKind, Text128, Text512, Text64, EVENT_COMMAND, EVENT_HIT, EVENT_IPC,
    EVENT_NONE, LIVE_API_ABI_DIGEST, LIVE_API_NOMINAL_NAME, MAX_LIVE_EFFECTS, MAX_LIVE_PATH_BYTES,
    MAX_LIVE_TEXT_BYTES, MAX_LIVE_TOPIC_BYTES, MAX_WORLD_BLOCKS, MAX_WORLD_BLOCK_BYTES,
    MAX_WORLD_GROUP_UPDATES, MAX_WORLD_MESHES, MAX_WORLD_TOTAL_TEXT_BYTES, MAX_WORLD_TREE_FILES,
    WORLD_ENV_GROUND, WORLD_ENV_OFF, WORLD_LAYOUT_CARREL, WORLD_LAYOUT_LIBRARY, WORLD_LAYOUT_SHELF,
};
pub use ctx::{
    dock_collapsed, dt_s, fleet_agent_count, fleet_agent_info, fleet_connected, fleet_enabled,
    fleet_local_host, focused_window, fps, frame_ms, is_perspective, local_terminal_group, phase,
    program_count, program_info, request_tick, self_program, terminal_count, terminal_group_count,
    terminal_group_name, terminal_info, time_s, viewport, window_count, window_info, LiveCtx,
    LiveEffect,
};
pub use effects::{
    command_payload, emit, event_kind, event_payload, event_sender, event_topic, focus_terminal,
    focus_window, focus_world, notice, redraw, reply, send_message, set_hook_muted,
    set_program_enabled, set_terminal_label, spawn_agent, spawn_terminal, toggle_dock,
    toggle_perspective,
};
pub use hud_pose::{
    canvas_button, canvas_card, canvas_hit_box, canvas_rect, canvas_text, canvas_text_clipped,
    pose_set_window, pose_window, pose_window_count, HudOutput,
};
pub use snapshots::{
    FleetAgentSummary, HostSnapshot, PoseOverride, ProgramSummary, TerminalSummary, WindowPoseInfo,
    WorldBlock, WorldCamera, WorldGroupUpdate, WorldInputSnapshot, WorldMesh, WorldPluginArc,
    WorldRepoMount, WorldStatsSnapshot, WorldTreeFileBlock,
};
pub use world::{
    world_active_revision, world_block, world_camera, world_camera_look_at, world_clear,
    world_cube, world_env, world_glyph_count, world_group_count, world_group_pose,
    world_input_boost, world_input_digit, world_input_focused, world_input_look, world_input_move,
    world_input_scroll, world_live_plugin_count, world_live_plugin_rev, world_live_plugins_arc,
    world_mount_repo, world_quad, world_scene_center, world_scene_fit, world_set_revision,
    world_tree_file, WorldOutput,
};
