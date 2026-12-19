//! Live 3D `glyph-engine` Repo [`SurfaceProvider`] rendering into an offscreen
//! `Rgba8UnormSrgb` + `Depth32Float` render target registered with `glyph-compose`.

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};

use glyph_compose::StageCompositor;
use glyph_engine::scene::{FrameTarget, SceneKey};
use glyph_engine::{
    try_build_scene_with_options, CameraMode, SceneChoice, SceneCullOptions, SceneLike, SceneLoad,
    SceneRenderer,
};
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::gpu::GpuContext;
use glyph_layout::repo::{RepoLayoutMode, Strategy, MAX_FILE_BYTES, SKIP_DIRS, SOURCE_EXTENSIONS};
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_text::fold::{ClusterMode, TabWidth, WrapMode};
use glyph_text::SharedGlyphAtlas;
use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId};

/// Default 3D slab depth for a Repo scene window in world units.
pub const DEFAULT_SCENE_DEPTH: f32 = 240.0;
/// Color format of offscreen 3D scene targets (matches `glyph-engine` pooled-target copy path).
pub const SCENE_COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// Depth format of offscreen 3D scene targets (reverse-Z `Depth32Float`).
pub const SCENE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

const MIN_SCENE_PX: u32 = 64;
const MAX_SCENE_PX: u32 = 4096;
const CLICK_DRAG_THRESHOLD_PX: f32 = 4.0;

/// Maximum supported source files accepted by Stage's interactive 3D Repo loader preflight.
pub const MAX_STAGE_REPO_FILES: usize = 50_000;
/// Maximum total source bytes accepted by Stage's interactive 3D Repo loader preflight (512 MiB).
pub const MAX_STAGE_REPO_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum directories visited during Stage's interactive 3D Repo preflight walk.
pub const MAX_STAGE_REPO_DIRS: usize = 25_000;

/// Summary counts returned by [`validate_stage_repo_dir`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepoPreflightStats {
    pub source_files: usize,
    pub source_bytes: u64,
    pub dirs_visited: usize,
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Validate a target directory before launching Stage's 3D Repo loader:
/// - rejects non-directories, filesystem root (`/`), and `$HOME` outright;
/// - performs a fast metadata-only bounded walk enforcing [`MAX_STAGE_REPO_FILES`],
///   [`MAX_STAGE_REPO_BYTES`], and [`MAX_STAGE_REPO_DIRS`] before HyperLayout runs.
pub fn validate_stage_repo_dir(dir: &Path) -> Result<RepoPreflightStats, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    validate_stage_repo_dir_with_limits(
        dir,
        home.as_deref(),
        MAX_STAGE_REPO_FILES,
        MAX_STAGE_REPO_BYTES,
        MAX_STAGE_REPO_DIRS,
    )
}

/// Parameterized version of [`validate_stage_repo_dir`] for deterministic unit tests.
pub fn validate_stage_repo_dir_with_limits(
    dir: &Path,
    home: Option<&Path>,
    max_files: usize,
    max_bytes: u64,
    max_dirs: usize,
) -> Result<RepoPreflightStats, String> {
    if !dir.is_dir() {
        return Err(format!(
            "repo scene path is not a directory: {}",
            dir.display()
        ));
    }

    let canon = canonical_or_raw(dir);
    if canon.parent().is_none() {
        return Err(
            "refusing to open filesystem root '/' as a 3D repo — use Command Palette 'repo <path>'"
                .to_owned(),
        );
    }
    if let Some(home_dir) = home {
        let canon_home = canonical_or_raw(home_dir);
        if canon == canon_home {
            return Err(format!(
                "refusing to open home directory '{}' as a 3D repo — use Command Palette 'repo <path>'",
                canon.display()
            ));
        }
    }

    let mut stats = RepoPreflightStats::default();
    let mut stack: Vec<PathBuf> = vec![canon.clone()];
    while let Some(current) = stack.pop() {
        let rd = match std::fs::read_dir(&current) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        stats.dirs_visited += 1;
        if stats.dirs_visited > max_dirs {
            return Err(format!(
                "repo '{}' exceeds Stage preflight limit (>{max_dirs} directories) — open a narrower repository subdirectory",
                canon.display()
            ));
        }
        for entry in rd.flatten() {
            let file_name_os = entry.file_name();
            let Some(name) = file_name_os.to_str() else {
                continue;
            };
            if name.starts_with('.') && name != ".github" {
                continue;
            }
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if SKIP_DIRS.contains(&name) {
                    continue;
                }
                stack.push(entry.path());
            } else if ft.is_file() {
                let Some((_, ext)) = name.rsplit_once('.') else {
                    continue;
                };
                let ext_lower = ext.to_ascii_lowercase();
                if !SOURCE_EXTENSIONS.contains(&ext_lower.as_str()) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let len = meta.len();
                if len > MAX_FILE_BYTES {
                    continue;
                }
                stats.source_files += 1;
                stats.source_bytes = stats.source_bytes.saturating_add(len);
                if stats.source_files > max_files {
                    return Err(format!(
                        "repo '{}' exceeds Stage preflight limit (>{max_files} source files) — open a narrower repository subdirectory",
                        canon.display()
                    ));
                }
                if stats.source_bytes > max_bytes {
                    let max_mib = max_bytes / (1024 * 1024);
                    return Err(format!(
                        "repo '{}' exceeds Stage preflight limit (>{max_mib} MiB of source text) — open a narrower repository subdirectory",
                        canon.display()
                    ));
                }
            }
        }
    }

    Ok(stats)
}

/// Resolve the default repository directory for interactive `+Repo` / `SpawnRepoScene`:
/// 1. Explicit `--stage-repo` (`configured`) always wins.
/// 2. Otherwise search upward from `cwd` for a `.git` directory/file, stopping strictly BELOW
///    `home` and filesystem root (`/`). Returns `None` when no safe git repository root is found.
#[must_use]
pub fn resolve_default_repo_dir(
    configured: Option<&Path>,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = configured {
        return Some(dir.to_path_buf());
    }
    let start = cwd?;
    if !start.is_dir() {
        return None;
    }
    let canon_home = home.map(canonical_or_raw);
    let mut cur = canonical_or_raw(start);
    loop {
        cur.parent()?;
        if canon_home.as_ref().is_some_and(|h| *h == cur) {
            return None;
        }
        if cur.join(".git").exists() {
            return Some(cur);
        }
        cur = cur.parent()?.to_path_buf();
    }
}

/// Guard allowing `!Send` single-thread engine/renderer objects to reside inside a
/// `SurfaceProvider: Send` while guaranteeing they are only ever touched on their owning thread.
struct MainThreadOnly<T> {
    owner: ThreadId,
    value: ManuallyDrop<T>,
}

impl<T> MainThreadOnly<T> {
    fn new(value: T) -> Self {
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

    fn get(&self) -> &T {
        self.assert_owner();
        &self.value
    }

    fn get_mut(&mut self) -> &mut T {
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

struct OffscreenTarget {
    color_texture: wgpu::Texture,
    color_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    width: u32,
    height: u32,
}

impl OffscreenTarget {
    fn new(gpu: &GpuContext, width: u32, height: u32) -> Self {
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

    fn compositor_view(&self) -> wgpu::TextureView {
        self.color_texture
            .create_view(&wgpu::TextureViewDescriptor::default())
    }
}

struct SceneGpuRuntime {
    scene: Box<dyn SceneLike>,
    renderer: Option<Box<dyn SceneRenderer>>,
    target: Option<OffscreenTarget>,
    shared_pipelines: Option<Arc<Mutex<DerivedPipelines>>>,
    shared_atlas: Option<Arc<Mutex<SharedGlyphAtlas>>>,
}

type BuiltScene = (Box<dyn SceneLike>, Box<dyn SceneRenderer>);

fn build_repo_scene_and_renderer(
    gpu: &GpuContext,
    repo_dir: &Path,
    width: u32,
    height: u32,
    shared_pipelines: &Arc<Mutex<DerivedPipelines>>,
    shared_atlas: &Arc<Mutex<SharedGlyphAtlas>>,
) -> Result<BuiltScene, String> {
    let choice = SceneChoice::Repo {
        dir: repo_dir.to_path_buf(),
        strategy: Strategy::Hyper,
        focus: None,
        wrap_mode: WrapMode::Back,
        z_wrap_spacing: 0.0,
        cluster_mode: ClusterMode::Leader,
        tab_width: TabWidth::new(4).unwrap_or(TabWidth::ONE_CELL),
        layout_mode: RepoLayoutMode::Shelf,
        emoji_sheet: glyph_text::default_emoji_sheet(),
    };

    let load =
        SceneLoad::of(gpu).with_shared(Arc::clone(shared_pipelines), Arc::clone(shared_atlas));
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

/// Interactive 3D `glyph-engine` Repo provider implementing [`glyph_port::SurfaceProvider`].
pub struct Scene3DProvider {
    surface_id: SurfaceId,
    texture_id: u64,
    repo_dir: PathBuf,
    meta: SurfaceMeta,
    runtime: MainThreadOnly<SceneGpuRuntime>,
    desired_px: (u32, u32),
    rendered_px: (u32, u32),
    scale_factor: f32,
    focused: bool,
    visible: bool,
    dirty: bool,
    registered_emitted: bool,
    pending_ack: Option<ConfigureSerial>,
    commit_serial: u64,
    content_gen: u64,
    held_fly_keys: Vec<SceneKey>,
    pointer_pos: (f32, f32),
    drag_origin: Option<(f32, f32)>,
    drag_button: Option<MouseButton>,
    dragged: bool,
}

impl Scene3DProvider {
    /// Load a live 3D `glyph-engine` Repo scene for `dir` and build its GPU renderer.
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
        let preflight = validate_stage_repo_dir(&repo_dir)?;
        tracing::info!(
            target: "glyph_host::repo",
            dir = %repo_dir.display(),
            source_files = preflight.source_files,
            source_bytes = preflight.source_bytes,
            dirs_visited = preflight.dirs_visited,
            "repo preflight passed"
        );

        let dir_label = title.unwrap_or_else(|| {
            repo_dir
                .file_name()
                .and_then(|s| s.to_str())
                .map_or_else(|| "Repo 3D".to_owned(), |name| format!("3D: {name}"))
        });

        let max_dim = gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .min(MAX_SCENE_PX);
        let w = initial_px.0.clamp(MIN_SCENE_PX, max_dim);
        let h = initial_px.1.clamp(MIN_SCENE_PX, max_dim);
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let (scene, renderer) =
            build_repo_scene_and_renderer(gpu, &repo_dir, w, h, &shared_pipelines, &shared_atlas)?;
        let target = OffscreenTarget::new(gpu, w, h);
        compositor.register_texture(texture_id, target.compositor_view());

        let meta = SurfaceMeta {
            title: dir_label,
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
            meta,
            runtime: MainThreadOnly::new(SceneGpuRuntime {
                scene,
                renderer: Some(renderer),
                target: Some(target),
                shared_pipelines: Some(shared_pipelines),
                shared_atlas: Some(shared_atlas),
            }),
            desired_px: (w, h),
            rendered_px: (w, h),
            scale_factor: 1.0,
            focused: false,
            visible: true,
            dirty: true,
            registered_emitted: false,
            pending_ack: None,
            commit_serial: 0,
            content_gen: 1,
            held_fly_keys: Vec::new(),
            pointer_pos: (0.0, 0.0),
            drag_origin: None,
            drag_button: None,
            dragged: false,
        })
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

    /// Current 3D fly camera pose `(eye, yaw, pitch)` in radians, if supported by the scene.
    #[cfg(test)]
    #[must_use]
    pub fn cam_pose(&self) -> Option<([f32; 3], f32, f32)> {
        self.runtime.get().scene.cam_pose()
    }

    /// Pin the 3D fly camera pose `(eye, yaw, pitch)` in radians and mark the surface dirty.
    #[cfg(test)]
    pub fn set_cam_pose(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        self.runtime.get_mut().scene.set_cam_pose(eye, yaw, pitch);
        self.dirty = true;
    }

    /// Rebuild the underlying 3D scene and shared [`SceneRenderer`] against `compositor`'s
    /// refreshed [`SharedGlyphAtlas`] (for example after `set_text_render_config` invoked
    /// `SharedGlyphAtlas::replace_font_atlas`), preserving camera pose and viewport dimensions.
    pub fn reload_for_shared_atlas(
        &mut self,
        gpu: &GpuContext,
        compositor: &StageCompositor,
    ) -> Result<(), String> {
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let (w, h) = self.rendered_px;
        let saved_pose = self.runtime.get().scene.cam_pose();
        let (mut scene, renderer) = build_repo_scene_and_renderer(
            gpu,
            &self.repo_dir,
            w,
            h,
            &shared_pipelines,
            &shared_atlas,
        )?;
        if let Some((eye, yaw, pitch)) = saved_pose {
            scene.set_cam_pose(eye, yaw, pitch);
        }
        let rt = self.runtime.get_mut();
        rt.scene = scene;
        rt.renderer = Some(renderer);
        rt.shared_pipelines = Some(shared_pipelines);
        rt.shared_atlas = Some(shared_atlas);
        self.dirty = true;
        Ok(())
    }

    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        self.scale_factor = scale_factor.max(0.25);
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.visible && (self.dirty || !self.held_fly_keys.is_empty())
    }

    /// Resize the offscreen render target if `Configure` changed dimensions, render `GlyphScene`
    /// into it when dirty or animating, and keep `StageCompositor`'s texture view up to date.
    pub fn render_if_needed(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        elapsed_secs: f32,
    ) -> bool {
        if !self.visible {
            return false;
        }
        let needs_resize = self.rendered_px != self.desired_px;
        if !self.dirty && !needs_resize && self.held_fly_keys.is_empty() {
            return false;
        }

        let max_dim = gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .min(MAX_SCENE_PX);
        let (w, h) = (
            self.desired_px.0.clamp(MIN_SCENE_PX, max_dim),
            self.desired_px.1.clamp(MIN_SCENE_PX, max_dim),
        );
        let rt = self.runtime.get_mut();

        if needs_resize || rt.target.is_none() {
            let new_target = OffscreenTarget::new(gpu, w, h);
            compositor.register_texture(self.texture_id, new_target.compositor_view());
            rt.scene.set_viewport(new_target.width, new_target.height);
            self.rendered_px = (new_target.width, new_target.height);
            rt.target = Some(new_target);
        }

        let (Some(renderer), Some(target)) = (rt.renderer.as_mut(), rt.target.as_ref()) else {
            self.dirty = false;
            return false;
        };

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-host-scene3d-render"),
            });
        let frame_target = FrameTarget {
            color_view: &target.color_view,
            color_texture: &target.color_texture,
            color_format: SCENE_COLOR_FORMAT,
            depth_view: &target.depth_view,
            width: target.width,
            height: target.height,
        };
        renderer.render(gpu, &mut encoder, &frame_target, &*rt.scene, elapsed_secs);
        gpu.queue.submit(std::iter::once(encoder.finish()));

        self.dirty = false;
        self.content_gen += 1;
        true
    }

    /// Remove this surface's offscreen texture view from `compositor`.
    pub fn unregister_texture(&mut self, compositor: &mut StageCompositor) {
        compositor.unregister_texture(self.texture_id);
    }

    fn release_all_fly_keys(&mut self) {
        let held: Vec<SceneKey> = std::mem::take(&mut self.held_fly_keys);
        let rt = self.runtime.get_mut();
        for sk in held {
            rt.scene.on_key(sk, false);
        }
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        let scale = self.scale_factor;
        match event {
            SurfaceInput::Key {
                key,
                code,
                pressed,
                mods,
                ..
            } => {
                // Always deliver key releases so fly-camera keys never latch on focus loss.
                if pressed && (mods.ctrl || mods.super_key) {
                    return;
                }
                let mapped = code
                    .as_deref()
                    .and_then(map_scene_key)
                    .or_else(|| map_scene_key(&key));
                if let Some(sk) = mapped {
                    if is_fly_motion_key(sk) {
                        if pressed {
                            if !self.held_fly_keys.contains(&sk) {
                                self.held_fly_keys.push(sk);
                            }
                        } else {
                            self.held_fly_keys.retain(|&k| k != sk);
                        }
                    }
                    self.runtime.get_mut().scene.on_key(sk, pressed);
                    self.dirty = true;
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                let (px, py) = (x * scale, y * scale);
                let (prev_x, prev_y) = self.pointer_pos;
                self.pointer_pos = (px, py);
                let rt = self.runtime.get_mut();
                rt.scene.on_cursor(px, py);

                if let Some(btn) = self.drag_button {
                    let dx = px - prev_x;
                    let dy = py - prev_y;
                    if let Some((ox, oy)) = self.drag_origin {
                        if (px - ox).hypot(py - oy) >= CLICK_DRAG_THRESHOLD_PX {
                            self.dragged = true;
                        }
                    }
                    if matches!(btn, MouseButton::Left | MouseButton::Right)
                        && (self.dragged || btn == MouseButton::Right)
                    {
                        rt.scene.on_mouse_look(dx, dy);
                        self.dirty = true;
                    }
                }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                let (px, py) = (x * scale, y * scale);
                self.pointer_pos = (px, py);
                let rt = self.runtime.get_mut();
                rt.scene.on_cursor(px, py);
                if pressed {
                    self.drag_button = Some(button);
                    self.drag_origin = Some((px, py));
                    self.dragged = false;
                } else {
                    let was_click = button == MouseButton::Left && !self.dragged;
                    self.drag_button = None;
                    self.drag_origin = None;
                    self.dragged = false;
                    if was_click {
                        rt.scene.on_click(px, py);
                        self.dirty = true;
                    }
                }
            }
            SurfaceInput::Scroll { dy, .. } => {
                if dy.abs() > f32::EPSILON {
                    self.runtime.get_mut().scene.on_scroll(dy);
                    self.dirty = true;
                }
            }
            SurfaceInput::PointerLeave => {
                self.drag_button = None;
                self.drag_origin = None;
                self.dragged = false;
            }
            SurfaceInput::Paste(_) => {}
        }
    }
}

impl SurfaceProvider for Scene3DProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }

        let dt = dt_secs.clamp(0.0, 0.1);
        if dt > 0.0 {
            let rt = self.runtime.get_mut();
            rt.scene.tick(dt);
            rt.scene.animate(dt);
            if !self.held_fly_keys.is_empty() {
                self.dirty = true;
            }
        }

        if self.pending_ack.is_some() || (self.visible && self.dirty) {
            self.commit_serial += 1;
            let logical = (
                self.desired_px.0 as f32 / self.scale_factor.max(0.25),
                self.desired_px.1 as f32 / self.scale_factor.max(0.25),
            );
            out.push(SurfaceMessage::Commit {
                surface: self.surface_id,
                serial: self.commit_serial,
                ack_configure: self.pending_ack.take(),
                committed_size: logical,
                content_gen: self.content_gen,
            });
        }

        out
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                let w = ((configure.width * self.scale_factor).round() as u32)
                    .clamp(MIN_SCENE_PX, MAX_SCENE_PX);
                let h = ((configure.height * self.scale_factor).round() as u32)
                    .clamp(MIN_SCENE_PX, MAX_SCENE_PX);
                self.pending_ack = Some(configure.serial);
                if (w, h) != self.desired_px {
                    self.desired_px = (w, h);
                    self.dirty = true;
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                self.visible = visible;
                if visible {
                    self.dirty = true;
                }
            }
            CompositorMessage::Focus { focused, .. } => {
                self.focused = focused;
                if !focused {
                    self.release_all_fly_keys();
                }
            }
            CompositorMessage::Input { event, .. } => {
                self.handle_input(event);
            }
            CompositorMessage::CloseRequested { .. } => {
                self.release_all_fly_keys();
            }
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        Some(ExternalTextureDesc {
            texture_id: self.texture_id,
            width: self.rendered_px.0,
            height: self.rendered_px.1,
            expect_px: self.desired_px,
            premultiplied: false,
        })
    }
}

/// Map a W3C key code / key name from [`SurfaceInput::Key`] into `glyph-engine`'s [`SceneKey`].
#[must_use]
pub fn map_scene_key(key: &str) -> Option<SceneKey> {
    Some(match key {
        "KeyW" | "w" | "W" => SceneKey::W,
        "KeyA" | "a" | "A" => SceneKey::A,
        "KeyS" | "s" | "S" => SceneKey::S,
        "KeyD" | "d" | "D" => SceneKey::D,
        "KeyE" | "e" | "E" => SceneKey::E,
        "KeyR" | "r" | "R" => SceneKey::R,
        "KeyQ" | "q" | "Q" => SceneKey::Q,
        "KeyF" | "f" | "F" => SceneKey::F,
        "KeyH" | "h" | "H" => SceneKey::H,
        "KeyT" | "t" | "T" => SceneKey::T,
        "KeyX" | "x" | "X" => SceneKey::X,
        "KeyB" | "b" | "B" => SceneKey::B,
        "KeyG" | "g" | "G" => SceneKey::G,
        "KeyC" | "c" | "C" => SceneKey::C,
        "KeyV" | "v" | "V" => SceneKey::V,
        "KeyN" | "n" | "N" => SceneKey::N,
        "KeyP" | "p" | "P" => SceneKey::P,
        "BracketLeft" | "[" => SceneKey::BracketLeft,
        "BracketRight" | "]" => SceneKey::BracketRight,
        "ArrowLeft" => SceneKey::ArrowLeft,
        "ArrowRight" => SceneKey::ArrowRight,
        "Comma" | "," => SceneKey::Comma,
        "Period" | "." => SceneKey::Period,
        "Home" => SceneKey::Home,
        "End" => SceneKey::End,
        _ => return None,
    })
}

fn is_fly_motion_key(key: SceneKey) -> bool {
    matches!(
        key,
        SceneKey::W
            | SceneKey::A
            | SceneKey::S
            | SceneKey::D
            | SceneKey::Q
            | SceneKey::E
            | SceneKey::R
            | SceneKey::F
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use glyph_port::Modifiers;
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    impl Scene3DProvider {
        /// Build a headless/mock-friendly `Scene3DProvider` around any [`SceneLike`] (for unit tests).
        fn from_scene_for_test(
            surface_id: SurfaceId,
            texture_id: u64,
            title: impl Into<String>,
            scene: Box<dyn SceneLike>,
            initial_px: (u32, u32),
        ) -> Self {
            let w = initial_px.0.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            let h = initial_px.1.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            Self {
                surface_id,
                texture_id,
                repo_dir: PathBuf::from("."),
                meta: SurfaceMeta {
                    title: title.into(),
                    app_id: "glyph.repo3d".to_owned(),
                    kind: ContentKind::Scene3D,
                    constraints: SizeConstraints::default(),
                    initial_depth: DEFAULT_SCENE_DEPTH,
                    takes_key_focus: true,
                },
                runtime: MainThreadOnly::new(SceneGpuRuntime {
                    scene,
                    renderer: None,
                    target: None,
                    shared_pipelines: None,
                    shared_atlas: None,
                }),
                desired_px: (w, h),
                rendered_px: (w, h),
                scale_factor: 1.0,
                focused: false,
                visible: true,
                dirty: true,
                registered_emitted: false,
                pending_ack: None,
                commit_serial: 0,
                content_gen: 1,
                held_fly_keys: Vec::new(),
                pointer_pos: (0.0, 0.0),
                drag_origin: None,
                drag_button: None,
                dragged: false,
            }
        }
    }

    #[derive(Default)]
    struct RecordedEvents {
        keys: Vec<(SceneKey, bool)>,
        looks: Vec<(f32, f32)>,
        scrolls: Vec<f32>,
        clicks: Vec<(f32, f32)>,
        ticks: usize,
    }

    struct SpyScene {
        log: Arc<Mutex<RecordedEvents>>,
    }

    impl SceneLike for SpyScene {
        fn instance_count(&self) -> u32 {
            0
        }

        fn on_key(&mut self, key: SceneKey, pressed: bool) {
            self.log.lock().expect("lock").keys.push((key, pressed));
        }

        fn on_mouse_look(&mut self, dx: f32, dy: f32) {
            self.log.lock().expect("lock").looks.push((dx, dy));
        }

        fn on_scroll(&mut self, lines: f32) {
            self.log.lock().expect("lock").scrolls.push(lines);
        }

        fn on_click(&mut self, x: f32, y: f32) {
            self.log.lock().expect("lock").clicks.push((x, y));
        }

        fn tick(&mut self, _dt: f32) {
            self.log.lock().expect("lock").ticks += 1;
        }

        fn make_renderer(
            &self,
            _ctx: &GpuContext,
            _color_format: wgpu::TextureFormat,
        ) -> Box<dyn SceneRenderer> {
            unreachable!("not called in unit test")
        }
    }

    #[test]
    fn scene3d_provider_routes_keys_drag_look_scroll_click_and_configure() {
        let log = Arc::new(Mutex::new(RecordedEvents::default()));
        let spy = SpyScene {
            log: Arc::clone(&log),
        };
        let mut provider = Scene3DProvider::from_scene_for_test(
            SurfaceId(5),
            42,
            "Test 3D",
            Box::new(spy),
            (800, 600),
        );
        assert_eq!(provider.meta().kind, ContentKind::Scene3D);
        assert_eq!(provider.meta().initial_depth, DEFAULT_SCENE_DEPTH);

        // Configure updates expect_px and triggers ack on poll.
        provider.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(5),
            configure: WindowConfigure {
                serial: ConfigureSerial(9),
                width: 1024.0,
                height: 768.0,
                depth: DEFAULT_SCENE_DEPTH,
                flags: WindowStateFlags::default(),
            },
        });
        let desc = provider.external_texture().expect("external_texture");
        assert_eq!(desc.texture_id, 42);
        assert_eq!(desc.expect_px, (1024, 768));

        // WASD fly key press + focus loss auto-releases latched fly keys.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::Key {
                key: "KeyW".to_owned(),
                code: Some("KeyW".to_owned()),
                text: Some("w".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        assert!(provider.is_animating());

        // Scroll
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::Scroll {
                dx: 0.0,
                dy: 2.5,
                x: 100.0,
                y: 100.0,
                mods: Modifiers::default(),
            },
        });

        // Left-click without drag -> on_click
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 120.0,
                y: 80.0,
                mods: Modifiers::default(),
            },
        });
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 120.0,
                y: 80.0,
                mods: Modifiers::default(),
            },
        });

        // Drag -> on_mouse_look (no click on release)
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Right,
                pressed: true,
                x: 200.0,
                y: 200.0,
                mods: Modifiers::default(),
            },
        });
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::PointerMotion {
                x: 225.0,
                y: 210.0,
                mods: Modifiers::default(),
            },
        });
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(5),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Right,
                pressed: false,
                x: 225.0,
                y: 210.0,
                mods: Modifiers::default(),
            },
        });

        let msgs = provider.poll(1.0 / 60.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(9)),
                ..
            }
        )));

        // Losing focus releases held W key.
        provider.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(5),
            focused: false,
        });

        let rec = log.lock().expect("lock");
        assert_eq!(rec.keys, vec![(SceneKey::W, true), (SceneKey::W, false)]);
        assert_eq!(rec.scrolls, vec![2.5]);
        assert_eq!(rec.clicks, vec![(120.0, 80.0)]);
        assert_eq!(rec.looks, vec![(25.0, 10.0)]);
        assert_eq!(rec.ticks, 1);
    }

    #[test]
    fn fly_keys_track_physical_code_across_shift_release_and_non_latin() {
        let log = Arc::new(Mutex::new(RecordedEvents::default()));
        let scene = Box::new(SpyScene {
            log: Arc::clone(&log),
        });
        let mut provider =
            Scene3DProvider::from_scene_for_test(SurfaceId(6), 11, "test", scene, (320, 240));

        // Press lowercase "w" with physical code "KeyW", then release uppercase "W" (Shift held).
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(6),
            event: SurfaceInput::Key {
                key: "w".to_owned(),
                code: Some("KeyW".to_owned()),
                text: Some("w".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        assert!(provider.is_animating());

        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(6),
            event: SurfaceInput::Key {
                key: "W".to_owned(),
                code: Some("KeyW".to_owned()),
                text: None,
                pressed: false,
                repeat: false,
                mods: Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            },
        });
        // Clear one-shot dirty flag (no GPU render in unit test); held_fly_keys must now be empty.
        provider.dirty = false;
        assert!(
            !provider.is_animating(),
            "releasing W while Shift is held must unlatch KeyW"
        );

        // Non-Latin logical key with physical code "KeyA" still maps to SceneKey::A.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(6),
            event: SurfaceInput::Key {
                key: "ф".to_owned(),
                code: Some("KeyA".to_owned()),
                text: Some("ф".to_owned()),
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        assert!(provider.is_animating());
        let rec = log.lock().expect("lock");
        assert_eq!(
            rec.keys,
            vec![
                (SceneKey::W, true),
                (SceneKey::W, false),
                (SceneKey::A, true)
            ]
        );
    }

    struct TempTree {
        path: PathBuf,
    }

    impl TempTree {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "glyph-repo-preflight-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp tree");
            Self { path }
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn preflight_refuses_home_root_and_oversized_trees_without_panicking() {
        let tmp = TempTree::new("limits");
        let fake_home = tmp.path.join("home");
        let repo = fake_home.join("dev").join("sample-repo");
        std::fs::create_dir_all(repo.join("src")).expect("create src");
        std::fs::create_dir_all(repo.join("target")).expect("create skipped target");
        std::fs::write(repo.join("src").join("a.rs"), "fn a() {}\n").expect("write a.rs");
        std::fs::write(repo.join("src").join("b.rs"), "fn b() {}\n").expect("write b.rs");
        std::fs::write(repo.join("src").join("ignored.bin"), [0u8; 64]).expect("write bin");
        std::fs::write(repo.join("target").join("gen.rs"), "fn skip() {}\n").expect("write target");

        // Filesystem root is always refused.
        let root_err = validate_stage_repo_dir_with_limits(
            Path::new("/"),
            Some(&fake_home),
            MAX_STAGE_REPO_FILES,
            MAX_STAGE_REPO_BYTES,
            MAX_STAGE_REPO_DIRS,
        )
        .expect_err("filesystem root must be refused");
        assert!(
            root_err.contains("filesystem root"),
            "unexpected: {root_err}"
        );

        // $HOME is always refused even if it contains source files.
        let home_err = validate_stage_repo_dir_with_limits(
            &fake_home,
            Some(&fake_home),
            MAX_STAGE_REPO_FILES,
            MAX_STAGE_REPO_BYTES,
            MAX_STAGE_REPO_DIRS,
        )
        .expect_err("home directory must be refused");
        assert!(
            home_err.contains("home directory"),
            "unexpected: {home_err}"
        );

        // Normal repo passes and skips `target/` and `.bin`.
        let ok = validate_stage_repo_dir_with_limits(&repo, Some(&fake_home), 10, 1024, 10)
            .expect("normal small repo must pass preflight");
        assert_eq!(ok.source_files, 2);
        assert_eq!(ok.source_bytes, 20);

        // File-count cap triggers fast Err.
        let files_err = validate_stage_repo_dir_with_limits(&repo, Some(&fake_home), 1, 1024, 10)
            .expect_err("exceeding max_files must return Err");
        assert!(
            files_err.contains("source files"),
            "unexpected: {files_err}"
        );

        // Byte-count cap triggers fast Err.
        let bytes_err = validate_stage_repo_dir_with_limits(&repo, Some(&fake_home), 10, 15, 10)
            .expect_err("exceeding max_bytes must return Err");
        assert!(
            bytes_err.contains("preflight limit"),
            "unexpected: {bytes_err}"
        );

        // Dir-count cap triggers fast Err.
        let dirs_err = validate_stage_repo_dir_with_limits(&repo, Some(&fake_home), 10, 1024, 1)
            .expect_err("exceeding max_dirs must return Err");
        assert!(dirs_err.contains("directories"), "unexpected: {dirs_err}");
    }

    #[test]
    fn resolve_default_repo_dir_stops_strictly_below_home_and_root() {
        let tmp = TempTree::new("gitroot");
        let fake_home = tmp.path.join("home");
        // Even if $HOME itself has a dotfiles `.git`, it must NEVER be auto-selected.
        std::fs::create_dir_all(fake_home.join(".git")).expect("create home .git");
        let downloads = fake_home.join("Downloads");
        std::fs::create_dir_all(&downloads).expect("create downloads");

        let repo_root = fake_home.join("dev").join("my-repo");
        let repo_sub = repo_root.join("crates").join("core");
        std::fs::create_dir_all(repo_root.join(".git")).expect("create repo .git");
        std::fs::create_dir_all(&repo_sub).expect("create repo subdir");

        let worktree = fake_home.join("dev").join("wt-repo");
        let worktree_sub = worktree.join("src");
        std::fs::create_dir_all(&worktree_sub).expect("create worktree subdir");
        std::fs::write(
            worktree.join(".git"),
            "gitdir: ../my-repo/.git/worktrees/wt\n",
        )
        .expect("write .git file");

        // Explicit --stage-repo always wins.
        let explicit = PathBuf::from("/explicit/repo");
        assert_eq!(
            resolve_default_repo_dir(Some(&explicit), Some(&downloads), Some(&fake_home)),
            Some(explicit)
        );

        // Inside a real git repo walks up to repo root.
        assert_eq!(
            resolve_default_repo_dir(None, Some(&repo_sub), Some(&fake_home)),
            Some(std::fs::canonicalize(&repo_root).unwrap())
        );

        // Worktree `.git` file is also recognized.
        assert_eq!(
            resolve_default_repo_dir(None, Some(&worktree_sub), Some(&fake_home)),
            Some(std::fs::canonicalize(&worktree).unwrap())
        );

        // Non-repo subdir under $HOME stops strictly below $HOME (ignores $HOME/.git).
        assert_eq!(
            resolve_default_repo_dir(None, Some(&downloads), Some(&fake_home)),
            None
        );

        // CWD == $HOME returns None even when $HOME/.git exists.
        assert_eq!(
            resolve_default_repo_dir(None, Some(&fake_home), Some(&fake_home)),
            None
        );

        // CWD == / returns None.
        assert_eq!(
            resolve_default_repo_dir(None, Some(Path::new("/")), Some(&fake_home)),
            None
        );
    }
}
