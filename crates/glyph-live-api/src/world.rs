//! 3D Glyph Field World frame output ([`WorldOutput`]) and phase-gated `HookKind::World`
//! syscalls.

use crate::abi::{
    sanitize_color, sanitize_finite, truncate_utf8, HookKind, MAX_LIVE_PATH_BYTES,
    MAX_WORLD_BLOCKS, MAX_WORLD_BLOCK_BYTES, MAX_WORLD_GROUP_UPDATES, MAX_WORLD_MESHES,
    MAX_WORLD_TOTAL_TEXT_BYTES, MAX_WORLD_TREE_FILES,
};
use crate::ctx::LiveCtx;
use crate::snapshots::{
    WorldBlock, WorldCamera, WorldGroupUpdate, WorldMesh, WorldPluginArc, WorldRepoMount,
    WorldTreeFileBlock,
};
use crate::Host;

/// 3D world frame output produced by the active `HookKind::World` owner.
#[derive(Clone, Debug, Default)]
pub struct WorldOutput {
    pub active: bool,
    pub clear_color: Option<[f32; 4]>,
    pub environment: Option<(u32, Option<f32>)>,
    pub camera: Option<WorldCamera>,
    pub repo_mount: Option<WorldRepoMount>,
    pub blocks_revision: Option<u64>,
    pub blocks: Vec<WorldBlock>,
    pub tree_files: Vec<WorldTreeFileBlock>,
    pub plugin_arc: Option<WorldPluginArc>,
    pub group_updates: Vec<WorldGroupUpdate>,
    pub cubes: Vec<WorldMesh>,
    pub quads: Vec<WorldMesh>,
    total_text_bytes: usize,
}

/// Sanitized 3D position + Euler yaw/pitch/roll helper shared across world emitters.
struct WorldPose {
    pos: [f32; 3],
    euler_ypr: [f32; 3],
}

impl WorldPose {
    fn from_raw(x: f32, y: f32, z: f32, yaw: f32, pitch: f32, roll: f32) -> Self {
        Self {
            pos: sanitize_world_pos([x, y, z], [0.0, 0.0, 0.0]),
            euler_ypr: [
                sanitize_finite(yaw, 0.0),
                sanitize_finite(pitch, 0.0),
                sanitize_finite(roll, 0.0),
            ],
        }
    }

    fn into_mesh(self, scale: [f32; 3], color: [f32; 4], lit: bool) -> WorldMesh {
        WorldMesh {
            pos: self.pos,
            euler_ypr: self.euler_ypr,
            scale: [
                sanitize_finite(scale[0], 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(scale[1], 1.0).clamp(0.001, 100_000.0),
                sanitize_finite(scale[2], 1.0).clamp(0.001, 100_000.0),
            ],
            color: sanitize_color(color),
            lit,
        }
    }
}

fn sanitize_world_pos(raw: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    [
        sanitize_finite(raw[0], fallback[0]).clamp(-1_000_000.0, 1_000_000.0),
        sanitize_finite(raw[1], fallback[1]).clamp(-1_000_000.0, 1_000_000.0),
        sanitize_finite(raw[2], fallback[2]).clamp(-1_000_000.0, 1_000_000.0),
    ]
}

// ---------------------------------------------------------------------------
// Phase-gated 3D Glyph Field World helpers (`HookKind::World`)
// ---------------------------------------------------------------------------

/// Number of 3D glyph instances currently loaded in the live world field.
pub fn world_glyph_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.active_glyphs)
        .unwrap_or(0)
}

/// Number of transformable groups currently loaded in the live world field.
pub fn world_group_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.active_groups)
        .unwrap_or(0)
}

/// Center `[x, y, z]` of the currently loaded glyph field.
pub fn world_scene_center(h: Host<LiveCtx>) -> [f32; 3] {
    h.with(|c| c.snapshot.world_stats.scene_center)
        .unwrap_or([0.0; 3])
}

/// Recommended camera framing distance of the currently loaded glyph field.
pub fn world_scene_fit(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.world_stats.scene_fit)
        .unwrap_or(300.0)
}

/// Revision ID of the procedural block field currently resident on the GPU (`0` if none/repo).
pub fn world_active_revision(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.world_stats.active_revision)
        .unwrap_or(0)
}

/// Number of currently loaded resident programs running inside Stage.
pub fn world_live_plugin_count(h: Host<LiveCtx>) -> u32 {
    h.with(|c| c.snapshot.world_stats.live_plugin_count)
        .unwrap_or(0)
}

/// Revision hash covering currently loaded resident programs' code, gens, and call counts.
pub fn world_live_plugin_rev(h: Host<LiveCtx>) -> u64 {
    h.with(|c| c.snapshot.world_stats.live_plugin_rev)
        .unwrap_or(0)
}

/// First-person movement input `[right, up, forward]` in `[-1.0, 1.0]` (WASD/Arrows + Space/E/Q/C).
pub fn world_input_move(h: Host<LiveCtx>) -> [f32; 3] {
    h.with(|c| c.snapshot.world_input.move_axes)
        .unwrap_or([0.0; 3])
}

/// Whether sprint/boost (`Shift`) is held during first-person flight.
pub fn world_input_boost(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.world_input.boost).unwrap_or(false)
}

/// Per-frame mouse-look delta `[dx_rad, dy_rad]` from dragging on open 3D world space.
pub fn world_input_look(h: Host<LiveCtx>) -> [f32; 2] {
    h.with(|c| c.snapshot.world_input.look).unwrap_or([0.0; 2])
}

/// Per-frame scroll wheel delta over open 3D world space (positive = forward/zoom in).
pub fn world_input_scroll(h: Host<LiveCtx>) -> f32 {
    h.with(|c| c.snapshot.world_input.scroll).unwrap_or(0.0)
}

/// Whether the 3D world currently owns keyboard focus for WASD flight (`Esc` releases to terminal).
pub fn world_input_focused(h: Host<LiveCtx>) -> bool {
    h.with(|c| c.snapshot.world_input.focused).unwrap_or(false)
}

/// Digit key `0..=9` pressed while the 3D world owns keyboard focus (`-1` when none this frame).
pub fn world_input_digit(h: Host<LiveCtx>) -> i32 {
    h.with(|c| c.snapshot.world_input.digit).unwrap_or(-1)
}

/// Set the 3D world background clear colour. No-op outside `HookKind::World`.
pub fn world_clear(h: Host<LiveCtx>, r: f32, g: f32, b: f32, a: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.clear_color = Some(sanitize_color([r, g, b, a]));
    });
}

/// Configure the 3D spatial ground/sky environment (`WORLD_ENV_OFF` or `WORLD_ENV_GROUND`).
/// No-op outside `HookKind::World`.
pub fn world_env(h: Host<LiveCtx>, mode: u32, has_ground_y: bool, ground_y: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        let gy =
            has_ground_y.then(|| sanitize_finite(ground_y, -20.0).clamp(-100_000.0, 100_000.0));
        c.world.environment = Some((mode, gy));
    });
}

/// Set the live 3D world camera pose (`yaw = 0` looks along `-Z`, `+Y` up).
/// No-op outside `HookKind::World`.
pub fn world_camera(h: Host<LiveCtx>, eye_x: f32, eye_y: f32, eye_z: f32, yaw: f32, pitch: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.camera = Some(WorldCamera {
            eye: sanitize_world_pos([eye_x, eye_y, eye_z], [0.0, 0.0, 80.0]),
            yaw: sanitize_finite(yaw, 0.0),
            pitch: sanitize_finite(pitch, 0.0).clamp(-1.52, 1.52),
        });
    });
}

/// Point the live 3D world camera from `(eye_x, eye_y, eye_z)` toward `(tx, ty, tz)`.
/// No-op outside `HookKind::World`.
pub fn world_camera_look_at(
    h: Host<LiveCtx>,
    eye_x: f32,
    eye_y: f32,
    eye_z: f32,
    tx: f32,
    ty: f32,
    tz: f32,
) {
    let dx = sanitize_finite(tx - eye_x, 0.0);
    let dy = sanitize_finite(ty - eye_y, 0.0);
    let dz = sanitize_finite(tz - eye_z, -1.0);
    let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
    let yaw = dx.atan2(-dz);
    let pitch = dy.atan2(horiz).clamp(-1.52, 1.52);
    world_camera(h, eye_x, eye_y, eye_z, yaw, pitch);
}

/// Mount a real repository directory directly into Stage's live 3D glyph field.
/// Subject to Stage's preflight guard (`validate_stage_repo_dir`: refuses `/` and `$HOME`).
/// No-op outside `HookKind::World`.
pub fn world_mount_repo(h: Host<LiveCtx>, path: &str, layout: u32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World || path.is_empty() {
            return;
        }
        c.world.active = true;
        c.world.repo_mount = Some(WorldRepoMount {
            path: truncate_utf8(path, MAX_LIVE_PATH_BYTES).to_owned(),
            layout,
        });
    });
}

/// Declare the revision ID of procedural blocks emitted on this frame.
/// No-op outside `HookKind::World`.
pub fn world_set_revision(h: Host<LiveCtx>, rev: u64) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.blocks_revision = Some(rev);
    });
}

/// Emit one procedural 3D Slug text block into the live glyph field (becomes group `0..N` in order).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_block(
    h: Host<LiveCtx>,
    name: &str,
    text: &str,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    scale: f32,
    color: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.blocks.len() >= MAX_WORLD_BLOCKS {
            return;
        }
        let rem = MAX_WORLD_TOTAL_TEXT_BYTES.saturating_sub(c.world.total_text_bytes);
        let budget = rem.min(MAX_WORLD_BLOCK_BYTES);
        if budget == 0 {
            return;
        }
        let body = truncate_utf8(text, budget);
        c.world.total_text_bytes = c.world.total_text_bytes.saturating_add(body.len());
        let s = sanitize_finite(scale, 1.0).clamp(0.01, 500.0);
        let pose = WorldPose::from_raw(x, y, z, yaw, pitch, roll);
        c.world.blocks.push(WorldBlock {
            name: truncate_utf8(name, 128).to_owned(),
            text: body.to_owned(),
            pos: pose.pos,
            euler_ypr: pose.euler_ypr,
            scale: [s, s, s],
            color: sanitize_color(color),
            blend: 1.0,
        });
    });
}

/// Mount a real `.rs` file slice from Stage's own source tree directly as a 3D Slug code wall
/// inside the shared world (validated strictly inside Stage's source tree by the host).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_tree_file(
    h: Host<LiveCtx>,
    rel_path: &str,
    start_line: u32,
    line_count: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    scale: f32,
    color: [f32; 4],
    accent: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if rel_path.is_empty() || c.world.tree_files.len() >= MAX_WORLD_TREE_FILES {
            return;
        }
        let pose = WorldPose::from_raw(x, y, z, yaw, pitch, roll);
        c.world.tree_files.push(WorldTreeFileBlock {
            rel_path: truncate_utf8(rel_path, 256).to_owned(),
            start_line: start_line.max(1),
            line_count: line_count.clamp(1, 240),
            pos: pose.pos,
            euler_ypr: pose.euler_ypr,
            scale: sanitize_finite(scale, 0.45).clamp(0.05, 20.0),
            color: sanitize_color(color),
            accent: sanitize_color(accent),
        });
    });
}

/// Mount a live 3D gallery arc showing the actual running source code and live call telemetry
/// of every resident program currently loaded inside Stage. No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_live_plugins_arc(
    h: Host<LiveCtx>,
    center_x: f32,
    center_y: f32,
    center_z: f32,
    radius: f32,
    start_yaw: f32,
    arc_span: f32,
    scale: f32,
    lines_per_page: u32,
    max_pages_per_plugin: u32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        c.world.plugin_arc = Some(WorldPluginArc {
            center: sanitize_world_pos([center_x, center_y, center_z], [0.0, 12.0, 0.0]),
            radius: sanitize_finite(radius, 95.0).clamp(10.0, 5000.0),
            start_yaw: sanitize_finite(start_yaw, 0.35),
            arc_span: sanitize_finite(arc_span, 1.4)
                .clamp(-core::f32::consts::TAU, core::f32::consts::TAU),
            scale: sanitize_finite(scale, 0.42).clamp(0.05, 10.0),
            lines_per_page: lines_per_page.clamp(16, 160),
            max_pages_per_plugin: max_pages_per_plugin.clamp(1, 12),
        });
    });
}

/// Update group `gid`'s 3D pose, per-axis scale, tint RGBA, and blend factor at full frame rate.
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_group_pose(
    h: Host<LiveCtx>,
    gid: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    tint: [f32; 4],
    blend: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.group_updates.len() >= MAX_WORLD_GROUP_UPDATES {
            return;
        }
        let pose = WorldPose::from_raw(x, y, z, yaw, pitch, roll);
        c.world.group_updates.push(WorldGroupUpdate {
            gid,
            pos: pose.pos,
            euler_ypr: pose.euler_ypr,
            scale: [
                sanitize_finite(sx, 1.0).clamp(0.001, 500.0),
                sanitize_finite(sy, 1.0).clamp(0.001, 500.0),
                sanitize_finite(sz, 1.0).clamp(0.001, 500.0),
            ],
            tint: sanitize_color(tint),
            blend: sanitize_finite(blend, 1.0).clamp(0.0, 1.0),
        });
    });
}

/// Emit a 3D cube mesh into the live glyph field pass (`lit = false` renders emissive/unlit).
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_cube(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    z: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    color: [f32; 4],
    lit: bool,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.cubes.len() >= MAX_WORLD_MESHES {
            return;
        }
        let pose = WorldPose::from_raw(x, y, z, yaw, pitch, roll);
        c.world.cubes.push(pose.into_mesh([sx, sy, sz], color, lit));
    });
}

/// Emit a 3D quad mesh (XY plane facing `+Z`) into the live glyph field pass.
/// No-op outside `HookKind::World`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn world_quad(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    z: f32,
    sx: f32,
    sy: f32,
    sz: f32,
    yaw: f32,
    pitch: f32,
    roll: f32,
    color: [f32; 4],
    lit: bool,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::World {
            return;
        }
        c.world.active = true;
        if c.world.quads.len() >= MAX_WORLD_MESHES {
            return;
        }
        let pose = WorldPose::from_raw(x, y, z, yaw, pitch, roll);
        c.world.quads.push(pose.into_mesh([sx, sy, sz], color, lit));
    });
}
