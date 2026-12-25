//! Read-only OS/process-table/world snapshot structs and phase output data types.

use crate::abi::{HookKind, Text128, Text64};

// ---------------------------------------------------------------------------
// Read-only OS / process-table snapshots (all Copy, arena-safe)
// ---------------------------------------------------------------------------

/// Plain `Copy` snapshot of one Stage window's placement and metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowPoseInfo {
    pub window_id: u64,
    pub translation: [f32; 3],
    pub size: [f32; 2],
    pub depth: f32,
    pub focused: bool,
    pub urgent: bool,
    pub title: Text64,
    pub app_id: Text64,
}

/// Plain `Copy` snapshot of one resident program in Stage's process table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProgramSummary {
    pub name: Text64,
    pub gen: u64,
    pub enabled: bool,
    pub faulted: bool,
    pub has_state: bool,
    pub priority: i32,
    /// Bitmask of exported hooks (test with [`HookKind::bit`] or [`Self::has_hook`]).
    pub hooks_mask: u32,
    /// Bitmask of currently muted hooks (test with [`Self::is_hook_muted`]).
    pub muted_mask: u32,
    pub is_world_owner: bool,
    pub is_arrange_owner: bool,
    pub last_fuel: u64,
    pub last_alloc_bytes: u64,
    pub total_calls: u64,
    pub last_error: Text128,
}

impl ProgramSummary {
    /// Whether this resident program exports `hook`.
    #[must_use]
    pub fn has_hook(&self, hook: HookKind) -> bool {
        (self.hooks_mask & hook.bit()) != 0
    }

    /// Whether `hook` is currently muted on this resident program.
    #[must_use]
    pub fn is_hook_muted(&self, hook: HookKind) -> bool {
        (self.muted_mask & hook.bit()) != 0
    }

    /// Whether `hook` is exported, enabled, unmuted, and non-faulted.
    #[must_use]
    pub fn is_hook_active(&self, hook: HookKind) -> bool {
        self.enabled && !self.faulted && self.has_hook(hook) && !self.is_hook_muted(hook)
    }
}

/// Plain `Copy` snapshot of one `g3d-termd` terminal visible through Stage's terminal directory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalSummary {
    pub group: Text64,
    pub termd_id: Text64,
    pub label: Text64,
    pub title: Text64,
    pub cwd: Text128,
    /// Stage `WindowId.0` if attached in an open window, or `0` when hidden/detached.
    pub window_id: u64,
    pub open: bool,
    pub focused: bool,
    pub local: bool,
}

/// Plain `Copy` snapshot of one live fleet agent visible through Stage's `FleetBridge`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FleetAgentSummary {
    pub name: Text64,
    pub host: Text64,
    pub status: Text64,
    pub backend: Text64,
    pub session: Text64,
    pub local: bool,
}

// ---------------------------------------------------------------------------
// Phase outputs (consumed by Stage host)
// ---------------------------------------------------------------------------

/// 3D pose override emitted by the active `arrange` owner for window index `idx`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PoseOverride {
    pub translation: [f32; 3],
    /// Euler rotation angles in radians: `[yaw_y, pitch_x, roll_z]`.
    pub euler_ypr: [f32; 3],
    pub scale: f32,
    pub opacity: f32,
}

/// Declarative request to render a slice of a Stage source tree `.rs` file directly in 3D space.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldTreeFileBlock {
    pub rel_path: String,
    pub start_line: u32,
    pub line_count: u32,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: f32,
    pub color: [f32; 4],
    pub accent: [f32; 4],
}

/// Declarative request to lay out every currently loaded resident program's real source code
/// and live call telemetry along a 3D gallery arc inside the shared world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldPluginArc {
    pub center: [f32; 3],
    pub radius: f32,
    pub start_yaw: f32,
    pub arc_span: f32,
    pub scale: f32,
    pub lines_per_page: u32,
    pub max_pages_per_plugin: u32,
}

/// One procedural 3D Slug text block staged into Stage's live glyph field.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldBlock {
    pub name: String,
    pub text: String,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub color: [f32; 4],
    pub blend: f32,
}

/// Per-frame transform and tint update for group `gid` in the live glyph field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldGroupUpdate {
    pub gid: u32,
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub tint: [f32; 4],
    pub blend: f32,
}

/// One 3D cube or quad mesh rendered directly inside the live glyph field pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldMesh {
    pub pos: [f32; 3],
    pub euler_ypr: [f32; 3],
    pub scale: [f32; 3],
    pub color: [f32; 4],
    pub lit: bool,
}

/// Live 3D fly camera pose for the glyph field world (`yaw = 0` looks along `-Z`, `+Y` up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldCamera {
    pub eye: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
}

/// Request to mount a real source repository directory directly into Stage's 3D glyph field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldRepoMount {
    pub path: String,
    pub layout: u32,
}

/// Read-only snapshot of live 3D glyph field telemetry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldStatsSnapshot {
    pub active_glyphs: u32,
    pub active_groups: u32,
    pub scene_center: [f32; 3],
    pub scene_fit: f32,
    pub active_revision: u64,
    pub live_plugin_count: u32,
    pub live_plugin_rev: u64,
}

impl Default for WorldStatsSnapshot {
    fn default() -> Self {
        Self {
            active_glyphs: 0,
            active_groups: 0,
            scene_center: [0.0; 3],
            scene_fit: 300.0,
            active_revision: 0,
            live_plugin_count: 0,
            live_plugin_rev: 0,
        }
    }
}

/// Read-only snapshot of first-person 3D world flight controls for the current frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldInputSnapshot {
    /// First-person movement axes `[right, up, forward]` in `[-1.0, 1.0]`.
    pub move_axes: [f32; 3],
    /// Whether sprint/boost (`Shift`) is held while world is focused.
    pub boost: bool,
    /// Accumulated mouse-look delta `[dx_rad, dy_rad]` from dragging open world space.
    pub look: [f32; 2],
    /// Accumulated scroll wheel delta over open world space this frame.
    pub scroll: f32,
    /// Whether the 3D world currently owns keyboard focus for WASD flight.
    pub focused: bool,
    /// Digit key `0..=9` pressed while world owns keyboard focus (`-1` if none).
    pub digit: i32,
}

impl Default for WorldInputSnapshot {
    fn default() -> Self {
        Self {
            move_axes: [0.0; 3],
            boost: false,
            look: [0.0; 2],
            scroll: 0.0,
            focused: false,
            digit: -1,
        }
    }
}

/// Immutable snapshot of Stage, process-table, `termd`, `fleet`, and 3D world state built
/// once per phase (or once after Phase 2 reconcile) and shared cheaply across resident hooks.
#[derive(Clone, Debug, Default)]
pub struct HostSnapshot {
    pub viewport: [f32; 2],
    pub time_s: f32,
    pub dt_s: f32,
    pub fps: f32,
    pub frame_ms: f32,
    pub perspective: bool,
    pub dock_collapsed: bool,
    pub focused_window: u64,
    pub windows: Vec<WindowPoseInfo>,
    pub programs: Vec<ProgramSummary>,
    pub local_terminal_group: Text64,
    pub terminal_groups: Vec<Text64>,
    pub terminals: Vec<TerminalSummary>,
    pub fleet_enabled: bool,
    pub fleet_connected: bool,
    pub fleet_local_host: Text64,
    pub fleet_agents: Vec<FleetAgentSummary>,
    pub world_stats: WorldStatsSnapshot,
    pub world_input: WorldInputSnapshot,
}
