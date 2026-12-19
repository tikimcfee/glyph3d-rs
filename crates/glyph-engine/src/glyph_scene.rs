//! Stage C — glyph field scene: Slug pipeline, group table, text camera.
//! Stage F — fly camera + two-level CPU culling with LOD backdrops (the GPU
//! indirect-draw design is documented as broken-in-wgpu-30 below).
//! Stage G — CPU picking + live instance/group manipulation.
//!
//! Mode-agnostic like `scene.rs`: windowed and offscreen both build one
//! `GlyphScene` and call `render()` into their own target.
//!
//! ## Stage G pick/manipulation contract
//!
//! PICKING IS CPU-SIDE, deliberately: every glyph's geometry is derivable
//! deterministically (a picked file's records are re-produced by re-running
//! the engine with the SAME ItemParams it was staged with — bit-identical by
//! the Stage E2 verify discipline), the segment table already holds per-file
//! world AABBs, and ~1.3k ray-AABB tests cost microseconds. A GPU ID pass
//! would buy nothing at this scale and would re-enter the wgpu/Metal
//! indirect-draw morass documented below. Resolution order:
//!   screen px → ray (ANALYTIC, f64: camera basis + fov/aspect — never the
//!   inverse of the f32 view-proj, whose near/far conditioning is fatal at
//!   Fly's near=0.05/far≈1.7e6; see tools/repro_pick_oblique.py)
//!   → nearest visible file AABB →
//!   ray ∩ file plane (z = group offset.z) → local point (undo group TRS) →
//!   nearest record cell → (row, col) → source line/byte/char via
//!   text::fold_leaders, cross-checked against the engine's ROW/COL lanes.
//!
//! EDITS write through to the GPU with PARTIAL uploads only:
//!   - instance fields (color/pos/advance/height): queue.write_buffer into
//!     the affected arena chunk at slot granularity (32 B RenderSlot stride,
//!     4-aligned);
//!   - group TRS/color/alpha: one node-table row per edit, resolved and
//!     uploaded as the 96 B GroupRow at the next flush (`glyph_scene/nodes.rs`), plus a CPU
//!     segment-table sync (AABB follows the group; backdrop tint follows the
//!     group color; hidden groups are skipped by the cull entirely).
//!
//! ## Stage F cull/LOD contract (see shaders/cull.wgsl header for the backdrop side)
//!
//! The staged instances are partitioned into SEGMENTS (one per file in repo
//! mode; a single cover segment for text scenes). Each frame, `cull_segments`
//! (CPU, ~1.3k AABBs ≈ microseconds) tests each segment's world AABB against
//! the frustum and its on-screen glyph size against the LOD threshold, producing:
//!   - per-chunk vertex-range draw lists for visible segments
//!     (`pass.draw(0..6, base..base+count)` — instance_index stays
//!     chunk-local, exactly like the legacy per-chunk draws), and
//!   - a compacted backdrop list (flat quads: mean ink color × ink coverage)
//!     for segments whose whole em is below one screen pixel.
//!
//! Culling is visually lossless: a culled segment is entirely outside the
//! frustum, and the LOD tier only substitutes subpixel glyphs.
//!
//! Stage L (L2): the cull output is organized as PHASE LISTS (`enum Phase`
//! with `PhaseDraws` — re_renderer's DrawPhase borrow). Recording iterates
//! phases in declaration order (Backdrop, then Glyphs — exactly the order
//! above); behavior and profiler query names are unchanged.
//!
//! WHY CPU + DIRECT DRAWS: the original Stage F design was the standard
//! WebGPU pattern (compute cull pass → indirect multi-draws). It is
//! empirically BROKEN in wgpu 30.0.1's Metal backend: any indirect draw with
//! `first_instance != 0` rasterizes nothing (verified via GLYPH_CULL_DEBUG
//! readbacks — args correct — plus per-chunk/per-offset A/Bs; draws with
//! first_instance = 0 work, nonzero never do, through the indirect-validation
//! batcher). 1,305 tiny CPU AABB tests + direct range draws are ~free, fully
//! deterministic, and need no indirect machinery. The GPU compute path can
//! be revisited after a wgpu upgrade.

use glam::Vec3;
use std::cell::Cell;

use crate::scene::SceneLike;
#[cfg(feature = "wgpu")]
use glyph_gpu::gpu::GpuContext;

mod camera;
use camera::CamFrame;
pub use camera::{fit_distance, fov_y_deg, CameraMode, FlyCamera};

mod cull;
use cull::CullState;

mod pick;
use pick::PickCacheEntry;

use glyph_field::{FieldParams, GlyphField, GlyphFieldMode};
use glyph_scene_data::{FrameData, GroupRow, PickCommand, PickContext, PickHit, Verb};

mod selection;
#[cfg(feature = "wgpu")]
mod target;
use selection::Selection;

mod ui_probe;
pub use ui_probe::{LodHandle, UiCarrelState, UiProbe, UiProbeState};

mod environment;
#[cfg(feature = "wgpu")]
mod renderer;
#[cfg(feature = "wgpu")]
pub use renderer::GlyphRenderer;
pub(crate) mod faces;
mod frame;
mod interaction;
mod library;
pub mod mesh;
mod nodes;
#[cfg(feature = "wgpu")]
mod pipelines;
mod regions;
#[cfg(feature = "wgpu")]
mod render;
mod setup;
mod style;
mod tree_cull;
pub mod world;

/// GPU/host atlas ownership inside [`GlyphScene`].
///
/// Standalone scenes start as `Host(Some(EngineAtlas))` (zero GPU dependency until
/// rendered) and lazily promote into `Shared` on the first [`GlyphRenderer::new`] call
/// so repeated renderer creation never re-uploads. Shared hosts (`StageApp`,
/// `WorldFieldHost`, `Scene3DProvider`, windowed `relayout`/`poll_live`) start directly
/// in `Shared`.
#[cfg(feature = "wgpu")]
pub(crate) enum SceneAtlasOwner {
    Host(Option<Box<crate::atlas::EngineAtlas>>),
    Shared {
        pipelines: std::sync::Arc<std::sync::Mutex<glyph_field_derived::DerivedPipelines>>,
        atlas: std::sync::Arc<std::sync::Mutex<glyph_text::SharedGlyphAtlas>>,
    },
}

pub struct GlyphScene {
    /// The glyph field: per-glyph slot storage, the pipeline that draws it,
    /// and the single-glyph verbs — behind the mode-neutral contract, so the
    /// scene never touches a slot's bytes or knows which mode it holds
    /// (2026-10 field-mode split; see `crates/glyph-field`). Storage is
    /// chunked (a repo-scale field exceeds one storage binding); the cull and
    /// pick slot math key on `field.chunk_capacity()`.
    pub(crate) field: Box<dyn GlyphField>,
    /// Lock-free live trie & primary font metrics snapshot captured during staging
    /// (used for picking, styling, and `FrameData` without locking `FontAtlas`).
    pub(crate) trie: std::sync::Arc<glyph_text::TrieSnapshot>,
    /// Atlas & pipeline owner for wgpu rendering (promotes lazily from host
    /// `EngineAtlas` or borrows a host-provided `SharedGlyphAtlas` + `DerivedPipelines`).
    #[cfg(feature = "wgpu")]
    pub(crate) atlas_owner: std::sync::Mutex<SceneAtlasOwner>,
    /// Keeps the host-side `EngineAtlas` alive in `--no-default-features` builds.
    #[cfg(not(feature = "wgpu"))]
    pub(crate) _host_atlas: Option<crate::atlas::EngineAtlas>,
    pub(crate) center: Vec3,
    pub(crate) half_w: f32,
    pub(crate) half_h: f32,
    /// Fit distance of the Front camera — scales the Fly camera's near/far
    /// and initial speed.
    pub(crate) fit: f32,
    pub(crate) camera_mode: CameraMode,
    pub(crate) fly: FlyCamera,
    /// Stage F: present unless culling is disabled (`--no-cull`); None keeps
    /// the legacy per-chunk draws.
    pub(in crate::glyph_scene) cull: Option<CullState>,
    // ── Stage G: picking & live manipulation ────────────────────────────
    /// Every group row as a node of the transform tree (2026-10-10,
    /// `nodes.rs`), and the group table itself (`GroupNodes::rows`, the one
    /// host copy: pick, cull and the HUD read the live TRS there): the group
    /// verbs write its tables, and its flush resolves them into the rows'
    /// transform and appearance columns and uploads the rows that changed.
    pub(crate) nodes: nodes::GroupNodes,
    /// The view registry (`glyph_scene_data::views`): per view — the unit picked,
    /// culled and edited, whose index is its item row — its group row,
    /// node, segment and slots. Everything that relates a view to the
    /// tables above asks here.
    pub(crate) views: glyph_scene_data::views::Views,
    /// Repo-mode pick context (None for text/engine scenes); `files[view]`
    /// is view `view`'s pick record.
    pub(crate) pick: Option<PickContext>,
    /// The panel's cluster-toggle seed for scenes WITHOUT a pick context
    /// (text): the staging choice carries the mode and nothing else on the
    /// scene remembers it. Repo scenes leave this None — their probe seeds
    /// from the pick context's uniform ItemParams (the two agree there).
    pub(crate) probe_cluster_mode: Option<bool>,
    /// The panel's layout mode seed for repo scenes.
    pub(crate) probe_layout_mode: Option<glyph_layout::repo::RepoLayoutMode>,
    /// The panel's layout engine strategy seed for repo scenes.
    pub(crate) probe_strategy: Option<glyph_layout::repo::Strategy>,
    /// The last resolved pick (verbs operate on it).
    pub(crate) picked: Option<PickHit>,
    /// Stage L (L4): the current selection (drives the mask pass). Replaces
    /// the Stage G click-flash hack (instance-byte write + restore) — no
    /// buffer writes, nothing to restore; the tint lives entirely in the
    /// windowed composite path.
    pub(in crate::glyph_scene) selection: Option<Selection>,
    /// Geometry overrides from nudge/scale-glyph verbs (slot → pos/advance/
    /// height), so a later recolor-line rebuild preserves them.
    pub(crate) geom_overrides: std::collections::HashMap<u32, ([f32; 3], f32, f32)>,
    /// One-entry cache of the last pick's re-derived file data.
    pub(in crate::glyph_scene) cache: Option<PickCacheEntry>,
    /// Windowed grab verb: the group being dragged with the mouse.
    pub(crate) grabbed_group: Option<u32>,
    /// Hierarchical layout controller and spatial scene graph (repo scenes).
    pub controller: Option<crate::layout_stack::LayoutController>,
    /// Windowed grab verb: the carrel/zone ID being dragged with the mouse.
    pub grabbed_zone: Option<String>,
    /// Last known cursor position, physical px (click pick + grab drag).
    pub(crate) cursor: (f32, f32),
    /// A grab drag not yet applied: where the cursor was when the first
    /// unapplied move arrived, and how many moves have arrived since. The
    /// drag is applied once per frame (`apply_drag`, from `animate`), not
    /// once per cursor event: a whole-subtree move propagates the scene,
    /// re-extracts its meshes and syncs every moved group, and a mouse
    /// reports several moves per frame (2026-10-10).
    pub(crate) drag_pending: Option<((f32, f32), u32)>,
    /// Viewport in physical px, refreshed every render() (ray unprojection).
    pub(crate) viewport: Cell<(u32, u32)>,
    /// Per-group position in the `[repo] dir_tints` cycle (t verb).
    pub(crate) tint_step: Vec<u32>,
    /// Stage K: windowed debug-UI probe (None offscreen / under --no-ui).
    pub(crate) ui_probe: Option<UiProbe>,
    pub(in crate::glyph_scene) params: Cell<FieldParams>,
    /// Bumped by every FieldParams setter (`FrameData::params_generation`).
    pub(in crate::glyph_scene) params_generation: Cell<u64>,
    /// Lazily seeded O(1) dedup table (`96 B GroupRow bytes -> group_row index`)
    /// for `allocate_group_row`, replacing the O(groups) linear byte scan.
    pub(crate) group_row_dedup: Option<std::collections::HashMap<[u8; 96], u32>>,
    /// A library load's page faces, built on the host from the sheets'
    /// resolved worlds and uploaded where they changed (`faces.rs`); None
    /// in every other scene.
    pub(crate) library_faces: Option<faces::LibraryFaces>,
    /// A library load's bounding regions, one box per directory below the
    /// root (`regions.rs`, `[library] regions`); None in every other scene
    /// and with regions off.
    pub(in crate::glyph_scene) library_regions: Option<regions::LibraryRegions>,
    /// The picked region (a `Plan::dirs` index): a click inside a region
    /// that hit no file. A file pick, a miss or a clear drops it.
    pub(in crate::glyph_scene) picked_region: Option<usize>,
    /// The staged scene's lowest y (all files, not the camera's focus): the
    /// environment's ground sits `[environment] ground_gap` below it.
    pub(in crate::glyph_scene) scene_min_y: f32,
    /// The ground/sky pass; off unless asked for (records nothing when off).
    pub(in crate::glyph_scene) environment: environment::Environment,
    /// The library animation's last step (ease ms, move-note ms), handed to
    /// the next frame's costs (`FrameCosts::library`) and cleared there.
    pub(in crate::glyph_scene) library_tick_ms: Cell<(f64, f64)>,
    /// Optional live-world custom 3D quad meshes emitted directly by a host or guest world.
    pub(in crate::glyph_scene) custom_quads: Vec<glyph_scene_data::MeshInstance>,
    /// Optional live-world custom 3D cube meshes emitted directly by a host or guest world.
    pub(in crate::glyph_scene) custom_cubes: Vec<glyph_scene_data::MeshInstance>,
    /// Monotonic generation bumped whenever `custom_quads`/`custom_cubes` changes (`0` = unused).
    pub(in crate::glyph_scene) custom_meshes_gen: u64,
    /// Optional live-world clear colour override (`None` falls back to config default).
    pub(in crate::glyph_scene) custom_clear_color: Option<[f64; 4]>,
    /// Whether to keep CPU [`HostSlots`](glyph_field::HostSlots) blocks resident
    /// after initial GPU upload in `GlyphRenderer::new_shared`. Defaults to
    /// `false` so static/verb-edited GPU scenes drop clean host slot RAM right
    /// after upload while preserving sparse edits via `ReleasedPatch`.
    pub(crate) retain_host_blocks: bool,
}

// ── Stage K (K4): what the live controls change, and what stays const ────
//
// The LOD threshold (`[lod] min_px`) becomes live in windowed runs via
// `CullState::lod_min_px` (a Cell seeded from the setting — the `viewport: Cell` precedent for
// render(&self) immutability). The Debug-panel slider writes the shared
// probe cell; render() copies it into the Cell before culling. That copy is
// the SINGLE write site, and it runs only when a probe is installed
// (windowed) — offscreen never installs one, so offscreen culls with the
// setting's default by construction (the byte-equal PNG gates prove it).
//
// The backdrop gain (`[lod] backdrop_gain`) is a launch-time setting, not a
// live one. The K4 handoff assumed it lived
// in the Params uniform — it does NOT: Params carries only the Slug
// minification dials (glyph_field.wgsl), while the gain is baked into
// SegCull.tint's alpha at STAGING time by seg_tint (text.rs/repo.rs share
// that path). A live gain would need either a cull.wgsl edit (fence 4) or
// an ink_frac plumbing redesign across staging + sync_segment. Cut from K4;
// the feasible future seam is recorded in out/history/STAGE_K_REPORT.md.

impl GlyphScene {
    /// Update slot colors in-place on the GPU.
    /// If direct-mapped GPU memory is available (e.g. Apple Silicon Metal),
    /// writes directly into host-visible mapped slots without queue uploads.
    /// Otherwise, dispatches wgpu queue write_buffer commands.
    fn camera_eye_target(&self, t: f32, aspect: f32) -> (Vec3, Vec3) {
        let half_h_needed = (self.half_h).max(self.half_w / aspect);
        let fit = fit_distance(half_h_needed);
        match self.camera_mode {
            CameraMode::Front { zoom } => {
                let d = fit / zoom.max(0.01);
                (self.center + Vec3::new(0.0, 0.0, d), self.center)
            }
            CameraMode::Orbit => {
                let c = &glyph_config::settings().camera;
                let r = fit * c.orbit_radius_fit;
                let a = t * c.orbit_rate; // slow orbit
                (
                    self.center + Vec3::new(r * a.cos(), r * c.orbit_height_fraction, r * a.sin()),
                    self.center,
                )
            }
            CameraMode::Fly => (self.fly.eye, self.fly.eye + self.fly.forward()),
        }
    }

    pub(in crate::glyph_scene) fn camera_frame(&self, t: f32, aspect: f32) -> CamFrame {
        let fov = fov_y_deg().to_radians();
        let half_h_needed = (self.half_h).max(self.half_w / aspect);
        let fit = fit_distance(half_h_needed);
        let c = &glyph_config::settings().camera;
        let (near, far) = match self.camera_mode {
            CameraMode::Front { zoom } => {
                let d = fit / zoom.max(0.01);
                (d * c.front_near_fraction, d * c.front_far_factor)
            }
            CameraMode::Orbit => {
                let r = fit * c.orbit_radius_fit;
                (r * c.front_near_fraction, r * c.front_far_factor)
            }
            CameraMode::Fly => {
                // Fly depth conditioning: keep near at 0.05 for single-glyph
                // closeups, while conditioning far to the scene bounds and distance
                // from the field center to prevent f32 depth precision collapse and Z-fighting.
                let d_center = (self.fly.eye - self.center).length();
                let far = (d_center + self.fit * c.fly_far_fit).clamp(c.fly_far_min, c.fly_far_max);
                (c.fly_near, far)
            }
        };
        let (eye, target) = self.camera_eye_target(t, aspect);
        // Fly: build the view from the DIRECTION directly. look_at(eye,
        // eye+fwd) forms `eye - (eye+fwd)` in f32; with eye ~1e4 world units
        // that cancellation rounds the forward vector to ~1e-3 rad, rotating
        // the whole render away from fly.forward() — the pick ray derives
        // from the same direction, so both paths must skip the roundtrip.
        // (Oracle screenshots are all the Front camera, where eye−target is
        // exact; this changes nothing they cover.)
        let view = match self.camera_mode {
            CameraMode::Fly => {
                glam::camera::rh::view::look_to_mat4(eye, self.fly.forward(), Vec3::Y)
            }
            _ => glam::camera::rh::view::look_at_mat4(eye, target, Vec3::Y),
        };
        let proj = glam::camera::rh::proj::directx::perspective(fov, aspect, far, near);
        let mut view_rot = view;
        view_rot.w_axis = glam::Vec4::W;
        CamFrame {
            view_proj: proj * view,
            eye,
            view_proj_rel: proj * view_rot,
            far,
        }
    }

    // ── Stage G: picking & live manipulation ───────────────────────────────

    /// Group TRS from the group table: (offset, scale, rgb, alpha).
    pub(crate) fn group_trs(&self, gid: u32) -> Option<(Vec3, Vec3, [f32; 3], f32)> {
        let g = self.nodes.row(gid)?;
        Some((
            Vec3::new(g.cols[0][0], g.cols[0][1], g.cols[0][2]),
            Vec3::new(g.cols[3][0], g.cols[3][1], g.cols[3][2]),
            [g.cols[2][0], g.cols[2][1], g.cols[2][2]],
            g.cols[2][3],
        ))
    }

    /// Group Affine3A transform from the group table.
    pub(crate) fn group_affine(&self, gid: u32) -> Option<glam::Affine3A> {
        let g = self.nodes.row(gid)?;
        let t = Vec3::new(g.cols[0][0], g.cols[0][1], g.cols[0][2]);
        let q = glam::Quat::from_xyzw(g.cols[1][0], g.cols[1][1], g.cols[1][2], g.cols[1][3]);
        let q = if q.length_squared() > 1e-4 {
            q.normalize()
        } else {
            glam::Quat::IDENTITY
        };
        let s = Vec3::new(g.cols[3][0], g.cols[3][1], g.cols[3][2]);
        let s = if s.length_squared() > 1e-6 {
            s
        } else {
            Vec3::ONE
        };
        Some(glam::Affine3A::from_scale_rotation_translation(s, q, t))
    }

    pub(crate) fn group_hidden(&self, gid: u32) -> bool {
        self.group_trs(gid).is_some_and(|(_, _, _, a)| a <= 0.01)
    }

    /// The lock-free `TrieSnapshot` (primary font metrics + resolved glyph slots)
    /// this scene was staged against.
    #[inline]
    pub fn trie(&self) -> &std::sync::Arc<glyph_text::TrieSnapshot> {
        &self.trie
    }

    /// Borrow the shared GPU atlas if this scene was constructed against (or promoted to)
    /// a `SharedGlyphAtlas`.
    #[cfg(feature = "wgpu")]
    pub fn shared_atlas(
        &self,
    ) -> Option<std::sync::Arc<std::sync::Mutex<glyph_text::SharedGlyphAtlas>>> {
        let guard = self.atlas_owner.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            SceneAtlasOwner::Shared { atlas, .. } => Some(std::sync::Arc::clone(atlas)),
            SceneAtlasOwner::Host(_) => None,
        }
    }

    /// Borrow the shared `DerivedPipelines` cache if this scene was constructed against
    /// (or promoted to) shared GPU resources.
    #[cfg(feature = "wgpu")]
    pub fn shared_pipelines(
        &self,
    ) -> Option<std::sync::Arc<std::sync::Mutex<glyph_field_derived::DerivedPipelines>>> {
        let guard = self.atlas_owner.lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            SceneAtlasOwner::Shared { pipelines, .. } => Some(std::sync::Arc::clone(pipelines)),
            SceneAtlasOwner::Host(_) => None,
        }
    }

    /// The group row of the currently selected file or glyph's view, if any
    /// selection is active.
    pub fn selected_group_id(&self) -> Option<u32> {
        if self.selection.is_some() {
            self.picked.as_ref().map(|p| self.views.group_row(p.view))
        } else {
            None
        }
    }
}

impl SceneLike for GlyphScene {
    fn instance_count(&self) -> u32 {
        self.field.glyph_count()
    }

    fn on_key(&mut self, key: crate::scene::SceneKey, pressed: bool) {
        if matches!(self.camera_mode, CameraMode::Fly) && self.fly.on_key(key, pressed) {
            return;
        }
        if pressed {
            self.verb_key(key);
        }
    }

    fn on_mouse_look(&mut self, dx: f32, dy: f32) {
        if matches!(self.camera_mode, CameraMode::Fly) {
            self.fly.on_look(dx, dy);
        }
    }

    fn on_scroll(&mut self, lines: f32) {
        // Stage G: scroll scales a grabbed group; otherwise camera speed.
        self.scroll_or_scale(lines);
    }

    fn on_cursor(&mut self, x: f32, y: f32) {
        self.cursor_moved(x, y);
    }

    fn on_click(&mut self, x: f32, y: f32) {
        if let Some(line) = self.click_pick(x, y) {
            println!("{line}");
        }
    }

    fn set_viewport(&mut self, w: u32, h: u32) {
        self.viewport.set((w, h));
    }

    fn set_cam_pose(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        GlyphScene::set_cam_pose(self, eye, yaw, pitch);
    }

    fn cam_pose(&self) -> Option<([f32; 3], f32, f32)> {
        Some((self.fly.eye.to_array(), self.fly.yaw, self.fly.pitch))
    }

    fn set_show_glyphs_px(&mut self, px: f32) {
        self.set_lod_min_px(px);
    }

    fn apply_pick(&mut self, cmd: &PickCommand) -> Option<String> {
        GlyphScene::apply_pick(self, cmd)
    }

    fn apply_verb(&mut self, verb: &Verb) -> Option<String> {
        Some(GlyphScene::apply_verb(self, verb))
    }

    fn selected_group_id(&self) -> Option<u32> {
        GlyphScene::selected_group_id(self)
    }

    fn picked_glyph(&self) -> Option<(String, usize)> {
        let hit = self.picked.as_ref().filter(|_| self.selection.is_some())?;
        Some((hit.rel_path.clone(), hit.glyph.as_ref()?.byte_off))
    }

    fn apply_highlight_sidecar(&self, path: &std::path::Path) -> Option<String> {
        Some(GlyphScene::apply_highlight_sidecar(self, path))
    }

    fn apply_surface_updates(
        &self,
        updates: &[glyph_scene_data::seam::SurfaceUpdate],
    ) -> Option<String> {
        Some(GlyphScene::apply_surface_updates(self, updates))
    }

    fn tick(&mut self, dt: f32) {
        if matches!(self.camera_mode, CameraMode::Fly) {
            self.fly.tick(dt);
        }
    }

    fn animate(&mut self, dt: f32) {
        self.apply_drag();
        self.animate_library(dt);
    }

    fn prepare_frame(&self, viewport: (u32, u32), t: f32) -> Option<FrameData<'_>> {
        Some(GlyphScene::prepare_frame(self, viewport, t))
    }

    fn take_pending_carrel_options(
        &mut self,
    ) -> Option<agent_scene::spatial_scene::CarrelLayoutOptions> {
        self.controller
            .as_mut()
            .and_then(|c| c.pending_carrel_options.take())
    }

    #[cfg(feature = "wgpu")]
    fn make_renderer(
        &self,
        ctx: &GpuContext,
        color_format: wgpu::TextureFormat,
    ) -> Box<dyn crate::scene::SceneRenderer> {
        Box::new(GlyphRenderer::new(ctx, color_format, self))
    }

    #[cfg(feature = "wgpu")]
    fn make_renderer_shared(
        &self,
        ctx: &GpuContext,
        color_format: wgpu::TextureFormat,
        pipelines: std::sync::Arc<std::sync::Mutex<glyph_field_derived::DerivedPipelines>>,
        shared_atlas: std::sync::Arc<std::sync::Mutex<glyph_text::SharedGlyphAtlas>>,
    ) -> Box<dyn crate::scene::SceneRenderer> {
        Box::new(GlyphRenderer::new_shared(
            ctx,
            color_format,
            self,
            pipelines,
            shared_atlas,
        ))
    }
}

// ── Stage H (Phase 5) — encase layout assertions ────────────────────────────
// The WGSL lane maps (glyph_field.wgsl header: 12×4 B lanes; GROUP_STRIDE=5
