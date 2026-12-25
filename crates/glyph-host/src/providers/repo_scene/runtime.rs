//! Main-thread GPU/engine ownership guard, offscreen render target allocation, and `GlyphScene`
//! + `SceneRenderer` builders for [`super::Scene3DProvider`].

use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

use glyph_engine::{
    try_build_scene_with_options, CameraMode, GlyphScene, SceneChoice, SceneCullOptions, SceneLike,
    SceneLoad, SceneRenderer,
};
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::gpu::GpuContext;
use glyph_layout::repo::{PrefetchedRepo, RepoLayoutMode, Strategy};
use glyph_text::SharedGlyphAtlas;

use super::loader::StagedRepoPayload;
use super::preflight::default_stage_repo_params;

/// Default 3D slab depth for a Repo scene window in world units.
pub const DEFAULT_SCENE_DEPTH: f32 = 240.0;
/// Color format of offscreen 3D scene targets (matches `glyph-engine` pooled-target copy path).
pub const SCENE_COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Depth format of offscreen 3D scene targets (reverse-Z `Depth32Float`).
pub const SCENE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

pub(super) const MIN_SCENE_PX: u32 = 64;
pub(super) const MAX_SCENE_PX: u32 = 4096;

/// Guard allowing `!Send` single-thread engine/renderer objects to reside inside a
/// `SurfaceProvider: Send` while guaranteeing they are only ever touched on their owning thread.
pub(super) struct MainThreadOnly<T> {
    owner: ThreadId,
    value: ManuallyDrop<T>,
}

impl<T> MainThreadOnly<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            owner: thread::current().id(),
            value: ManuallyDrop::new(value),
        }
    }

    fn assert_owner(&self) {
        assert_eq!(
            thread::current().id(),
            self.owner,
            "Scene3DProvider GPU/engine state accessed from non-owner thread"
        );
    }

    pub(super) fn get(&self) -> &T {
        self.assert_owner();
        &self.value
    }

    pub(super) fn get_mut(&mut self) -> &mut T {
        self.assert_owner();
        &mut self.value
    }
}

impl<T> Drop for MainThreadOnly<T> {
    fn drop(&mut self) {
        if thread::current().id() == self.owner {
            // SAFETY: We verified we are on the single owning thread that created `value`,
            // and `Drop::drop` runs at most once.
            unsafe {
                ManuallyDrop::drop(&mut self.value);
            }
        }
        // If ever dropped on a different thread, leak rather than violate thread-affinity of `!Send`.
    }
}

// SAFETY: `MainThreadOnly<T>` never exposes `&T`, `&mut T`, or drops `T` on any thread other
// than `self.owner` (checked at runtime on every access and in `Drop`).
unsafe impl<T> Send for MainThreadOnly<T> {}

pub(super) struct OffscreenTarget {
    pub(super) color_texture: wgpu::Texture,
    pub(super) color_view: wgpu::TextureView,
    pub(super) depth_view: wgpu::TextureView,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl OffscreenTarget {
    pub(super) fn new(gpu: &GpuContext, width: u32, height: u32) -> Self {
        let w = width.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        let h = height.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
        let color_texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph-host-scene3d-color"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: SCENE_COLOR_FORMAT,
            // COPY_DST is required by `GlyphScene`'s pooled-target copy composite;
            // TEXTURE_BINDING lets `StageCompositor` sample the scene quad.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, SCENE_DEPTH_FORMAT, w, h);
        Self {
            color_texture,
            color_view,
            depth_view,
            width: w,
            height: h,
        }
    }

    pub(super) fn compositor_view(&self) -> wgpu::TextureView {
        self.color_texture
            .create_view(&wgpu::TextureViewDescriptor::default())
    }
}

pub(super) struct ReadyScene {
    pub(super) scene: Box<dyn SceneLike>,
    pub(super) renderer: Option<Box<dyn SceneRenderer>>,
    pub(super) target: Option<OffscreenTarget>,
}

pub(super) struct SceneGpuRuntime {
    pub(super) ready: Option<ReadyScene>,
    pub(super) shared_pipelines: Option<Arc<Mutex<DerivedPipelines>>>,
    pub(super) shared_atlas: Option<Arc<Mutex<SharedGlyphAtlas>>>,
}

pub(super) type BuiltScene = (Box<dyn SceneLike>, Box<dyn SceneRenderer>);

pub(super) fn stage_repo_scene_choice(repo_dir: &Path) -> SceneChoice {
    let params = default_stage_repo_params();
    SceneChoice::Repo {
        dir: repo_dir.to_path_buf(),
        strategy: Strategy::Hyper,
        focus: None,
        wrap_mode: params.wrap_mode,
        z_wrap_spacing: params.z_wrap_spacing,
        cluster_mode: params.cluster_mode,
        tab_width: params.tab_width,
        layout_mode: params.layout_mode,
        emoji_sheet: glyph_text::default_emoji_sheet(),
    }
}

pub(super) fn build_repo_scene_and_renderer_from_prefetched(
    gpu: &GpuContext,
    repo_dir: &Path,
    prefetched: PrefetchedRepo,
    width: u32,
    height: u32,
    shared_pipelines: &Arc<Mutex<DerivedPipelines>>,
    shared_atlas: &Arc<Mutex<SharedGlyphAtlas>>,
) -> Result<BuiltScene, String> {
    let choice = stage_repo_scene_choice(repo_dir);

    let load = SceneLoad::of(gpu)
        .with_shared(Arc::clone(shared_pipelines), Arc::clone(shared_atlas))
        .with_prefetched_repo(prefetched);
    let mut scene =
        try_build_scene_with_options(&load, &choice, CameraMode::Fly, SceneCullOptions::default())?;
    scene.set_viewport(width, height);
    let renderer = scene.make_renderer_shared(
        gpu,
        SCENE_COLOR_FORMAT,
        Arc::clone(shared_pipelines),
        Arc::clone(shared_atlas),
    );
    Ok((scene, renderer))
}

pub(super) fn build_scene_from_staged_payload(
    gpu: &GpuContext,
    payload: StagedRepoPayload,
    width: u32,
    height: u32,
    shared_pipelines: &Arc<Mutex<DerivedPipelines>>,
    shared_atlas: &Arc<Mutex<SharedGlyphAtlas>>,
) -> BuiltScene {
    let cull_opts = SceneCullOptions::default();
    let mut scene = GlyphScene::new_shared(
        Arc::clone(shared_pipelines),
        Arc::clone(shared_atlas),
        payload.trie,
        payload.staged,
        CameraMode::Fly,
        cull_opts.cull,
        cull_opts.field_mode,
    );
    scene.set_file_backgrounds(cull_opts.file_backgrounds);
    scene.set_file_bg_color(cull_opts.file_bg_color);
    if let Some(lod) = cull_opts.lod_min_px {
        scene.set_lod_min_px(lod);
    }
    let greek_mode = if !cull_opts.greeking {
        0
    } else if cull_opts.greek_pure {
        2
    } else {
        1
    };
    scene.set_greek_mode(greek_mode);
    if let Some(onset) = cull_opts.greek_onset_px {
        scene.set_greek_onset_px(onset);
    }
    scene.set_environment(cull_opts.environment, cull_opts.ground_y);
    scene.set_probe_layout_mode(RepoLayoutMode::Shelf);
    scene.set_probe_strategy(Strategy::Hyper);
    let mut scene: Box<dyn SceneLike> = Box::new(scene);
    scene.set_viewport(width, height);
    // Lock ordering invariant inside `make_renderer_shared`: acquires `shared_pipelines`
    // before `shared_atlas`.
    let renderer = scene.make_renderer_shared(
        gpu,
        SCENE_COLOR_FORMAT,
        Arc::clone(shared_pipelines),
        Arc::clone(shared_atlas),
    );
    (scene, renderer)
}
