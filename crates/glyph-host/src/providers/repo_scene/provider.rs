//! [`Scene3DProvider`] construction, background load lifecycle, and shared-atlas reload.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use glyph_compose::StageCompositor;
use glyph_engine::repo::walk_only_prefetched_with_limits;
use glyph_engine::RepoWalkLimits;
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::budget::SlotHome;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{ContentKind, SurfaceMeta};
use glyph_text::SharedGlyphAtlas;
use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId};

use super::input::SceneInputState;
#[cfg(test)]
use super::loader::RepoLoadStageHook;
use super::loader::{
    ActiveRepoLoad, RepoLoadCompletion, RepoLoadJob, RepoLoader, StagedRepoPayload,
};
use super::preflight::{
    default_loading_title, default_ready_title, default_stage_repo_params, format_stage_walk_error,
    STAGE_REPO_WALK_LIMITS,
};
#[cfg(test)]
use super::preflight::{env_home_dir, walk_stage_repo_with_limits};
use super::runtime::{
    build_repo_scene_and_renderer_from_prefetched, build_scene_from_staged_payload, MainThreadOnly,
    OffscreenTarget, ReadyScene, SceneGpuRuntime, MAX_SCENE_PX, MIN_SCENE_PX,
};
use super::surface::SceneViewportState;
use super::DEFAULT_SCENE_DEPTH;

/// Interactive 3D `glyph-engine` Repo provider implementing [`glyph_port::SurfaceProvider`].
pub struct Scene3DProvider {
    pub(super) surface_id: SurfaceId,
    pub(super) texture_id: u64,
    pub(super) repo_dir: PathBuf,
    pub(super) canon_dir: PathBuf,
    pub(super) ready_title: String,
    pub(super) meta: SurfaceMeta,
    pub(super) active_load: Option<ActiveRepoLoad>,
    /// How this scene is loaded in the background (`None` for a scene built in place, which
    /// only tests make).
    pub(super) loader: Option<RepoLoader>,
    /// The id of the last background load started (each load's is one more).
    pub(super) last_load_id: u64,
    /// Where the camera was when a ready scene was dropped to be loaded again: put back when
    /// that load finishes.
    pub(super) reload_pose: Option<([f32; 3], f32, f32)>,
    pub(super) runtime: MainThreadOnly<SceneGpuRuntime>,
    pub(super) viewport: SceneViewportState,
    pub(super) focused: bool,
    pub(super) visible: bool,
    pub(super) dirty: bool,
    pub(super) texture_registered: bool,
    pub(super) registered_emitted: bool,
    pub(super) pending_ack: Option<ConfigureSerial>,
    pub(super) commit_serial: u64,
    pub(super) content_gen: u64,
    pub(super) input: SceneInputState,
}

impl Drop for Scene3DProvider {
    fn drop(&mut self) {
        self.cancel_pending_load();
    }
}

impl Scene3DProvider {
    /// Load a live 3D `glyph-engine` Repo scene for `dir` synchronously using a single-pass
    /// bounded filesystem walk and build its GPU renderer immediately.
    #[cfg(test)]
    pub fn open_repo(
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        surface_id: SurfaceId,
        texture_id: u64,
        dir: impl AsRef<Path>,
        title: Option<String>,
        initial_px: (u32, u32),
    ) -> Result<Self, String> {
        let repo_dir = dir.as_ref().to_path_buf();
        let home = env_home_dir();
        let (canon_dir, prefetched) = walk_stage_repo_with_limits(
            &repo_dir,
            home.as_deref(),
            default_stage_repo_params(),
            STAGE_REPO_WALK_LIMITS,
        )?;
        tracing::info!(
            target: "glyph_host::repo",
            dir = %canon_dir.display(),
            source_files = prefetched.walk.files.len(),
            source_bytes = prefetched.walk.total_bytes,
            dirs_visited = prefetched.walk.dirs_visited,
            walk_ms = prefetched.walk.walk_dur.as_secs_f64() * 1000.0,
            "repo single-pass walk passed"
        );

        let dir_label = title.unwrap_or_else(|| default_ready_title(&repo_dir));

        let max_dim = gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .min(MAX_SCENE_PX);
        let w = initial_px.0.clamp(MIN_SCENE_PX, max_dim);
        let h = initial_px.1.clamp(MIN_SCENE_PX, max_dim);
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let (scene, renderer) = build_repo_scene_and_renderer_from_prefetched(
            gpu,
            &canon_dir,
            prefetched,
            w,
            h,
            &shared_pipelines,
            &shared_atlas,
        )?;
        let target = OffscreenTarget::new(gpu, w, h);
        compositor.register_texture(texture_id, target.compositor_view());

        let meta = SurfaceMeta {
            title: dir_label.clone(),
            app_id: "glyph.repo3d".to_owned(),
            kind: ContentKind::Scene3D,
            constraints: SizeConstraints {
                min_width: 240.0,
                min_height: 180.0,
                ..SizeConstraints::default()
            },
            initial_depth: DEFAULT_SCENE_DEPTH,
            takes_key_focus: true,
        };

        Ok(Self {
            surface_id,
            texture_id,
            repo_dir,
            canon_dir,
            ready_title: dir_label,
            meta,
            active_load: None,
            loader: None,
            last_load_id: 0,
            reload_pose: None,
            runtime: MainThreadOnly::new(SceneGpuRuntime {
                ready: Some(ReadyScene {
                    scene,
                    renderer: Some(renderer),
                    target: Some(target),
                }),
                shared_pipelines: Some(shared_pipelines),
                shared_atlas: Some(shared_atlas),
            }),
            viewport: SceneViewportState::new((w, h)),
            focused: false,
            visible: true,
            dirty: true,
            texture_registered: true,
            registered_emitted: false,
            pending_ack: None,
            commit_serial: 0,
            content_gen: 1,
            input: SceneInputState::default(),
        })
    }

    /// Create an instant lightweight loading placeholder [`Scene3DProvider`] without running
    /// any filesystem walk, HyperLayout, or GPU allocation on the UI thread.
    ///
    /// Call [`Self::start_async_load`] once the window is registered in `WmState`, and
    /// [`Self::finish_async_load`] when its [`RepoLoadCompletion`] arrives.
    #[expect(
        clippy::too_many_arguments,
        reason = "loading placeholder needs surface/texture IDs, paths, title, viewport limits, shared GPU handles, walk bounds, and event-driven wake channel"
    )]
    pub fn new_loading(
        surface_id: SurfaceId,
        texture_id: u64,
        repo_dir: PathBuf,
        canon_dir: PathBuf,
        title: Option<String>,
        initial_px: (u32, u32),
        max_texture_dim: u32,
        shared_pipelines: Arc<Mutex<DerivedPipelines>>,
        shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
        limits: RepoWalkLimits,
        tx: mpsc::Sender<RepoLoadCompletion>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let ready_title = title.unwrap_or_else(|| default_ready_title(&repo_dir));
        let loading_title = default_loading_title(&repo_dir);
        let max_dim = max_texture_dim.min(MAX_SCENE_PX);
        let w = initial_px.0.clamp(MIN_SCENE_PX, max_dim);
        let h = initial_px.1.clamp(MIN_SCENE_PX, max_dim);
        let meta = SurfaceMeta {
            title: loading_title,
            app_id: "glyph.repo3d".to_owned(),
            kind: ContentKind::Scene3D,
            constraints: SizeConstraints {
                min_width: 240.0,
                min_height: 180.0,
                ..SizeConstraints::default()
            },
            initial_depth: DEFAULT_SCENE_DEPTH,
            takes_key_focus: true,
        };
        Self {
            surface_id,
            texture_id,
            repo_dir,
            canon_dir,
            ready_title,
            meta,
            active_load: Some(ActiveRepoLoad {
                load_id: 1,
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            loader: Some(RepoLoader {
                limits,
                tx,
                wake,
                #[cfg(test)]
                on_stage: None,
            }),
            last_load_id: 1,
            reload_pose: None,
            runtime: MainThreadOnly::new(SceneGpuRuntime {
                ready: None,
                shared_pipelines: Some(shared_pipelines),
                shared_atlas: Some(shared_atlas),
            }),
            viewport: SceneViewportState::new((w, h)),
            focused: false,
            visible: true,
            dirty: false,
            texture_registered: false,
            registered_emitted: false,
            pending_ack: None,
            commit_serial: 0,
            content_gen: 1,
            input: SceneInputState::default(),
        }
    }

    /// Launch the background walk + HyperLayout worker thread for this loading provider.
    pub fn start_async_load(&self, home: SlotHome) {
        let (Some(active), Some(loader)) = (self.active_load.as_ref(), self.loader.as_ref()) else {
            return;
        };
        let Some(shared_atlas) = self.runtime.get().shared_atlas.as_ref() else {
            return;
        };
        RepoLoadJob {
            surface_id: self.surface_id,
            load_id: active.load_id,
            repo_dir: self.repo_dir.clone(),
            canon_dir: self.canon_dir.clone(),
            home,
            shared_atlas: Arc::clone(shared_atlas),
            limits: loader.limits,
            cancel: Arc::clone(&active.cancel),
            tx: loader.tx.clone(),
            wake: Arc::clone(&loader.wake),
            #[cfg(test)]
            on_stage: loader.on_stage.clone(),
        }
        .spawn();
    }

    /// Attach a test synchronization hook invoked on the background worker at `"before_walk"`
    /// and `"after_walk"` (used for deterministic barrier-based tests with zero sleeps).
    #[cfg(test)]
    pub fn set_test_load_stage_hook(&mut self, hook: RepoLoadStageHook) {
        if let Some(loader) = self.loader.as_mut() {
            loader.on_stage = Some(hook);
        }
    }

    /// Whether this provider is still waiting on its background `+Repo` loader thread.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.active_load.is_some()
    }

    /// Final window title once the 3D scene finishes loading (also used for state persistence
    /// so closing Stage mid-load never saves `"Loading ..."` into `state.json`).
    #[must_use]
    pub fn ready_title(&self) -> &str {
        &self.ready_title
    }

    /// True when `load_id` matches this provider's currently active background load.
    #[must_use]
    pub fn matches_active_load(&self, load_id: u64) -> bool {
        self.active_load
            .as_ref()
            .is_some_and(|a| a.load_id == load_id)
    }

    /// Cancel any in-flight background worker (called on window close, drop, or Stage exit).
    pub fn cancel_pending_load(&mut self) {
        if let Some(active) = self.active_load.take() {
            active.cancel.store(true, Ordering::Release);
        }
    }

    /// Complete an asynchronous background load on the main UI thread: build `GlyphScene`,
    /// `GlyphRenderer`, and `OffscreenTarget`, register the texture with `compositor`, and
    /// transition smoothly from loading placeholder to live 3D scene.
    ///
    /// Returns `Some(ready_title)` when attached, or `None` if `load_id` was stale.
    pub fn finish_async_load(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        load_id: u64,
        payload: StagedRepoPayload,
    ) -> Option<String> {
        if !self.matches_active_load(load_id) {
            return None;
        }
        self.active_load = None;

        let (w, h) = self
            .viewport
            .clamped_target_px(gpu.device.limits().max_texture_dimension_2d);
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let (mut scene, renderer) =
            build_scene_from_staged_payload(gpu, payload, w, h, &shared_pipelines, &shared_atlas);
        // A scene loaded again looks from where the one it replaces did.
        if let Some((eye, yaw, pitch)) = self.reload_pose.take() {
            scene.set_cam_pose(eye, yaw, pitch);
        }
        let target = OffscreenTarget::new(gpu, w, h);
        compositor.register_texture(self.texture_id, target.compositor_view());

        self.viewport.rendered_px = (target.width, target.height);
        self.texture_registered = true;
        self.dirty = true;
        self.content_gen += 1;
        self.meta.title = self.ready_title.clone();

        let rt = self.runtime.get_mut();
        rt.ready = Some(ReadyScene {
            scene,
            renderer: Some(renderer),
            target: Some(target),
        });
        rt.shared_pipelines = Some(shared_pipelines);
        rt.shared_atlas = Some(shared_atlas);
        Some(self.ready_title.clone())
    }

    #[must_use]
    pub fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    /// Borrow the host-shared `@group(1)` GPU glyph + sparse colour-emoji atlas bound to this
    /// 3D repo scene (`None` only for headless mock test scenes).
    #[cfg(test)]
    #[must_use]
    pub fn shared_atlas(&self) -> Option<&Arc<Mutex<SharedGlyphAtlas>>> {
        self.runtime.get().shared_atlas.as_ref()
    }

    /// Borrow the host-shared unified glyph-field pipeline cache bound to this 3D repo scene
    /// (`None` only for headless mock test scenes).
    #[cfg(test)]
    #[must_use]
    pub fn shared_pipelines(&self) -> Option<&Arc<Mutex<DerivedPipelines>>> {
        self.runtime.get().shared_pipelines.as_ref()
    }

    /// Whether the window is showing the picture a scene drew before it was dropped to be
    /// loaded again: no scene now, and its texture still with the compositor. A load that
    /// fails then leaves a window worth keeping.
    #[must_use]
    pub fn shows_its_last_picture(&self) -> bool {
        self.texture_registered && self.runtime.get().ready.is_none()
    }

    /// The size in pixels of the picture the scene draws into.
    #[cfg(test)]
    #[must_use]
    pub fn rendered_px(&self) -> (u32, u32) {
        self.viewport.rendered_px
    }

    /// Current 3D fly camera pose `(eye, yaw, pitch)` in radians, if supported by the scene.
    #[cfg(test)]
    #[must_use]
    pub fn cam_pose(&self) -> Option<([f32; 3], f32, f32)> {
        self.runtime
            .get()
            .ready
            .as_ref()
            .and_then(|r| r.scene.cam_pose())
    }

    /// Pin the 3D fly camera pose `(eye, yaw, pitch)` in radians and mark the surface dirty.
    pub fn set_cam_pose(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
            ready.scene.set_cam_pose(eye, yaw, pitch);
            self.dirty = true;
        }
    }

    /// Has the scene laid out again against `compositor`'s shared glyph atlas, after that was
    /// replaced (a font weight change, or a rebuild of a full one): every slot number the
    /// scene holds is void.
    ///
    /// Off the frame's thread: any load in flight is cancelled, a ready scene is dropped with
    /// its renderer, and a new background load starts, as when the window was opened. Until it
    /// finishes the window shows the picture the scene last drew (the compositor holds that
    /// texture), and the new scene looks from where the old one did. Walking and laying out a
    /// repository takes as long as opening it did, and a rebuild can follow a program's output
    /// every few seconds: the frame's thread is not the place for it.
    ///
    /// If that load fails (the directory is gone, or has outgrown the limits) the window stays
    /// on its last picture, with no scene, and the next replacement tries again.
    ///
    /// A scene built in place (only tests make one) has no loader, and is built again in place.
    pub fn reload_for_shared_atlas(
        &mut self,
        gpu: &GpuContext,
        compositor: &StageCompositor,
    ) -> Result<(), String> {
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());

        if self.loader.is_some() {
            if let Some(prev) = self.active_load.take() {
                prev.cancel.store(true, Ordering::Release);
            }
            // Keys and a drag held now are let go: with no scene, input is not looked at, and
            // their release would be missed (a camera flying on, or turning with no button
            // down, once the new scene is there).
            self.release_all_fly_keys();
            self.input.clear_drag();
            {
                let rt = self.runtime.get_mut();
                // No scene here means one is already being loaded again: the pose kept then
                // still stands.
                if let Some(pose) = rt.ready.take().and_then(|ready| ready.scene.cam_pose()) {
                    self.reload_pose = Some(pose);
                }
                rt.shared_pipelines = Some(shared_pipelines);
                rt.shared_atlas = Some(shared_atlas);
            }
            self.last_load_id = self.last_load_id.wrapping_add(1).max(1);
            self.active_load = Some(ActiveRepoLoad {
                load_id: self.last_load_id,
                cancel: Arc::new(AtomicBool::new(false)),
            });
            self.start_async_load(SlotHome::of(gpu));
            return Ok(());
        }

        let (w, h) = self.viewport.rendered_px;
        let saved_pose = self
            .runtime
            .get()
            .ready
            .as_ref()
            .and_then(|r| r.scene.cam_pose());
        let prefetched = walk_only_prefetched_with_limits(
            &self.canon_dir,
            default_stage_repo_params(),
            STAGE_REPO_WALK_LIMITS,
        )
        .map_err(format_stage_walk_error)?;
        let (mut scene, renderer) = build_repo_scene_and_renderer_from_prefetched(
            gpu,
            &self.canon_dir,
            prefetched,
            w,
            h,
            &shared_pipelines,
            &shared_atlas,
        )?;
        if let Some((eye, yaw, pitch)) = saved_pose {
            scene.set_cam_pose(eye, yaw, pitch);
        }
        let rt = self.runtime.get_mut();
        let target = rt.ready.take().and_then(|r| r.target);
        rt.ready = Some(ReadyScene {
            scene,
            renderer: Some(renderer),
            target,
        });
        rt.shared_pipelines = Some(shared_pipelines);
        rt.shared_atlas = Some(shared_atlas);
        self.dirty = true;
        Ok(())
    }
}
