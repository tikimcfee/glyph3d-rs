//! Live 3D Glyph Field World host (`WorldFieldHost`) rendered directly into Stage's
//! swapchain / offscreen capture targets behind Stage's floating windows and HUD.
//!
//! Zero container windows, zero extra copies: when the active exclusive `world` owner
//! runs in Phase 3b against `Host<LiveCtx>`, `WorldFieldHost` drives a native `glyph-engine`
//! [`GlyphScene`] + [`SceneRenderer`] directly on Stage's [`GpuContext`], then Stage
//! composites its windows and HUD right on top via `StageCompositor::render_over_background`.
//! When no active `world` owner remains (disabled, muted, unloaded, or faulted),
//! [`WorldFieldHost::clear_active`] performs immediate automatic teardown.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glam::Vec2;
use winit::keyboard::KeyCode;

use glyph_engine::scene::FrameTarget;
use glyph_engine::world::{
    build_repo_world_scene, build_world_blocks_scene, load_default_world_atlas,
    world_mesh_instance, EnvironmentMode, GlyphFieldMode, MeshInstance, WorldBlockSpec,
};
use glyph_engine::{GlyphScene, SceneLike, SceneRenderer};
use glyph_gpu::budget::SlotHome;
use glyph_gpu::gpu::GpuContext;
use glyph_layout::repo::RepoLayoutMode;
use glyph_live_api::{
    HookKind, HostSnapshot, WorldInputSnapshot, WorldOutput, WorldPluginArc, WorldStatsSnapshot,
    WorldTreeFileBlock, WORLD_ENV_OFF, WORLD_LAYOUT_CARREL, WORLD_LAYOUT_LIBRARY,
};
use glyph_wm::OutputId;

use super::StageApp;
use crate::live::runtime::LiveGuestCodeSnapshot;
use crate::live::tree::read_tree_source;
use crate::providers::repo_scene::validate_stage_repo_dir;

#[derive(Clone, Debug, PartialEq, Eq)]
enum WorldSource {
    None,
    Blocks { rev: u64, plugin_rev: u64 },
    Repo { path: PathBuf, layout: u32 },
}

#[derive(Clone, Copy)]
struct AutoSlab {
    cx: f32,
    cy: f32,
    cz: f32,
    yaw: f32,
    width: f32,
    height: f32,
    accent: [f32; 4],
}

const KEY_FWD: u16 = 1 << 0;
const KEY_BACK: u16 = 1 << 1;
const KEY_LEFT: u16 = 1 << 2;
const KEY_RIGHT: u16 = 1 << 3;
const KEY_UP: u16 = 1 << 4;
const KEY_DOWN: u16 = 1 << 5;
const KEY_BOOST: u16 = 1 << 6;

const LOOK_RAD_PER_PX: f32 = 0.0042;

#[derive(Default)]
struct WorldInputState {
    focused: bool,
    look_drag: Option<(OutputId, Vec2)>,
    held_keys: u16,
    look_delta: [f32; 2],
    scroll_delta: f32,
    pending_digit: Option<i32>,
}

/// Host state for Stage's direct 3D Glyph Field World pass.
pub(super) struct WorldFieldHost {
    atlas: Option<Arc<glyph_text::atlas::Atlas>>,
    source: WorldSource,
    scene: Option<GlyphScene>,
    onscreen_renderer: Option<Box<dyn SceneRenderer>>,
    onscreen_format: Option<wgpu::TextureFormat>,
    offscreen_renderer: Option<Box<dyn SceneRenderer>>,
    offscreen_format: Option<wgpu::TextureFormat>,
    last_world_at: Option<Instant>,
    pub(super) wants_tick: bool,
    last_repo_error: Option<(String, u32, String)>,
    auto_slabs: Vec<AutoSlab>,
    input: WorldInputState,
}

impl Default for WorldFieldHost {
    fn default() -> Self {
        Self {
            atlas: None,
            source: WorldSource::None,
            scene: None,
            onscreen_renderer: None,
            onscreen_format: None,
            offscreen_renderer: None,
            offscreen_format: None,
            last_world_at: None,
            wants_tick: false,
            last_repo_error: None,
            auto_slabs: Vec::new(),
            input: WorldInputState::default(),
        }
    }
}

impl WorldFieldHost {
    pub(super) fn is_active(&self) -> bool {
        self.scene.is_some()
    }

    pub(super) fn is_keyboard_focused(&self) -> bool {
        self.scene.is_some() && self.input.focused
    }

    pub(super) fn set_focused(&mut self, focused: bool) {
        self.input.focused = focused && self.scene.is_some();
        if !self.input.focused {
            self.input.held_keys = 0;
            self.input.pending_digit = None;
        }
    }

    pub(super) fn clear_input(&mut self) {
        self.input.focused = false;
        self.input.look_drag = None;
        self.input.held_keys = 0;
        self.input.look_delta = [0.0; 2];
        self.input.scroll_delta = 0.0;
        self.input.pending_digit = None;
    }

    pub(super) fn has_active_input(&self) -> bool {
        self.scene.is_some()
            && (self.input.held_keys != 0
                || self.input.look_drag.is_some()
                || self.input.look_delta != [0.0, 0.0]
                || self.input.scroll_delta != 0.0
                || self.input.pending_digit.is_some())
    }

    pub(super) fn is_dragging_look(&self, output_id: OutputId) -> bool {
        self.input.look_drag.is_some_and(|(o, _)| o == output_id)
    }

    pub(super) fn begin_look_drag(&mut self, output_id: OutputId, pt: Vec2) {
        self.input.focused = true;
        self.input.look_drag = Some((output_id, pt));
    }

    pub(super) fn update_look_drag(&mut self, pt: Vec2) {
        if let Some((_, prev)) = &mut self.input.look_drag {
            let d = pt - *prev;
            *prev = pt;
            self.input.look_delta[0] += d.x * LOOK_RAD_PER_PX;
            self.input.look_delta[1] += d.y * LOOK_RAD_PER_PX;
        }
    }

    pub(super) fn end_look_drag(&mut self, output_id: OutputId) -> bool {
        if self.input.look_drag.is_some_and(|(o, _)| o == output_id) {
            self.input.look_drag = None;
            true
        } else {
            false
        }
    }

    pub(super) fn push_scroll(&mut self, dy: f32) {
        if dy.is_finite() {
            self.input.scroll_delta += dy;
        }
    }

    /// Consume one first-person flight key event when world owns keyboard focus.
    /// Returns `true` if handled so it never leaks into a background terminal.
    pub(super) fn handle_key(&mut self, code: KeyCode, pressed: bool) -> bool {
        let bit = match code {
            KeyCode::KeyW | KeyCode::ArrowUp => Some(KEY_FWD),
            KeyCode::KeyS | KeyCode::ArrowDown => Some(KEY_BACK),
            KeyCode::KeyA | KeyCode::ArrowLeft => Some(KEY_LEFT),
            KeyCode::KeyD | KeyCode::ArrowRight => Some(KEY_RIGHT),
            KeyCode::Space | KeyCode::KeyE => Some(KEY_UP),
            KeyCode::KeyQ | KeyCode::KeyC => Some(KEY_DOWN),
            KeyCode::ShiftLeft | KeyCode::ShiftRight => Some(KEY_BOOST),
            _ => None,
        };
        if let Some(mask) = bit {
            if pressed {
                self.input.held_keys |= mask;
            } else {
                self.input.held_keys &= !mask;
            }
            return true;
        }
        let digit = match code {
            KeyCode::Digit0 => Some(0),
            KeyCode::Digit1 => Some(1),
            KeyCode::Digit2 => Some(2),
            KeyCode::Digit3 => Some(3),
            KeyCode::Digit4 => Some(4),
            KeyCode::Digit5 => Some(5),
            KeyCode::Digit6 => Some(6),
            KeyCode::Digit7 => Some(7),
            KeyCode::Digit8 => Some(8),
            KeyCode::Digit9 => Some(9),
            _ => None,
        };
        if let Some(d) = digit {
            if pressed {
                self.input.pending_digit = Some(d);
            }
            return true;
        }
        false
    }

    pub(super) fn peek_frame_input(&self) -> WorldInputSnapshot {
        let k = self.input.held_keys;
        let right = (if k & KEY_RIGHT != 0 { 1.0 } else { 0.0 })
            - (if k & KEY_LEFT != 0 { 1.0 } else { 0.0 });
        let up =
            (if k & KEY_UP != 0 { 1.0 } else { 0.0 }) - (if k & KEY_DOWN != 0 { 1.0 } else { 0.0 });
        let fwd = (if k & KEY_FWD != 0 { 1.0 } else { 0.0 })
            - (if k & KEY_BACK != 0 { 1.0 } else { 0.0 });
        WorldInputSnapshot {
            move_axes: [right, up, fwd],
            boost: (k & KEY_BOOST) != 0,
            look: self.input.look_delta,
            scroll: self.input.scroll_delta,
            focused: self.input.focused,
            digit: self.input.pending_digit.unwrap_or(-1),
        }
    }

    pub(super) fn take_frame_input(&mut self) -> WorldInputSnapshot {
        let snap = self.peek_frame_input();
        self.input.look_delta = [0.0; 2];
        self.input.scroll_delta = 0.0;
        self.input.pending_digit = None;
        snap
    }

    pub(super) fn clear_active(&mut self) {
        if self.scene.is_some() || self.source != WorldSource::None {
            self.source = WorldSource::None;
            self.scene = None;
            self.onscreen_renderer = None;
            self.onscreen_format = None;
            self.offscreen_renderer = None;
            self.offscreen_format = None;
        }
        self.wants_tick = false;
        self.last_world_at = None;
        self.auto_slabs.clear();
        self.clear_input();
    }

    fn ensure_atlas(&mut self) -> Arc<glyph_text::atlas::Atlas> {
        self.atlas
            .get_or_insert_with(load_default_world_atlas)
            .clone()
    }

    pub(super) fn stats_snapshot(
        &self,
        live_plugin_count: u32,
        live_plugin_rev: u64,
    ) -> WorldStatsSnapshot {
        let rev = match self.source {
            WorldSource::Blocks { rev, .. } => rev,
            _ => 0,
        };
        match &self.scene {
            Some(s) => WorldStatsSnapshot {
                active_glyphs: s.instance_count(),
                active_groups: u32::try_from(s.group_count()).unwrap_or(u32::MAX),
                scene_center: s.scene_center(),
                scene_fit: s.fit_distance(),
                active_revision: rev,
                live_plugin_count,
                live_plugin_rev,
            },
            None => WorldStatsSnapshot {
                active_glyphs: 0,
                active_groups: 0,
                scene_center: [0.0; 3],
                scene_fit: 300.0,
                active_revision: 0,
                live_plugin_count,
                live_plugin_rev,
            },
        }
    }

    pub(super) fn take_dt(&mut self) -> f32 {
        let now = Instant::now();
        let dt = self
            .last_world_at
            .map_or(0.0, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.0, 0.25);
        self.last_world_at = Some(now);
        dt
    }

    fn apply_output(
        &mut self,
        gpu: Option<&GpuContext>,
        output: WorldOutput,
        plugin_rev: u64,
        live_plugins: impl FnOnce() -> Vec<LiveGuestCodeSnapshot>,
    ) -> Option<String> {
        let mut diag_err: Option<String> = None;

        if let Some(repo) = output.repo_mount {
            let raw_path = PathBuf::from(&repo.path);
            let canon = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
            let desired = WorldSource::Repo {
                path: canon.clone(),
                layout: repo.layout,
            };
            if self.source != desired {
                let already_failed = self
                    .last_repo_error
                    .as_ref()
                    .is_some_and(|(p, l, _)| p == &repo.path && *l == repo.layout);
                if !already_failed {
                    match validate_stage_repo_dir(Path::new(&canon)) {
                        Ok(_) => {
                            let atlas = self.ensure_atlas();
                            let layout_mode = match repo.layout {
                                WORLD_LAYOUT_CARREL => RepoLayoutMode::Carrel,
                                WORLD_LAYOUT_LIBRARY => RepoLayoutMode::Library,
                                _ => RepoLayoutMode::Shelf,
                            };
                            let home = gpu.map(SlotHome::of);
                            match build_repo_world_scene(
                                atlas,
                                &canon,
                                layout_mode,
                                GlyphFieldMode::Derived,
                                home.as_ref(),
                            ) {
                                Ok(scene) => {
                                    self.scene = Some(scene);
                                    self.source = desired;
                                    self.auto_slabs.clear();
                                    self.onscreen_renderer = None;
                                    self.onscreen_format = None;
                                    self.offscreen_renderer = None;
                                    self.offscreen_format = None;
                                    self.last_repo_error = None;
                                }
                                Err(err) => {
                                    self.last_repo_error =
                                        Some((repo.path.clone(), repo.layout, err.clone()));
                                    diag_err = Some(format!("world repo mount failed: {err}"));
                                }
                            }
                        }
                        Err(err) => {
                            self.last_repo_error =
                                Some((repo.path.clone(), repo.layout, err.clone()));
                            diag_err = Some(format!("world repo refused: {err}"));
                        }
                    }
                }
            }
        } else {
            let track_plugin_rev = if output.plugin_arc.is_some() {
                plugin_rev
            } else {
                0
            };
            let desired_rev = output.blocks_revision.unwrap_or_else(|| {
                if output.blocks.is_empty()
                    && output.tree_files.is_empty()
                    && output.plugin_arc.is_none()
                {
                    0
                } else {
                    1
                }
            });
            let desired = WorldSource::Blocks {
                rev: desired_rev,
                plugin_rev: track_plugin_rev,
            };
            let needs_build = self.scene.is_none() || self.source != desired;
            if needs_build {
                let atlas = self.ensure_atlas();
                let mut specs: Vec<WorldBlockSpec> = output
                    .blocks
                    .into_iter()
                    .map(|b| WorldBlockSpec {
                        name: b.name,
                        text: b.text,
                        pos: b.pos,
                        euler_ypr: b.euler_ypr,
                        scale: b.scale,
                        color: b.color,
                        blend: b.blend,
                    })
                    .collect();
                let mut auto_slabs = Vec::new();
                append_tree_file_blocks(&output.tree_files, &mut specs, &mut auto_slabs);
                if let Some(arc) = output.plugin_arc {
                    let snaps = live_plugins();
                    append_live_plugin_arc(arc, &snaps, &mut specs, &mut auto_slabs);
                }
                let scene = build_world_blocks_scene(atlas, &specs, GlyphFieldMode::Derived);
                self.scene = Some(scene);
                self.source = desired;
                self.auto_slabs = auto_slabs;
                self.onscreen_renderer = None;
                self.onscreen_format = None;
                self.offscreen_renderer = None;
                self.offscreen_format = None;
                self.last_repo_error = None;
            }
        }

        if let Some(scene) = self.scene.as_mut() {
            if let Some(clear) = output.clear_color {
                scene.set_clear_color(Some(clear));
            }
            if let Some((mode, ground_y)) = output.environment {
                let env_mode = if mode == WORLD_ENV_OFF {
                    EnvironmentMode::Off
                } else {
                    EnvironmentMode::Ground
                };
                scene.set_environment(env_mode, ground_y);
            }
            if let Some(cam) = output.camera {
                scene.set_world_camera(cam.eye, cam.yaw, cam.pitch);
            }
            for u in output.group_updates {
                scene.set_group_transform(u.gid, u.pos, u.euler_ypr, u.scale, u.tint, u.blend);
            }
            let quads = output
                .quads
                .iter()
                .map(|m| world_mesh_instance(m.pos, m.euler_ypr, m.scale, m.color, m.lit))
                .collect();
            let mut cubes: Vec<MeshInstance> = output
                .cubes
                .iter()
                .map(|m| world_mesh_instance(m.pos, m.euler_ypr, m.scale, m.color, m.lit))
                .collect();
            for slab in &self.auto_slabs {
                push_auto_slab_cubes(&mut cubes, *slab);
            }
            scene.set_custom_meshes(quads, cubes);
        }

        diag_err
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors glyph_engine::scene::FrameTarget components for direct zero-copy pass"
    )]
    pub(super) fn render_into(
        &mut self,
        gpu: &GpuContext,
        color_texture: &wgpu::Texture,
        color_view: &wgpu::TextureView,
        depth_view: &wgpu::TextureView,
        color_format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        elapsed: f32,
        offscreen: bool,
    ) -> bool {
        let Some(scene) = self.scene.as_mut() else {
            return false;
        };
        if width == 0 || height == 0 {
            return false;
        }
        scene.set_viewport(width, height);
        let (renderer_slot, fmt_slot) = if offscreen {
            (&mut self.offscreen_renderer, &mut self.offscreen_format)
        } else {
            (&mut self.onscreen_renderer, &mut self.onscreen_format)
        };
        if renderer_slot.is_none() || *fmt_slot != Some(color_format) {
            *renderer_slot = Some(scene.make_renderer(gpu, color_format));
            *fmt_slot = Some(color_format);
        }
        let Some(renderer) = renderer_slot.as_mut() else {
            return false;
        };

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("stage-live-world-field"),
            });
        let target = FrameTarget {
            color_view,
            color_texture,
            color_format,
            depth_view,
            width,
            height,
        };
        renderer.render(gpu, &mut encoder, &target, scene, elapsed);
        gpu.queue.submit(std::iter::once(encoder.finish()));
        true
    }
}

impl StageApp {
    /// Phase 3b: invoke the single exclusive `world` owner and sync Stage's direct 3D Glyph
    /// Field World. When no active `world` owner exists (disabled, muted, unloaded, or faulted),
    /// immediately tears down `world_field` with zero sticky state.
    pub(super) fn sync_live_world(
        &mut self,
        output_id: OutputId,
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) -> bool {
        if !self.live.has_active_hook(HookKind::World) {
            self.world_field.clear_active();
            return false;
        }
        let Some(frame_snapshot) = frame_snapshot else {
            self.world_field.clear_active();
            return false;
        };
        let dt_s = self.world_field.take_dt();
        let mut snap = (*frame_snapshot).clone();
        snap.dt_s = dt_s;
        snap.world_input = self.world_field.take_frame_input();
        let plugin_rev = snap.world_stats.live_plugin_rev;
        let _ = output_id;

        let pass = self.live.run_world(Arc::new(snap));
        self.push_deferred_live_effects(pass.deferred_effects);
        self.world_field.wants_tick = pass.wants_tick;
        if self.live_wants_tick() {
            self.screens.mark_redraw_all();
        }
        let Some(output) = pass.output else {
            self.world_field.clear_active();
            return false;
        };
        let live_ref = &self.live;
        if let Some(err) =
            self.world_field
                .apply_output(self.gpu.as_ref(), output, plugin_rev, || {
                    live_ref.guest_code_snapshots()
                })
        {
            self.diagnostics.record("warn", "world", err);
        }
        self.world_field.is_active()
    }
}

const CODE_MAX_COLS: usize = 88;
const SLAB_BG: [f32; 4] = [0.060, 0.076, 0.112, 0.98];
const SLAB_PLINTH: [f32; 4] = [0.105, 0.132, 0.190, 0.98];

fn clip_code_line(line: &str, max_cols: usize) -> String {
    let clean = line.replace('\t', "    ");
    if clean.chars().count() <= max_cols {
        clean
    } else {
        let mut s: String = clean.chars().take(max_cols.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn format_numbered_code(
    header: &str,
    lines: &[&str],
    first_line_no: usize,
) -> (String, usize, usize) {
    let mut out = String::with_capacity(header.len() + lines.len() * 64);
    out.push_str(header);
    out.push('\n');
    let mut total_lines = header.lines().count();
    let mut max_cols = header
        .lines()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(40);
    for (idx, line) in lines.iter().enumerate() {
        let ln = first_line_no + idx;
        let body = clip_code_line(line, CODE_MAX_COLS);
        let row = format!("{ln:>4} | {body}");
        max_cols = max_cols.max(row.chars().count());
        out.push_str(&row);
        out.push('\n');
        total_lines += 1;
    }
    (out, max_cols, total_lines)
}

struct CodePageSpec {
    name: String,
    text: String,
    max_cols: usize,
    total_lines: usize,
    cx: f32,
    cy: f32,
    cz: f32,
    yaw: f32,
    scale: f32,
    color: [f32; 4],
    accent: [f32; 4],
}

struct RenderedPluginPage {
    name: String,
    text: String,
    max_cols: usize,
    total_lines: usize,
    color: [f32; 4],
    accent: [f32; 4],
}

fn push_code_page(specs: &mut Vec<WorldBlockSpec>, slabs: &mut Vec<AutoSlab>, page: CodePageSpec) {
    let text_w = (page.max_cols.clamp(36, CODE_MAX_COLS + 8) as f32) * 0.64 * page.scale;
    let text_h = (page.total_lines.max(12) as f32) * 1.38 * page.scale;
    let half_w = text_w * 0.5;
    let front_off = 0.45;
    let x = page.cx - page.yaw.cos() * half_w + page.yaw.sin() * front_off;
    let y = page.cy + text_h * 0.5 + 0.35;
    let z = page.cz + page.yaw.sin() * half_w + page.yaw.cos() * front_off;
    specs.push(WorldBlockSpec {
        name: page.name,
        text: page.text,
        pos: [x, y, z],
        euler_ypr: [page.yaw, 0.0, 0.0],
        scale: [page.scale, page.scale, page.scale],
        color: page.color,
        blend: 1.0,
    });
    slabs.push(AutoSlab {
        cx: page.cx,
        cy: page.cy,
        cz: page.cz,
        yaw: page.yaw,
        width: text_w + 3.6,
        height: text_h + 3.6,
        accent: page.accent,
    });
}

fn append_tree_file_blocks(
    tree_files: &[WorldTreeFileBlock],
    specs: &mut Vec<WorldBlockSpec>,
    slabs: &mut Vec<AutoSlab>,
) {
    for (idx, tf) in tree_files.iter().enumerate() {
        let (text, max_cols, total_lines) = match read_tree_source(&tf.rel_path) {
            Ok(src) => {
                let all_lines: Vec<&str> = src.lines().collect();
                let start0 = (tf.start_line as usize)
                    .saturating_sub(1)
                    .min(all_lines.len());
                let end0 = (start0 + tf.line_count as usize).min(all_lines.len());
                let header = format!(
                    "// STAGE TREE · {}  [L{}–{} of {}]\n================================================================================",
                    tf.rel_path,
                    start0 + 1,
                    end0,
                    all_lines.len()
                );
                format_numbered_code(&header, &all_lines[start0..end0], start0 + 1)
            }
            Err(err) => {
                let msg = format!("// STAGE TREE · {}\n// unavailable: {err}\n", tf.rel_path);
                (msg, 64, 4)
            }
        };
        push_code_page(
            specs,
            slabs,
            CodePageSpec {
                name: format!("tree_{idx:02}_{}", tf.rel_path),
                text,
                max_cols,
                total_lines,
                cx: tf.pos[0],
                cy: tf.pos[1],
                cz: tf.pos[2],
                yaw: tf.euler_ypr[0],
                scale: tf.scale,
                color: tf.color,
                accent: tf.accent,
            },
        );
    }
}

fn append_live_plugin_arc(
    arc: WorldPluginArc,
    snaps: &[LiveGuestCodeSnapshot],
    specs: &mut Vec<WorldBlockSpec>,
    slabs: &mut Vec<AutoSlab>,
) {
    const PALETTE: [[f32; 4]; 4] = [
        [0.20, 0.85, 0.62, 1.0], // Emerald
        [0.22, 0.85, 1.00, 1.0], // Cyan
        [0.65, 0.55, 0.98, 1.0], // Violet
        [0.98, 0.75, 0.14, 1.0], // Amber
    ];
    let per_page = arc.lines_per_page.max(20) as usize;
    let max_pages = arc.max_pages_per_plugin.max(1) as usize;

    // Collect every rendered code page first so they distribute evenly along the 3D gallery arc.
    let mut pages: Vec<RenderedPluginPage> = Vec::new();
    for (pidx, snap) in snaps.iter().enumerate() {
        let accent = if snap.faulted {
            [0.96, 0.44, 0.34, 1.0]
        } else {
            PALETTE[pidx % PALETTE.len()]
        };
        let text_col = [0.91, 0.95, 0.98, 1.0];
        let all_lines: Vec<&str> = snap.source.lines().collect();
        let hooks_str = if snap.hooks.is_empty() {
            "none".to_owned()
        } else {
            snap.hooks.join(", ")
        };
        let state_tag = if snap.has_state {
            "Box<State>"
        } else {
            "stateless"
        };
        let status_tag = if snap.faulted {
            format!(
                "FAULTED ({})",
                snap.last_error.as_deref().unwrap_or("error")
            )
        } else if !snap.enabled {
            "PAUSED".to_owned()
        } else {
            "LIVE".to_owned()
        };
        let stat = |k: HookKind| snap.hook_stats.get(&k).copied().unwrap_or_default();
        let world_st = stat(HookKind::World);
        let hud_st = stat(HookKind::Hud);
        let arr_st = stat(HookKind::Arrange);
        let ev_st = stat(HookKind::Event);

        // Page 0 carries live call telemetry + recent call trace + opening written Rust code.
        let mut hdr = format!(
            "// LIVE PROGRAM · {}.rs  [{} · gen {} · {:.1} ms]\n\
             // HOOKS: [{}]  ·  STATE: {}  ·  LINES: {}\n\
             // CALLS: world={} ({} fuel) · hud={} ({} fuel) · arrange={} · events={}\n\
             // RECENT CALL STACK / EVENTS:\n",
            snap.name,
            status_tag,
            snap.gen,
            snap.compile_ms,
            hooks_str,
            state_tag,
            all_lines.len(),
            world_st.calls,
            world_st.last_fuel,
            hud_st.calls,
            hud_st.last_fuel,
            arr_st.calls,
            ev_st.calls,
        );
        if snap.recent_calls.is_empty() {
            hdr.push_str("//   (running continuous hooks)\n");
        } else {
            for line in snap.recent_calls.iter().rev().take(4) {
                hdr.push_str(&format!("//   -> {}\n", clip_code_line(line, 76)));
            }
        }
        hdr.push_str(
            "================================================================================",
        );

        let hdr_lines = hdr.lines().count();
        let page0_code_lines = per_page.saturating_sub(hdr_lines).max(16);
        let first_end = page0_code_lines.min(all_lines.len());
        let (t0, mc0, tl0) = format_numbered_code(&hdr, &all_lines[..first_end], 1);
        pages.push(RenderedPluginPage {
            name: format!("plugin_{}_p0.rs", snap.name),
            text: t0,
            max_cols: mc0,
            total_lines: tl0,
            color: text_col,
            accent,
        });

        let mut cursor = first_end;
        let mut pno = 1usize;
        while cursor < all_lines.len() && pno < max_pages {
            let next_end = (cursor + per_page).min(all_lines.len());
            let page_hdr = format!(
                "// LIVE PLUGIN · {}.rs  [gen {} · page {} · L{}–{} of {}]\n================================================================================",
                snap.name,
                snap.gen,
                pno + 1,
                cursor + 1,
                next_end,
                all_lines.len()
            );
            let (tp, mcp, tlp) =
                format_numbered_code(&page_hdr, &all_lines[cursor..next_end], cursor + 1);
            pages.push(RenderedPluginPage {
                name: format!("plugin_{}_p{pno}.rs", snap.name),
                text: tp,
                max_cols: mcp,
                total_lines: tlp,
                color: text_col,
                accent,
            });
            cursor = next_end;
            pno += 1;
        }
    }

    let n = pages.len();
    if n == 0 {
        return;
    }
    for (i, page) in pages.into_iter().enumerate() {
        let frac = if n == 1 {
            0.5
        } else {
            i as f32 / (n - 1) as f32
        };
        let angle = arc.start_yaw + frac * arc.arc_span;
        // Position on circle around `arc.center`, facing inward toward `arc.center`.
        let cx = arc.center[0] + angle.sin() * arc.radius;
        let cz = arc.center[2] - angle.cos() * arc.radius;
        // Local +Z of a slab rotated by `yaw` is `(sin(yaw), 0, cos(yaw))`.
        // Pointing inward toward center means `(-sin(angle), 0, +cos(angle))` => `yaw = -angle`.
        let yaw = -angle;
        push_code_page(
            specs,
            slabs,
            CodePageSpec {
                name: page.name,
                text: page.text,
                max_cols: page.max_cols,
                total_lines: page.total_lines,
                cx,
                cy: arc.center[1],
                cz,
                yaw,
                scale: arc.scale,
                color: page.color,
                accent: page.accent,
            },
        );
    }
}

fn push_auto_slab_cubes(cubes: &mut Vec<MeshInstance>, s: AutoSlab) {
    let bx = s.cx - s.yaw.sin() * 0.9;
    let bz = s.cz - s.yaw.cos() * 0.9;
    cubes.push(world_mesh_instance(
        [bx, s.cy, bz],
        [s.yaw, 0.0, 0.0],
        [s.width, s.height, 1.1],
        SLAB_BG,
        true,
    ));
    // Glowing neon crown bar
    cubes.push(world_mesh_instance(
        [bx, s.cy + s.height * 0.5 + 0.35, bz],
        [s.yaw, 0.0, 0.0],
        [s.width + 0.6, 0.55, 1.5],
        s.accent,
        false,
    ));
    // Base accent rail
    cubes.push(world_mesh_instance(
        [bx, s.cy - s.height * 0.5 - 0.22, bz],
        [s.yaw, 0.0, 0.0],
        [s.width + 0.3, 0.28, 1.3],
        [s.accent[0], s.accent[1], s.accent[2], 0.72],
        false,
    ));
    // Plinth resting cleanly toward the floor grid
    cubes.push(world_mesh_instance(
        [bx, s.cy - s.height * 0.5 - 1.15, bz],
        [s.yaw, 0.0, 0.0],
        [s.width + 1.6, 1.4, 2.6],
        SLAB_PLINTH,
        true,
    ));
}
