//! Unified [`LiveCtx`] execution context, [`LiveEffect`] syscall enum, and always-readable
//! Stage / OS / process-table query syscalls.

use std::sync::Arc;

use crate::abi::{HookKind, Text512, Text64, EVENT_COMMAND, EVENT_NONE, MAX_LIVE_EFFECTS};
use crate::hud_pose::HudOutput;
use crate::snapshots::{
    FleetAgentSummary, HostSnapshot, PoseOverride, ProgramSummary, TerminalSummary, WindowPoseInfo,
};
use crate::world::WorldOutput;
use crate::Host;

// ---------------------------------------------------------------------------
// Unified LiveEffect syscall enum
// ---------------------------------------------------------------------------

/// Capability-gated, validated syscalls emitted by resident programs via `Host<LiveCtx>`.
///
/// Zero raw filesystem or process execution: every variant is validated and reconciled by
/// Stage's Phase 2 reconciler (`StageApp::reconcile_live_effects`).
#[derive(Clone, Debug, PartialEq)]
pub enum LiveEffect {
    /// Show a transient Stage HUD notice pill.
    Notice { label: String, color: [f32; 4] },
    /// Attach a structured text reply returned to `stagectl live call` / `eval` / `send`.
    Reply(String),
    /// Request a Stage redraw.
    Redraw,
    /// Focus a Stage window by its numeric `WindowId.0`.
    FocusWindow(u64),
    /// Toggle between 2D orthographic and 3D perspective projection.
    TogglePerspective,
    /// Route (`true`) or release (`false`) WASD/first-person flight focus on the 3D world.
    FocusWorld(bool),
    /// Collapse or expand Stage's dock sidebar.
    ToggleDock,
    /// Suspend or resume a resident program (preserving its `Inst` memory and compiled code).
    SetProgramEnabled { name: String, enabled: bool },
    /// Mute or unmute a single hookpoint on a resident program (preserving `Inst`).
    SetHookMuted {
        name: String,
        hook: HookKind,
        muted: bool,
    },
    /// 0-frame in-memory IPC delivered to `target`'s `on_event` (`EVENT_IPC`) within Phase 2.
    SendMessage {
        target: String,
        topic: String,
        payload: String,
    },
    /// Host-OS `termd` syscall: open and spawn a real terminal window in Stage.
    SpawnTerminal {
        title: Option<String>,
        cwd: Option<String>,
        group: Option<String>,
    },
    /// Host-OS `termd` syscall: set the shared label of a terminal in `group` (`""` = local).
    SetTerminalLabel {
        group: String,
        termd_id: String,
        label: String,
    },
    /// Host-OS `termd` syscall: focus (or re-attach if hidden) a terminal in `group`.
    FocusTerminal { group: String, termd_id: String },
    /// Host-OS `fleet` syscall: non-blocking spawn of a named fleet agent (`[a-z0-9-]{1,48}`,
    /// validated and degraded cleanly to a notice when `GLYPH_NO_FLEET=1` or unavailable).
    SpawnAgent {
        name: String,
        backend: Option<String>,
        model: Option<String>,
        cwd: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Unified LiveCtx
// ---------------------------------------------------------------------------

/// Unified host-owned execution context lent to every resident program hook via `Host<LiveCtx>`.
#[derive(Clone, Debug)]
pub struct LiveCtx {
    pub phase: HookKind,
    pub self_program: Text64,
    pub snapshot: Arc<HostSnapshot>,
    pub event_kind: u32,
    pub event_sender: Text64,
    pub event_topic: Text64,
    pub event_payload: Text512,
    pub hud: HudOutput,
    pub pose_overrides: Vec<Option<PoseOverride>>,
    pub world: WorldOutput,
    pub effects: Vec<LiveEffect>,
    pub reply: Option<String>,
    pub wants_tick: bool,
}

impl LiveCtx {
    /// Create a fresh unified context for `phase`, sharing an immutable [`HostSnapshot`].
    #[must_use]
    pub fn new(phase: HookKind, self_program: &str, snapshot: Arc<HostSnapshot>) -> Self {
        let pose_len = if phase == HookKind::Arrange {
            snapshot.windows.len()
        } else {
            0
        };
        Self {
            phase,
            self_program: Text64::from_str_trunc(self_program),
            snapshot,
            event_kind: EVENT_NONE,
            event_sender: Text64::EMPTY,
            event_topic: Text64::EMPTY,
            event_payload: Text512::EMPTY,
            hud: HudOutput::default(),
            pose_overrides: vec![None; pose_len],
            world: WorldOutput::default(),
            effects: Vec::new(),
            reply: None,
            wants_tick: false,
        }
    }

    /// Create an event context for `HookKind::Event` (`EVENT_HIT`, `EVENT_IPC`, `EVENT_COMMAND`).
    #[must_use]
    pub fn for_event(
        self_program: &str,
        kind: u32,
        sender: &str,
        topic: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Self {
        let mut ctx = Self::new(HookKind::Event, self_program, snapshot);
        ctx.event_kind = kind;
        ctx.event_sender = Text64::from_str_trunc(sender);
        ctx.event_topic = Text64::from_str_trunc(topic);
        ctx.event_payload = Text512::from_str_trunc(payload);
        ctx
    }

    /// Create a command context for `HookKind::Command` (`stagectl live call` or `eval`).
    #[must_use]
    pub fn for_command(
        self_program: &str,
        sender: &str,
        payload: &str,
        snapshot: Arc<HostSnapshot>,
    ) -> Self {
        let mut ctx = Self::new(HookKind::Command, self_program, snapshot);
        ctx.event_kind = EVENT_COMMAND;
        ctx.event_sender = Text64::from_str_trunc(sender);
        ctx.event_topic = Text64::from_str_trunc("command");
        ctx.event_payload = Text512::from_str_trunc(payload);
        ctx
    }

    pub(crate) fn push_effect(&mut self, effect: LiveEffect) {
        if self.effects.len() < MAX_LIVE_EFFECTS {
            self.effects.push(effect);
        }
    }
}

// ---------------------------------------------------------------------------
// Always-readable OS & process-table syscalls
// ---------------------------------------------------------------------------

/// Active hook phase (`Event`, `Tick`, `Command`, `Arrange`, `World`, or `Hud`).
pub fn phase(h: Host<LiveCtx>) -> HookKind {
    h.with(|c| c.phase).unwrap_or(HookKind::Event)
}

/// Name of the currently executing resident program.
pub fn self_program(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.self_program).unwrap_or(Text64::EMPTY)
}

/// Active output logical viewport size `[width, height]`.
pub fn viewport(h: Host<LiveCtx>) -> [f32; 2] {
    h.with(|c| c.snapshot.viewport).unwrap_or([0.0, 0.0])
}

/// Monotonic elapsed seconds since Stage started.
pub fn time_s(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.time_s).unwrap_or(0.0)
}

/// Elapsed delta seconds since the previous invocation of this phase.
pub fn dt_s(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.dt_s).unwrap_or(0.0)
}

/// Rolling compositor frames-per-second metric.
pub fn fps(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.fps).unwrap_or(0.0)
}

/// Most recent frame duration in milliseconds.
pub fn frame_ms(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.frame_ms).unwrap_or(0.0)
}

/// Whether Stage is currently in 3D perspective projection.
pub fn is_perspective(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.perspective).unwrap_or(false)
}

/// Whether Stage's dock sidebar is currently collapsed.
pub fn dock_collapsed(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.dock_collapsed).unwrap_or(false)
}

/// Number of visible windows on the active output.
pub fn window_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.windows.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read snapshot info for visible window `idx` (defaulted if out of bounds).
pub fn window_info(h: Host<LiveCtx>, idx: u32) -> WindowPoseInfo {
    h.with(|c| {
        c.snapshot
            .windows
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Currently focused window ID (`0` if none).
pub fn focused_window(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.focused_window).unwrap_or(0)
}

/// Number of resident programs currently loaded in Stage's process table.
pub fn program_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.programs.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read process-table entry `idx` (defaulted if out of bounds).
pub fn program_info(h: Host<LiveCtx>, idx: u32) -> ProgramSummary {
    h.with(|c| {
        c.snapshot
            .programs
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Stage's local `g3d-termd` namespace name (e.g. `"default"` or `"live-1234"`).
pub fn local_terminal_group(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.snapshot.local_terminal_group)
        .unwrap_or(Text64::EMPTY)
}

/// Number of `g3d-termd` terminal groups currently visible to Stage.
pub fn terminal_group_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.terminal_groups.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read terminal group name `idx` (empty if out of bounds).
pub fn terminal_group_name(h: Host<LiveCtx>, idx: u32) -> Text64 {
    h.with(|c| {
        c.snapshot
            .terminal_groups
            .get(idx as usize)
            .copied()
            .unwrap_or(Text64::EMPTY)
    })
    .unwrap_or(Text64::EMPTY)
}

/// Number of `g3d-termd` terminals currently visible across groups.
pub fn terminal_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.terminals.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read `g3d-termd` terminal entry `idx` (defaulted if out of bounds).
pub fn terminal_info(h: Host<LiveCtx>, idx: u32) -> TerminalSummary {
    h.with(|c| {
        c.snapshot
            .terminals
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Whether Stage's fleet bridge is enabled (`false` when `GLYPH_NO_FLEET=1` or no bus found).
pub fn fleet_enabled(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.fleet_enabled).unwrap_or(false)
}

/// Whether Stage's fleet bridge is currently connected to the fleet bus.
pub fn fleet_connected(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.fleet_connected).unwrap_or(false)
}

/// Local host name reported by the fleet bus, if known.
pub fn fleet_local_host(h: Host<LiveCtx>) -> Text64 {
    h.with(|c| c.snapshot.fleet_local_host)
        .unwrap_or(Text64::EMPTY)
}

/// Number of live fleet agents currently visible.
pub fn fleet_agent_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| u32::try_from(c.snapshot.fleet_agents.len()).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

/// Read live fleet agent entry `idx` (defaulted if out of bounds).
pub fn fleet_agent_info(h: Host<LiveCtx>, idx: u32) -> FleetAgentSummary {
    h.with(|c| {
        c.snapshot
            .fleet_agents
            .get(idx as usize)
            .copied()
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Opt into continuous per-frame ticks (otherwise Stage returns to 0 Hz idle when static).
pub fn request_tick(h: Host<LiveCtx>) {
    let _ = h.with(|c| {
        c.wants_tick = true;
    });
}
