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
use std::sync::{Arc, Mutex};
use std::time::Instant;

use glam::Vec2;
use winit::keyboard::KeyCode;

use glyph_engine::glyph_scene::GlyphRenderer;
use glyph_engine::repo::try_load_repo_from_prefetched_with_atlas;
use glyph_engine::scene::FrameTarget;
use glyph_engine::world::{
    build_world_blocks_scene, build_world_blocks_scene_shared, load_default_world_atlas,
    world_mesh_instance, EnvironmentMode, GlyphFieldMode, MeshInstance, WorldBlockSpec,
};
use glyph_engine::{repo_family_id, CameraMode, GlyphScene, SceneLike, SceneRenderer};
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::budget::SlotHome;
use glyph_gpu::gpu::GpuContext;
use glyph_layout::layout::GlyphArena;
use glyph_layout::repo::{RepoLayoutMode, RepoParams, Strategy};
use glyph_live_api::{
    HookKind, HostSnapshot, WorldInputSnapshot, WorldOutput, WorldPluginArc, WorldStatsSnapshot,
    WorldTreeFileBlock, WORLD_ENV_OFF, WORLD_LAYOUT_CARREL, WORLD_LAYOUT_LIBRARY,
};
use glyph_text::SharedGlyphAtlas;
use glyph_wm::OutputId;

use super::StageApp;
use crate::live::runtime::LiveGuestCodeSnapshot;
use crate::live::tree::read_tree_source;
use crate::providers::repo_scene::walk_stage_repo;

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

/// Shared GPU glyph pipeline cache + `@group(1)` atlas owned by `StageApp` and shared across
/// `StageCompositor`, `WorldFieldHost`, and every `Scene3DProvider`.
#[derive(Clone)]
pub(super) struct SharedGlyphResources {
    pub(super) pipelines: Arc<Mutex<DerivedPipelines>>,
    pub(super) atlas: Arc<Mutex<SharedGlyphAtlas>>,
}

/// Host state for Stage's direct 3D Glyph Field World pass.
pub(super) struct WorldFieldHost {
    shared: Option<SharedGlyphResources>,
    source: WorldSource,
    scene: Option<GlyphScene>,
    /// Single unified `GlyphRenderer` caching composite pipelines per target `TextureFormat`,
    /// serving both onscreen swapchain passes and offscreen `stagectl shot` captures with zero
    /// duplicate atlas uploads.
    renderer: Option<GlyphRenderer>,
    last_world_at: Option<Instant>,
    pub(super) wants_tick: bool,
    last_repo_error: Option<(String, u32, String)>,
    auto_slabs: Vec<AutoSlab>,
    input: WorldInputState,
}

impl Default for WorldFieldHost {
    fn default() -> Self {
        Self {
            shared: None,
            source: WorldSource::None,
            scene: None,
            renderer: None,
            last_world_at: None,
            wants_tick: false,
            last_repo_error: None,
            auto_slabs: Vec::new(),
            input: WorldInputState::default(),
        }
    }
}

impl WorldFieldHost {
    /// Bind Stage's single shared [`DerivedPipelines`] and [`SharedGlyphAtlas`] so every world
    /// scene and its [`GlyphRenderer`] share the compositor's atlas with zero duplicate uploads.
    pub(super) fn bind_shared(
        &mut self,
        pipelines: Arc<Mutex<DerivedPipelines>>,
        atlas: Arc<Mutex<SharedGlyphAtlas>>,
    ) {
        self.shared = Some(SharedGlyphResources { pipelines, atlas });
    }

    pub(super) fn has_shared(&self) -> bool {
        self.shared.is_some()
    }

    /// Invalidate cached world scene & renderer after `SharedGlyphAtlas::replace_font_atlas`
    /// (e.g. a live `compose.font_weight` reload) so the next `sync_live_world` rebuilds glyphs
    /// against the fresh `FontAtlas` without losing camera focus or input state.
    pub(super) fn invalidate_for_atlas_reload(&mut self) {
        self.source = WorldSource::None;
        self.scene = None;
        self.renderer = None;
        self.last_repo_error = None;
    }

    #[cfg(test)]
    pub(super) fn shared_atlas(&self) -> Option<&Arc<Mutex<SharedGlyphAtlas>>> {
        self.shared.as_ref().map(|s| &s.atlas)
    }

    #[cfg(test)]
    pub(super) fn shared_pipelines(&self) -> Option<&Arc<Mutex<DerivedPipelines>>> {
        self.shared.as_ref().map(|s| &s.pipelines)
    }

    #[cfg(test)]
    pub(super) fn renderer_shared_atlas(&self) -> Option<&Arc<Mutex<SharedGlyphAtlas>>> {
        self.renderer.as_ref().map(GlyphRenderer::shared_atlas)
    }

    #[cfg(test)]
    pub(super) fn renderer_shared_pipelines(&self) -> Option<&Arc<Mutex<DerivedPipelines>>> {
        self.renderer.as_ref().map(GlyphRenderer::shared_pipelines)
    }

    #[cfg(test)]
    pub(super) fn renderer_composite_pipeline_count(&self) -> usize {
        self.renderer
            .as_ref()
            .map_or(0, GlyphRenderer::composite_pipeline_count)
    }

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
            self.renderer = None;
        }
        self.wants_tick = false;
        self.last_world_at = None;
        self.auto_slabs.clear();
        self.clear_input();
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
                    let layout_mode = match repo.layout {
                        WORLD_LAYOUT_CARREL => RepoLayoutMode::Carrel,
                        WORLD_LAYOUT_LIBRARY => RepoLayoutMode::Library,
                        _ => RepoLayoutMode::Shelf,
                    };
                    let field_mode = GlyphFieldMode::Derived;
                    let params = RepoParams {
                        field_mode,
                        layout_mode,
                        ..Default::default()
                    };
                    match walk_stage_repo(Path::new(&canon), params) {
                        Ok((walked_dir, prefetched)) => {
                            let home = gpu.map(SlotHome::of);
                            let built: Result<GlyphScene, String> = match &self.shared {
                                Some(shared) => {
                                    let loaded: Result<_, String> = {
                                        let mut atlas =
                                            shared.atlas.lock().unwrap_or_else(|e| e.into_inner());
                                        let family = repo_family_id(atlas.font_atlas());
                                        let emoji = atlas.emoji_source().cloned();
                                        try_load_repo_from_prefetched_with_atlas(
                                            &walked_dir,
                                            prefetched,
                                            &params,
                                            Strategy::Hyper,
                                            home.as_ref(),
                                            GlyphArena::new(),
                                            None,
                                            atlas.font_atlas_mut(),
                                            family,
                                            emoji.as_deref().map(|s| s.index()),
                                        )
                                        .map(|load| {
                                            let trie = Arc::clone(&load.trie);
                                            let slot_ink = load
                                                .needs_slot_ink()
                                                .then(|| atlas.slot_ink_table());
                                            let staged = load.into_staged(
                                                None,
                                                slot_ink.as_deref().unwrap_or(&[]),
                                            );
                                            (staged, trie)
                                        })
                                    };
                                    loaded.map(|(staged, trie)| {
                                        let mut scene = GlyphScene::new_shared(
                                            Arc::clone(&shared.pipelines),
                                            Arc::clone(&shared.atlas),
                                            trie,
                                            staged,
                                            CameraMode::Fly,
                                            true,
                                            field_mode,
                                        );
                                        scene.set_environment(EnvironmentMode::Ground, None);
                                        scene
                                    })
                                }
                                None => {
                                    let mut atlas = load_default_world_atlas();
                                    let emoji = atlas.emoji_source.clone();
                                    try_load_repo_from_prefetched_with_atlas(
                                        &walked_dir,
                                        prefetched,
                                        &params,
                                        Strategy::Hyper,
                                        home.as_ref(),
                                        GlyphArena::new(),
                                        None,
                                        &mut atlas.font_atlas,
                                        atlas.family,
                                        emoji.as_deref().map(|s| s.index()),
                                    )
                                    .map(|load| {
                                        let slot_ink =
                                            load.needs_slot_ink().then(|| atlas.slot_ink_table());
                                        let staged = load
                                            .into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
                                        let mut scene = GlyphScene::new(
                                            atlas,
                                            staged,
                                            CameraMode::Fly,
                                            true,
                                            field_mode,
                                        );
                                        scene.set_environment(EnvironmentMode::Ground, None);
                                        scene
                                    })
                                }
                            };
                            match built {
                                Ok(scene) => {
                                    self.scene = Some(scene);
                                    self.source = desired;
                                    self.auto_slabs.clear();
                                    self.renderer = None;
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
                let scene = match &self.shared {
                    Some(shared) => build_world_blocks_scene_shared(
                        Arc::clone(&shared.pipelines),
                        Arc::clone(&shared.atlas),
                        &specs,
                        GlyphFieldMode::Derived,
                    ),
                    None => build_world_blocks_scene(
                        load_default_world_atlas(),
                        &specs,
                        GlyphFieldMode::Derived,
                    ),
                };
                self.scene = Some(scene);
                self.source = desired;
                self.auto_slabs = auto_slabs;
                self.renderer = None;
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
    ) -> bool {
        let Some(scene) = self.scene.as_mut() else {
            return false;
        };
        if width == 0 || height == 0 {
            return false;
        }
        scene.set_viewport(width, height);
        if self.renderer.is_none() {
            self.renderer = Some(match &self.shared {
                Some(shared) => GlyphRenderer::new_shared(
                    gpu,
                    color_format,
                    scene,
                    Arc::clone(&shared.pipelines),
                    Arc::clone(&shared.atlas),
                ),
                None => GlyphRenderer::new(gpu, color_format, scene),
            });
        }
        let Some(renderer) = self.renderer.as_mut() else {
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
        if !self.world_field.has_shared() {
            if let (Some(pipelines), Some(atlas)) = (&self.shared_pipelines, &self.shared_atlas) {
                self.world_field
                    .bind_shared(Arc::clone(pipelines), Arc::clone(atlas));
            } else if let Some(comp) = self.compositor.as_ref() {
                self.world_field.bind_shared(
                    Arc::clone(comp.shared_pipelines()),
                    Arc::clone(comp.shared_atlas()),
                );
            }
        }
        let dt_s = self.world_field.take_dt();
        let mut snap = (*frame_snapshot).clone();
        snap.dt_s = dt_s;
        snap.world_input = self.world_field.take_frame_input();
        let plugin_rev = snap.world_stats.live_plugin_rev;
        let _ = output_id;

        let pass = self.live.run_world(Arc::new(snap));
        self.push_deferred_live_effects(pass.deferred_effects);
        self.world_field.wants_tick = pass.wants_tick;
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
    glyph_ui::truncate_with_ellipsis(&clean, max_cols).into_owned()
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
        .map(glyph_ui::display_width)
        .max()
        .unwrap_or(40);
    for (idx, line) in lines.iter().enumerate() {
        let ln = first_line_no + idx;
        let body = clip_code_line(line, CODE_MAX_COLS);
        let row = format!("{ln:>4} | {body}");
        max_cols = max_cols.max(glyph_ui::display_width(&row));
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

#[cfg(test)]
mod tests {
    use glyph_compose::{ComposeFrame, StageCompositor, WindowContent, WindowDraw};
    use glyph_live_api::WorldBlock;
    use glyph_wm::{Bounds3D, SurfaceId, Transform3D, WindowId};
    use term_cells::Screen;

    use std::time::Duration;

    use super::*;
    use crate::app::control::tests::test_app;
    use crate::app::tests::{draw_mark_stacks, fill_glyph_atlas, ScratchDir};
    use crate::providers::{HostProvider, Scene3DProvider};
    use crate::screens::default_camera_for_viewport;

    fn make_render_target(
        gpu: &GpuContext,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::TextureView, wgpu::TextureView) {
        let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("world-host-test-color"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = glyph_gpu::create_depth(
            &gpu.device,
            wgpu::TextureFormat::Depth32Float,
            width,
            height,
        );
        (tex, color_view, depth_view)
    }

    fn blocks_output(rev: u64, text: &str) -> WorldOutput {
        let mut out = WorldOutput::default();
        out.blocks.push(WorldBlock {
            name: "block.rs".to_owned(),
            text: text.to_owned(),
            pos: [0.0, 0.0, 0.0],
            euler_ypr: [0.0, 0.0, 0.0],
            scale: [1.0, 1.0, 1.0],
            color: [0.92, 0.95, 0.98, 1.0],
            blend: 1.0,
        });
        out.blocks_revision = Some(rev);
        out
    }

    #[test]
    fn world_code_clip_and_format_measure_display_columns() {
        // 50 wide CJK chars = 100 display columns > CODE_MAX_COLS (88): must clip to <= 88 cols.
        let wide_line = "漢".repeat(50);
        let clipped = clip_code_line(&wide_line, CODE_MAX_COLS);
        assert!(clipped.ends_with('…'));
        assert!(
            glyph_ui::display_width(&clipped) <= CODE_MAX_COLS,
            "clipped wide code line must fit within {CODE_MAX_COLS} cols, got {}",
            glyph_ui::display_width(&clipped)
        );

        // Multi-scalar emoji clusters must never split mid-cluster when clipping.
        let emoji_line = "👨‍👩‍👧👍🏽❤️".repeat(4); // 24 display cols
        let clipped_emoji = clip_code_line(&emoji_line, 9);
        assert_eq!(clipped_emoji, "👨‍👩‍👧👍🏽❤️👨‍👩‍👧…");
        assert_eq!(glyph_ui::display_width(&clipped_emoji), 9);

        let (_out, max_cols, total_lines) =
            format_numbered_code("// テスト header", &["let x = \"日本語🔥\";"], 1);
        assert_eq!(total_lines, 2);
        // "   1 | let x = \"日本語🔥\";" = 16 ASCII + 4 wide (8 cols) + 2 ASCII = 26 cols.
        assert_eq!(max_cols, 26);
    }

    /// A glyph atlas that has run out of room is the host's to rebuild. Rebuilding replaces
    /// the atlas as a font weight change does, so what follows a weight change follows it.
    /// With a repo scene open, which is loaded again each time, it happens at most once a
    /// minute.
    #[test]
    fn gpu_a_full_glyph_atlas_is_rebuilt_by_the_host_and_once_a_minute_under_a_repo_scene() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("full-atlas-host");
        let repo_dir = scratch.0.join("sample-repo");
        std::fs::create_dir_all(repo_dir.join("src")).expect("mkdir sample-repo/src");
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write sample lib.rs");

        let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        // A budget a few frames of new mark stacks fill, with room to spare for a small repo.
        shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_max_rows(64);
        let full = || {
            shared_atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_full()
        };
        let generation = || {
            shared_atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .generation()
        };

        let mut world = WorldFieldHost::default();
        world.bind_shared(Arc::clone(&shared_pipelines), Arc::clone(&shared_atlas));
        assert!(world
            .apply_output(Some(&gpu), blocks_output(1, "fn world() {}"), 0, Vec::new)
            .is_none());
        assert!(world.is_active());

        let mut app = test_app(&scratch.0);
        app.shared_pipelines = Some(Arc::clone(&shared_pipelines));
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        app.world_field = world;
        let mut now = Instant::now();
        let due = |app: &StageApp, at: Instant| {
            app.compositor
                .as_ref()
                .is_some_and(|c| c.atlas_rebuild_due_at(at))
        };
        // The settings as they stand are applied once, and replace nothing.
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);

        // Full, with no repo scene open: frames are asked for, and the next one rebuilds the
        // atlas. The world field, which holds slot numbers of the old one, is told.
        fill_glyph_atlas(&mut app, &gpu, 0);
        let before = generation();
        assert!(due(&app, now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.atlas_rebuild_wants_frames(now));
        // Frames that are asked for and not drawn (every output hidden or covered) bring no
        // rebuild nearer. After a while they are no longer asked for, until one is drawn.
        for turn in 0..crate::app::render::ATLAS_TICKS_WITHOUT_FRAME {
            assert!(app.atlas_rebuild_wants_frames(now), "turn {turn}");
        }
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "frames are asked for without end though none is drawn"
        );
        draw_mark_stacks(&mut app, &gpu, 0, 0);
        assert!(app.atlas_rebuild_wants_frames(now));
        assert!(
            app.sync_text_render_config_with_gpu_at(&gpu, now),
            "a full glyph atlas was not rebuilt"
        );
        let first_rebuilt_at = now;
        assert!(!full() && generation() > before);
        assert!(
            !app.world_field.is_active(),
            "the world field kept the slots of an atlas that is gone"
        );
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));

        // Past `ATLAS_REFILLED_AT_ONCE_SYNCS` (4) light frames so a refill is treated as pending
        // rather than an immediate screen-doesn't-fit refill.
        let fill_pending = |app: &mut StageApp, from: usize| {
            for _ in 0..4 {
                draw_mark_stacks(app, &gpu, 0, 0);
            }
            assert!(!full(), "a small repo and no stacks filled 64 rows");
            fill_glyph_atlas(app, &gpu, from);
            assert!(app
                .compositor
                .as_ref()
                .is_some_and(StageCompositor::atlas_rebuild_pending));
        };

        // Full again within `ATLAS_REBUILD_MIN_INTERVAL` (10 s), no repo scene open: must NOT
        // spin frames while cooling down; instead sleeps cleanly via `atlas_rebuild_deadline`
        // until the 10 s interval elapses.
        now = first_rebuilt_at + Duration::from_secs(1);
        fill_pending(&mut app, 50_000);
        assert!(!due(&app, now));
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "must not ask for frames during ATLAS_REBUILD_MIN_INTERVAL cooldown"
        );
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL)
        );
        let almost_due =
            first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
        assert!(!app.atlas_rebuild_wants_frames(almost_due));
        assert_eq!(
            app.atlas_rebuild_deadline(almost_due),
            Some(first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL)
        );
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, almost_due));
        // Exact 10 s elapsed: due, deadline cleared, wants frames, and rebuilds cleanly.
        now = first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        assert!(due(&app, now));
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        let before = generation();
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);

        // Full and due with a repo scene open: rebuilt as well, and the scene is told (it lays
        // itself out again). The app notes when.
        let repo = Scene3DProvider::open_repo(
            &gpu,
            app.compositor.as_mut().expect("the compositor"),
            SurfaceId(10),
            10,
            &repo_dir,
            Some("3D: sample-repo".to_owned()),
            (256, 192),
        )
        .expect("open a repo scene");
        app.providers
            .insert(SurfaceId(10), HostProvider::Scene3D(Box::new(repo)));
        now += glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        fill_pending(&mut app, 100_000);
        assert!(due(&app, now));
        let before = generation();
        assert!(app.atlas_replaced_under_scene_at.is_none());
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(
            app.sync_text_render_config_with_gpu_at(&gpu, now),
            "a full atlas was left as it was under a repo scene"
        );
        assert!(!full() && generation() > before);
        let replaced_at = app
            .atlas_replaced_under_scene_at
            .expect("when the atlas was replaced under a scene");
        assert_eq!(replaced_at, now);

        // Full again while BOTH `ATLAS_REBUILD_MIN_INTERVAL` (10 s) and
        // `ATLAS_REBUILD_UNDER_SCENE_EVERY` (60 s) are active: waits without spinning, and the
        // deadline is the later of the two (the 60 s repo-scene deadline).
        now = replaced_at + Duration::from_secs(1);
        fill_pending(&mut app, 300_000);
        assert!(!due(&app, now));
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(replaced_at + crate::app::render::ATLAS_REBUILD_UNDER_SCENE_EVERY)
        );

        // Past `ATLAS_REBUILD_MIN_INTERVAL` (due), still within the minute: it waits. Nobody is
        // asked to draw for it, and the loop is told when to wake.
        now = replaced_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        assert!(due(&app, now));
        let before = generation();
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "frames are asked for on behalf of a rebuild that has to wait"
        );
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(replaced_at + crate::app::render::ATLAS_REBUILD_UNDER_SCENE_EVERY)
        );
        assert!(
            !app.sync_text_render_config_with_gpu_at(&gpu, now),
            "the atlas was rebuilt twice in a minute under an open repo scene"
        );
        assert!(full() && generation() == before);
        assert!(app.atlas_rebuild_held);
        // A setting changed while it waits: the setting is applied, and the atlas still waits.
        app.live_config.compose.text_gamma += 0.05;
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(full() && generation() == before);

        // The minute over: frames are asked for and it is rebuilt.
        now = replaced_at + crate::app::render::ATLAS_REBUILD_UNDER_SCENE_EVERY;
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);
        assert!(!app.atlas_rebuild_held);
        let replaced_at_2 = app
            .atlas_replaced_under_scene_at
            .expect("when the atlas was replaced a second time under a scene");
        assert_eq!(replaced_at_2, now);

        // Waiting once more, and the scene is closed: rebuilt at the next frame, which is
        // asked for, whatever the minute clock says (once the 10 s interval has elapsed).
        now = replaced_at_2 + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        fill_pending(&mut app, 500_000);
        assert!(due(&app, now));
        let before = generation();
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        let Some(HostProvider::Scene3D(mut repo)) = app.providers.remove(&SurfaceId(10)) else {
            panic!("expected the repo scene");
        };
        repo.unregister_texture(app.compositor.as_mut().expect("the compositor"));
        drop(repo);
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);
        assert!(!app.atlas_rebuild_held);

        // A repo scene about to open has a full atlas rebuilt at once, due or not, and the
        // world field is told as after any replacement. An atlas with room is left alone.
        assert!(app
            .world_field
            .apply_output(Some(&gpu), blocks_output(2, "fn world() {}"), 0, Vec::new)
            .is_none());
        assert!(app.world_field.is_active());
        assert!(!app.rebuild_full_atlas_for_new_scene_at(Some(&gpu), now));
        assert!(app.world_field.is_active());
        fill_glyph_atlas(&mut app, &gpu, 200_000);
        assert!(!due(&app, now));
        let before = generation();
        let asked_at = now;
        assert!(app.rebuild_full_atlas_for_new_scene_at(Some(&gpu), now));
        assert!(!full() && generation() > before);
        assert!(
            !app.world_field.is_active(),
            "the world field kept the slots of an atlas that is gone"
        );
        // The scene about to open counts as one the atlas was replaced under: should it fill
        // the atlas itself, the next rebuild waits its minute.
        assert!(app
            .atlas_replaced_under_scene_at
            .is_some_and(|at| at >= asked_at));
    }

    /// End-to-end `StageApp::tick_frame` check for a full glyph atlas during its
    /// `ATLAS_REBUILD_MIN_INTERVAL` (10 s) cooldown: sleeps at 0 Hz via `ControlFlow::WaitUntil`
    /// with zero redraws requested, wakes cleanly at the exact 10 s deadline to request a redraw,
    /// and still honors the `d74b8d96` (`ATLAS_TICKS_WITHOUT_FRAME`) cap when all outputs are
    /// occluded before settling to `ControlFlow::Wait`.
    #[test]
    fn gpu_full_atlas_cooldown_sleeps_with_wait_until_and_wakes_when_due() {
        use winit::event_loop::ControlFlow;

        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("full-atlas-wait-until");
        let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_max_rows(64);

        let mut app = test_app(&scratch.0);
        app.live_config.anim.enabled = false;
        app.shared_pipelines = Some(shared_pipelines);
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        app.screens.register_test_output(out_a, (1280, 800));
        app.drain_wm_effects();

        let mut now = Instant::now();
        let _ = app.tick_frame(now);
        now += Duration::from_millis(20);
        let _ = app.tick_frame(now);
        app.screens.clear_redraw(out_a);
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));

        // First fill & rebuild arms `last_atlas_rebuild_at = Some(rebuilt_at)`.
        fill_glyph_atlas(&mut app, &gpu, 0);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        let rebuilt_at = now;

        // Refill after 4 light frames (past `ATLAS_REFILLED_AT_ONCE_SYNCS`) inside the 10 s window.
        for _ in 0..4 {
            draw_mark_stacks(&mut app, &gpu, 0, 0);
        }
        now = rebuilt_at + Duration::from_secs(1);
        fill_glyph_atlas(&mut app, &gpu, 60_000);
        app.screens.clear_redraw(out_a);

        // During the 10 s cooldown, `tick_frame` sleeps cleanly to the exact 10 s deadline with
        // ZERO redraws requested and ZERO animation polling.
        let expected_deadline = rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(
            flow,
            ControlFlow::WaitUntil(expected_deadline),
            "full atlas during 10 s cooldown must sleep via WaitUntil(deadline), not spin"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);

        // 1 ms before 10 s: still sleeping to the exact deadline without redraws.
        let almost_due = expected_deadline - Duration::from_millis(1);
        let (flow, _) = app.tick_frame(almost_due);
        assert_eq!(flow, ControlFlow::WaitUntil(expected_deadline));
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);

        // At exact 10 s: wakes and marks output dirty so the due rebuild executes.
        now = expected_deadline;
        let (flow, _) = app.tick_frame(now);
        assert!(
            app.screens.needs_redraw(out_a),
            "output must be marked dirty once ATLAS_REBUILD_MIN_INTERVAL expires"
        );
        assert!(matches!(flow, ControlFlow::WaitUntil(d) if d > now));
        assert!(app.prev_control_flow_poll);

        // If every output is now occluded (`glyph_syncs()` stops moving), `d74b8d96` bounds the
        // due-rebuild frame requests to `ATLAS_TICKS_WITHOUT_FRAME` and settles back to `Wait`.
        app.on_output_occluded(out_a, true);
        let step = Duration::from_millis(20);
        for turn in 0..crate::app::render::ATLAS_TICKS_WITHOUT_FRAME {
            now += step;
            let (flow, _) = app.tick_frame(now);
            assert!(
                matches!(flow, ControlFlow::WaitUntil(_)),
                "turn {turn} should still pace before hitting ATLAS_TICKS_WITHOUT_FRAME"
            );
            assert!(!app.screens.needs_redraw(out_a));
        }
        now += step;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(
            flow,
            ControlFlow::Wait,
            "occluded outputs must settle to Wait once ATLAS_TICKS_WITHOUT_FRAME is exceeded"
        );
        assert!(!app.prev_control_flow_poll);

        // Un-occluding and running the frame's text-config sync rebuilds the atlas and settles
        // cleanly to 0 Hz `Wait`.
        app.on_output_occluded(out_a, false);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        app.screens.clear_redraw(out_a);
        now += step;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(flow, ControlFlow::Wait);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);
    }

    /// End-to-end GPU verification uniting `StageCompositor`, `WorldFieldHost` (rendering both
    /// onscreen `Bgra8UnormSrgb` and offscreen `Rgba8UnormSrgb` through ONE `GlyphRenderer`), and
    /// `Scene3DProvider` (`+Repo`) onto ONE `Arc<Mutex<DerivedPipelines>>` + ONE
    /// `Arc<Mutex<SharedGlyphAtlas>>`:
    /// - verifies exact `Arc::ptr_eq` across all three;
    /// - verifies `"cousine"` is resolved for 3D scenes while Stage stays `"monaspace-neon"`;
    /// - measures combined `SharedGlyphAtlas::gpu_bytes()` (< 10 MiB vs ~1,110 MiB legacy);
    /// - verifies 0 B atlas re-upload (`generation()` unchanged) on `WorldFieldHost` block
    ///   rebuilds and `+Repo` close/reopen;
    /// - verifies live `set_text_render_config(font_weight)` reload via
    ///   `StageApp::sync_text_render_config` preserves `"cousine"`, camera pose, and `Arc::ptr_eq`.
    #[test]
    fn gpu_unified_shared_atlas_across_compositor_world_host_and_repo_scene() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("unified-shared-atlas");
        let repo_dir = scratch.0.join("sample-repo");
        std::fs::create_dir_all(repo_dir.join("src")).expect("mkdir sample-repo/src");
        std::fs::write(
            repo_dir.join("src/main.rs"),
            "fn main() {\n    let msg = \"Hello 世界 🔥😀❤️👍🏽\";\n    println!(\"{msg}\");\n}\n",
        )
        .expect("write sample main.rs");
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write sample lib.rs");

        // 1. Boot StageCompositor on desktop swapchain format (Bgra8UnormSrgb).
        let mut compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let boot_bytes = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu_bytes();
        {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            let cousine = glyph_engine::repo_family_id(guard.font_atlas());
            let neon = guard
                .font_atlas()
                .family_id("monaspace-neon")
                .expect("monaspace-neon registered in Stage shared FontAtlas");
            assert_eq!(compositor.active_family(), Some(neon));
            assert_eq!(guard.font_atlas().family_id("cousine"), Some(cousine));
            assert_ne!(
                cousine, neon,
                "repos must resolve 'cousine' while Stage terminals stay on 'monaspace-neon'"
            );
        }

        // Warm StageCompositor with a terminal screen carrying ASCII + CJK + emojis.
        let mut term_screen = Screen::new(40, 6);
        let row_text = "Stage 世界 🔥😀❤️👍🏽👨‍👩‍👧";
        let mut col = 0usize;
        for (cluster, width) in glyph_ui::grapheme_clusters(row_text) {
            if width == 0 || col + width > 40 {
                continue;
            }
            let mut chars = cluster.chars();
            let first = chars.next().expect("non-empty cluster");
            let content = if chars.next().is_none() {
                first as u32
            } else {
                let idx = term_screen.clusters.len() as u32;
                term_screen.clusters.push(cluster.to_owned());
                term_cells::CLUSTER_BASE + idx
            };
            term_screen.row_mut(0)[col] = term_cells::Cell {
                content,
                fg: term_cells::rgb(0xee, 0xf2, 0xf7),
                bg: 0,
                ul: 0,
                attrs: 0,
                width: width as u8,
                _pad: 0,
            };
            if width == 2 {
                term_screen.row_mut(0)[col + 1] = term_cells::Cell {
                    content: 0,
                    fg: 0,
                    bg: 0,
                    ul: 0,
                    attrs: 0,
                    width: 0,
                    _pad: 0,
                };
            }
            col += width;
        }
        term_screen.touch_row(0);
        let win_draw = WindowDraw {
            id: WindowId(1),
            transform: Transform3D::from_translation(glam::Vec3::new(0.0, 240.0, 0.0)),
            bounds: Bounds3D::flat(320.0, 200.0),
            clip: None,
            focused: true,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &term_screen,
                cell_size: (8.0, 16.0),
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let compose_frame = ComposeFrame {
            output_id: OutputId(1),
            camera: default_camera_for_viewport((320.0, 240.0)),
            clear_color: [0.05, 0.06, 0.09, 1.0],
            windows: &[win_draw],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = compositor
            .try_render_to_rgba_scaled_with_bg(
                &gpu,
                320,
                240,
                1.0,
                &compose_frame,
                |_, _, _, _, _, _| false,
            )
            .expect("compositor offscreen render succeeds");
        assert_eq!(rgba.len(), 320 * 240 * 4);

        // 2. Wire WorldFieldHost to the EXACT same shared pipelines + atlas and render BOTH
        //    onscreen Bgra8UnormSrgb AND offscreen Rgba8UnormSrgb through ONE GlyphRenderer.
        let mut world = WorldFieldHost::default();
        world.bind_shared(Arc::clone(&shared_pipelines), Arc::clone(&shared_atlas));
        let world_text = "fn world() { let s = \"Hello 世界 🔥😀❤️👍🏽\"; }";
        assert!(world
            .apply_output(Some(&gpu), blocks_output(1, world_text), 0, Vec::new)
            .is_none());
        assert!(world.is_active());

        let (bgra_tex, bgra_view, bgra_depth) =
            make_render_target(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb, 256, 192);
        let (rgba_tex, rgba_view, rgba_depth) =
            make_render_target(&gpu, wgpu::TextureFormat::Rgba8UnormSrgb, 256, 192);
        assert!(world.render_into(
            &gpu,
            &bgra_tex,
            &bgra_view,
            &bgra_depth,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            192,
            0.0,
        ));
        assert_eq!(
            world.renderer_composite_pipeline_count(),
            1,
            "onscreen Bgra8UnormSrgb pass must cache 1 composite shader pipeline"
        );
        // Same single GlyphRenderer now serves offscreen Rgba8UnormSrgb (`stagectl shot`) via
        // POOL_FORMAT copy fast-path without creating a second renderer or second pipeline.
        assert!(world.render_into(
            &gpu,
            &rgba_tex,
            &rgba_view,
            &rgba_depth,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            192,
            0.016,
        ));
        assert_eq!(
            world.renderer_composite_pipeline_count(),
            1,
            "offscreen Rgba8UnormSrgb pass must reuse the exact same GlyphRenderer"
        );

        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            world.shared_atlas().expect("world bound to shared atlas")
        ));
        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            world
                .renderer_shared_atlas()
                .expect("world renderer bound to shared atlas")
        ));
        assert!(Arc::ptr_eq(
            compositor.shared_pipelines(),
            world
                .shared_pipelines()
                .expect("world bound to shared pipelines")
        ));
        assert!(Arc::ptr_eq(
            compositor.shared_pipelines(),
            world
                .renderer_shared_pipelines()
                .expect("world renderer bound to shared pipelines")
        ));

        // 3. Open a live Scene3DProvider (+Repo window) sharing the exact same atlas & pipelines.
        let mut repo = Scene3DProvider::open_repo(
            &gpu,
            &mut compositor,
            SurfaceId(10),
            10,
            &repo_dir,
            Some("3D: sample-repo".to_owned()),
            (256, 192),
        )
        .expect("open shared Scene3DProvider");
        assert!(repo.render_if_needed(&gpu, &mut compositor, 0.0));
        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            repo.shared_atlas().expect("repo bound to shared atlas")
        ));
        assert!(Arc::ptr_eq(
            compositor.shared_pipelines(),
            repo.shared_pipelines()
                .expect("repo bound to shared pipelines")
        ));

        // Measure combined shared atlas VRAM across StageCompositor + WorldFieldHost + Scene3DProvider.
        let (combined_bytes, combined_gen, combined_slots) = {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.gpu_bytes(),
                guard.generation(),
                guard.font_atlas().slot_count(),
            )
        };
        eprintln!(
            "MEASURED unified SharedGlyphAtlas: boot={boot_bytes} B ({:.2} KiB), combined(compositor+world+repo)={combined_bytes} B ({:.2} MiB), slots={combined_slots}, gen={combined_gen}",
            boot_bytes as f64 / 1024.0,
            combined_bytes as f64 / (1024.0 * 1024.0),
        );
        assert!(
            combined_bytes < 10 * 1024 * 1024,
            "combined SharedGlyphAtlas VRAM across compositor+world+repo must be < 10 MiB, got {combined_bytes} B"
        );

        // 4. WorldFieldHost block rebuild with already-seen glyphs MUST perform 0 atlas re-uploads
        //    (SharedGlyphAtlas::generation() & gpu_bytes() unchanged).
        assert!(world
            .apply_output(Some(&gpu), blocks_output(2, world_text), 0, Vec::new)
            .is_none());
        assert!(world.render_into(
            &gpu,
            &bgra_tex,
            &bgra_view,
            &bgra_depth,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            192,
            0.032,
        ));
        assert!(world.render_into(
            &gpu,
            &rgba_tex,
            &rgba_view,
            &rgba_depth,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            256,
            192,
            0.048,
        ));
        let (after_rebuild_bytes, after_rebuild_gen) = {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (guard.gpu_bytes(), guard.generation())
        };
        assert_eq!(
            after_rebuild_gen, combined_gen,
            "WorldFieldHost block rebuild must trigger 0 atlas re-uploads"
        );
        assert_eq!(after_rebuild_bytes, combined_bytes);

        // 5. Closing and reopening a +Repo window MUST also perform 0 atlas re-uploads.
        repo.unregister_texture(&mut compositor);
        drop(repo);
        let mut repo2 = Scene3DProvider::open_repo(
            &gpu,
            &mut compositor,
            SurfaceId(11),
            11,
            &repo_dir,
            Some("3D: sample-repo-2".to_owned()),
            (256, 192),
        )
        .expect("reopen shared Scene3DProvider");
        assert!(repo2.render_if_needed(&gpu, &mut compositor, 0.064));
        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            repo2.shared_atlas().expect("reopened repo shared atlas")
        ));
        let (after_reopen_bytes, after_reopen_gen) = {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (guard.gpu_bytes(), guard.generation())
        };
        assert_eq!(
            after_reopen_gen, combined_gen,
            "+Repo window reopen must trigger 0 atlas re-uploads"
        );
        assert_eq!(after_reopen_bytes, combined_bytes);

        // 6. Live `set_text_render_config(font_weight)` via `StageApp::sync_text_render_config`:
        //    replaces FontAtlas in place (preserving 'cousine' sibling family), invalidates
        //    WorldFieldHost, reloads active Scene3DProvider preserving camera pose, and keeps
        //    exact Arc::ptr_eq across all three.
        let custom_eye = [12.0, 34.0, 56.0];
        let custom_yaw = 0.4;
        let custom_pitch = -0.2;
        repo2.set_cam_pose(custom_eye, custom_yaw, custom_pitch);
        let mut app = test_app(&scratch.0);
        app.shared_pipelines = Some(Arc::clone(&shared_pipelines));
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        app.world_field = world;
        app.providers
            .insert(SurfaceId(11), HostProvider::Scene3D(Box::new(repo2)));

        // Unchanged default config is a no-op.
        assert!(!app.sync_text_render_config_with_gpu(&gpu));

        // Bump font_weight from 520 -> 700 and sync.
        app.live_config.compose.font_weight = 700.0;
        assert!(
            app.sync_text_render_config_with_gpu(&gpu),
            "font_weight change must reload shared atlas and refresh 3D scenes"
        );
        let gen_after_reload = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        assert!(
            gen_after_reload > combined_gen,
            "replace_font_atlas + reloaded repo sync must advance SharedGlyphAtlas::generation() ({gen_after_reload} vs {combined_gen})"
        );
        // 'cousine' sibling family must still be registered after live weight reload.
        {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                guard.font_atlas().family_id("cousine").is_some(),
                "'cousine' sibling family must survive set_text_render_config(font_weight)"
            );
        }
        // WorldFieldHost was invalidated for rebuild on the next sync_live_world, still sharing
        // the exact same Arcs, and rebuilds cleanly onto the refreshed atlas.
        assert!(!app.world_field.is_active());
        assert!(app
            .world_field
            .apply_output(Some(&gpu), blocks_output(3, world_text), 0, Vec::new)
            .is_none());
        assert!(app.world_field.render_into(
            &gpu,
            &bgra_tex,
            &bgra_view,
            &bgra_depth,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            256,
            192,
            0.08,
        ));
        assert!(Arc::ptr_eq(
            &shared_atlas,
            app.world_field
                .renderer_shared_atlas()
                .expect("rebuilt world renderer shared atlas")
        ));

        // Scene3DProvider reloaded onto the exact same shared atlas and preserved camera pose.
        let HostProvider::Scene3D(reloaded_repo) = app
            .providers
            .get(&SurfaceId(11))
            .expect("repo provider still registered")
        else {
            panic!("expected Scene3D provider");
        };
        assert!(Arc::ptr_eq(
            &shared_atlas,
            reloaded_repo
                .shared_atlas()
                .expect("reloaded repo shared atlas")
        ));
        assert!(Arc::ptr_eq(
            &shared_pipelines,
            reloaded_repo
                .shared_pipelines()
                .expect("reloaded repo shared pipelines")
        ));
        let (eye, yaw, pitch) = reloaded_repo.cam_pose().expect("reloaded repo cam_pose");
        assert_eq!(eye, custom_eye);
        assert!((yaw - custom_yaw).abs() < 1e-5);
        assert!((pitch - custom_pitch).abs() < 1e-5);

        let after_reload_bytes = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu_bytes();
        assert!(
            after_reload_bytes < 10 * 1024 * 1024,
            "VRAM after live font_weight reload must stay < 10 MiB, got {after_reload_bytes} B"
        );
        // Repeated sync with same weight is a no-op.
        assert!(!app.sync_text_render_config_with_gpu(&gpu));
    }
}
