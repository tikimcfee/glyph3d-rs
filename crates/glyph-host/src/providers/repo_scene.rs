//! Live 3D `glyph-engine` Repo [`SurfaceProvider`] rendering into an offscreen
//! `Rgba8UnormSrgb` + `Depth32Float` render target registered with `glyph-compose`.

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, ThreadId};

use glyph_compose::StageCompositor;
use glyph_engine::repo::walk_only_prefetched_with_limits;
use glyph_engine::scene::{FrameTarget, SceneKey};
use glyph_engine::text_scene::StagedText;
use glyph_engine::{
    try_build_scene_with_options, CameraMode, GlyphScene, RepoWalkError, RepoWalkLimits,
    SceneChoice, SceneCullOptions, SceneLike, SceneLoad, SceneRenderer,
};
use glyph_field_derived::DerivedPipelines;
use glyph_gpu::budget::SlotHome;
use glyph_gpu::gpu::GpuContext;
use glyph_layout::repo::{
    PrefetchedRepo, RepoLayoutMode, RepoParams, Strategy, MAX_FILE_BYTES, SKIP_DIRS,
    SOURCE_EXTENSIONS,
};
use glyph_port::{
    CompositorMessage, ContentKind, ExternalTextureDesc, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_text::fold::{ClusterMode, TabWidth, WrapMode};
use glyph_text::{SharedGlyphAtlas, TrieSnapshot};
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

/// Default single-pass walk bounds enforced by Stage's interactive 3D Repo loader.
pub const STAGE_REPO_WALK_LIMITS: RepoWalkLimits = RepoWalkLimits {
    max_files: MAX_STAGE_REPO_FILES,
    max_bytes: MAX_STAGE_REPO_BYTES,
    max_dirs: MAX_STAGE_REPO_DIRS,
};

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

fn env_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Fast O(1) path-policy guard run synchronously before launching Stage's 3D Repo loader:
/// rejects non-directories, filesystem root (`/`), and `$HOME` with zero filesystem traversal.
pub fn validate_stage_repo_path(dir: &Path) -> Result<PathBuf, String> {
    let home = env_home_dir();
    validate_stage_repo_path_with_home(dir, home.as_deref())
}

/// Parameterized counterpart to [`validate_stage_repo_path`] for deterministic unit tests.
pub fn validate_stage_repo_path_with_home(
    dir: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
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
    Ok(canon)
}

/// Format a [`RepoWalkError`] using Stage's interactive preflight wording so dock/HUD notice
/// labels and user diagnostics remain consistent across sync and async `+Repo` loads.
#[must_use]
pub fn format_stage_walk_error(err: RepoWalkError) -> String {
    match err {
        RepoWalkError::NotADirectory { path } => {
            format!("repo scene path is not a directory: {}", path.display())
        }
        RepoWalkError::TooManyDirs { path, max_dirs, .. } => format!(
            "repo '{}' exceeds Stage preflight limit (>{max_dirs} directories) — open a narrower repository subdirectory",
            path.display()
        ),
        RepoWalkError::TooManyFiles {
            path, max_files, ..
        } => format!(
            "repo '{}' exceeds Stage preflight limit (>{max_files} source files) — open a narrower repository subdirectory",
            path.display()
        ),
        RepoWalkError::TooManyBytes {
            path, max_bytes, ..
        } => {
            if max_bytes >= 1024 * 1024 {
                let max_mib = max_bytes / (1024 * 1024);
                format!(
                    "repo '{}' exceeds Stage preflight limit (>{max_mib} MiB of source text) — open a narrower repository subdirectory",
                    path.display()
                )
            } else {
                format!(
                    "repo '{}' exceeds Stage preflight limit (>{max_bytes} B of source text) — open a narrower repository subdirectory",
                    path.display()
                )
            }
        }
    }
}

/// Default [`RepoParams`] used by Stage's interactive 3D `+Repo` scenes.
#[must_use]
pub fn default_stage_repo_params() -> RepoParams {
    RepoParams {
        wrap_mode: WrapMode::Back,
        cluster_mode: ClusterMode::Leader,
        tab_width: TabWidth::new(4).unwrap_or(TabWidth::ONE_CELL),
        layout_mode: RepoLayoutMode::Shelf,
        field_mode: SceneCullOptions::default().field_mode,
        ..Default::default()
    }
}

/// Single-pass path-policy guard + bounded filesystem walk + parallel UTF-8 file read
/// returning `(canonical_dir, PrefetchedRepo)` with zero redundant directory traversal.
#[cfg(test)]
pub fn walk_stage_repo_with_limits(
    dir: &Path,
    home: Option<&Path>,
    params: RepoParams,
    limits: RepoWalkLimits,
) -> Result<(PathBuf, PrefetchedRepo), String> {
    let canon = validate_stage_repo_path_with_home(dir, home)?;
    let prefetched = walk_only_prefetched_with_limits(&canon, params, limits)
        .map_err(format_stage_walk_error)?;
    Ok((canon, prefetched))
}

/// Validate a target directory before launching Stage's 3D Repo loader:
/// - rejects non-directories, filesystem root (`/`), and `$HOME` outright;
/// - performs a fast metadata-only bounded walk enforcing [`MAX_STAGE_REPO_FILES`],
///   [`MAX_STAGE_REPO_BYTES`], and [`MAX_STAGE_REPO_DIRS`] before HyperLayout runs.
pub fn validate_stage_repo_dir(dir: &Path) -> Result<RepoPreflightStats, String> {
    let home = env_home_dir();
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
    let canon = validate_stage_repo_path_with_home(dir, home)?;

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

struct ReadyScene {
    scene: Box<dyn SceneLike>,
    renderer: Option<Box<dyn SceneRenderer>>,
    target: Option<OffscreenTarget>,
}

struct SceneGpuRuntime {
    ready: Option<ReadyScene>,
    shared_pipelines: Option<Arc<Mutex<DerivedPipelines>>>,
    shared_atlas: Option<Arc<Mutex<SharedGlyphAtlas>>>,
}

type BuiltScene = (Box<dyn SceneLike>, Box<dyn SceneRenderer>);

/// CPU-staged 3D repository payload built on a background worker thread (`Send`, zero GPU
/// objects), ready to attach to a [`Scene3DProvider`] on the main UI thread.
pub struct StagedRepoPayload {
    pub staged: StagedText,
    pub trie: Arc<TrieSnapshot>,
    pub source_files: usize,
    pub source_bytes: usize,
    pub dirs_visited: usize,
    pub walk_ms: f64,
    pub layout_ms: f64,
    pub stage_ms: f64,
}

/// Event posted from a background `+Repo` loader thread back to [`crate::app::StageApp`]
/// paired with an event-loop wake (zero polling timers).
pub struct RepoLoadCompletion {
    pub surface_id: SurfaceId,
    pub load_id: u64,
    pub repo_dir: PathBuf,
    pub result: Result<StagedRepoPayload, String>,
}

/// Optional test synchronization hook invoked on the background `+Repo` worker at
/// `"before_walk"` and `"after_walk"` for deterministic barrier-based tests.
#[cfg(test)]
pub type RepoLoadStageHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Active background load handle stored on a loading [`Scene3DProvider`] so closing the
/// window or reloading the shared atlas cancels stale work cleanly.
struct ActiveRepoLoad {
    load_id: u64,
    cancel: Arc<AtomicBool>,
}

/// What a background load needs from the host. A [`Scene3DProvider`] keeps it for as long as
/// its window lives, so the scene can be loaded again off the frame's thread when the glyph
/// atlas it was laid out against is replaced.
struct RepoLoader {
    limits: RepoWalkLimits,
    tx: mpsc::Sender<RepoLoadCompletion>,
    wake: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)]
    on_stage: Option<RepoLoadStageHook>,
}

fn default_ready_title(repo_dir: &Path) -> String {
    repo_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| "Repo 3D".to_owned(), |name| format!("3D: {name}"))
}

fn default_loading_title(repo_dir: &Path) -> String {
    repo_dir.file_name().and_then(|s| s.to_str()).map_or_else(
        || "Loading Repo...".to_owned(),
        |name| format!("Loading {name}..."),
    )
}

fn stage_repo_scene_choice(repo_dir: &Path) -> SceneChoice {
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

fn build_repo_scene_and_renderer_from_prefetched(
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

fn build_scene_from_staged_payload(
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

fn run_background_repo_load(
    canon_dir: &Path,
    home: &SlotHome,
    shared_atlas: &Arc<Mutex<SharedGlyphAtlas>>,
    limits: RepoWalkLimits,
    cancel: &AtomicBool,
    #[cfg(test)] on_stage: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Option<Result<StagedRepoPayload, String>> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    #[cfg(test)]
    if let Some(hook) = on_stage {
        hook("before_walk");
    }
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    let params = default_stage_repo_params();
    // Phase 1: single-pass bounded walk + parallel Rayon file reads.
    // Never holds `shared_atlas` or `shared_pipelines` across filesystem I/O.
    let prefetched = match walk_only_prefetched_with_limits(canon_dir, params, limits) {
        Ok(p) => p,
        Err(err) => return Some(Err(format_stage_walk_error(err))),
    };
    let source_files = prefetched.walk.files.len();
    let source_bytes = prefetched.walk.total_bytes;
    let dirs_visited = prefetched.walk.dirs_visited;
    let walk_ms = prefetched.walk.walk_dur.as_secs_f64() * 1000.0;

    #[cfg(test)]
    if let Some(hook) = on_stage {
        hook("after_walk");
    }
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    // Phase 2: HyperLayout against the shared FontAtlas.
    // Lock ordering invariant: this worker never touches `shared_pipelines` (which always
    // precedes `shared_atlas` on the render path), so acquiring only `shared_atlas` here
    // cannot invert lock order. The lock is released immediately before CPU staging.
    let t_layout = std::time::Instant::now();
    let (loaded, slot_ink) = {
        let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let family = glyph_engine::repo_family_id(atlas.font_atlas());
        let emoji = atlas.emoji_source().cloned();
        let loaded = match glyph_engine::repo::try_load_repo_from_prefetched_with_atlas(
            canon_dir,
            prefetched,
            &params,
            Strategy::Hyper,
            Some(home),
            glyph_layout::layout::GlyphArena::new(),
            None,
            atlas.font_atlas_mut(),
            family,
            emoji.as_deref().map(|s| s.index()),
        ) {
            Ok(l) => l,
            Err(err) => return Some(Err(err)),
        };
        let slot_ink = atlas.slot_ink_table();
        (loaded, slot_ink)
    };
    let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

    if cancel.load(Ordering::Acquire) {
        return None;
    }

    // Phase 3: CPU staging (cull segments, views, pick context) — zero locks held.
    let t_stage = std::time::Instant::now();
    let trie = Arc::clone(&loaded.trie);
    let staged = loaded.into_staged(None, &slot_ink);
    let stage_ms = t_stage.elapsed().as_secs_f64() * 1000.0;

    if cancel.load(Ordering::Acquire) {
        return None;
    }

    Some(Ok(StagedRepoPayload {
        staged,
        trie,
        source_files,
        source_bytes,
        dirs_visited,
        walk_ms,
        layout_ms,
        stage_ms,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker thread spawn carries surface/load identifiers, paths, SlotHome, shared atlas, limits, cancel flag, channel, and wake callback"
)]
fn spawn_repo_load_worker(
    surface_id: SurfaceId,
    load_id: u64,
    repo_dir: PathBuf,
    canon_dir: PathBuf,
    home: SlotHome,
    shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    limits: RepoWalkLimits,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<RepoLoadCompletion>,
    wake: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)] on_stage: Option<RepoLoadStageHook>,
) {
    let tx_err = tx.clone();
    let wake_err = Arc::clone(&wake);
    let repo_dir_err = repo_dir.clone();
    let spawned = thread::Builder::new()
        .name(format!("stage-repo-load-{}", surface_id.0))
        .spawn(move || {
            let outcome = run_background_repo_load(
                &canon_dir,
                &home,
                &shared_atlas,
                limits,
                &cancel,
                #[cfg(test)]
                on_stage.as_deref(),
            );
            if let Some(result) = outcome {
                if !cancel.load(Ordering::Acquire) {
                    let _ = tx.send(RepoLoadCompletion {
                        surface_id,
                        load_id,
                        repo_dir,
                        result,
                    });
                    wake();
                }
            }
        });
    if let Err(err) = spawned {
        let _ = tx_err.send(RepoLoadCompletion {
            surface_id,
            load_id,
            repo_dir: repo_dir_err,
            result: Err(format!("failed spawning 3D repo loader thread: {err}")),
        });
        wake_err();
    }
}

/// Interactive 3D `glyph-engine` Repo provider implementing [`glyph_port::SurfaceProvider`].
pub struct Scene3DProvider {
    surface_id: SurfaceId,
    texture_id: u64,
    repo_dir: PathBuf,
    canon_dir: PathBuf,
    ready_title: String,
    meta: SurfaceMeta,
    active_load: Option<ActiveRepoLoad>,
    /// How this scene is loaded in the background (`None` for a scene built in place, which
    /// only tests make).
    loader: Option<RepoLoader>,
    /// The id of the last background load started (each load's is one more).
    last_load_id: u64,
    /// Where the camera was when a ready scene was dropped to be loaded again: put back when
    /// that load finishes.
    reload_pose: Option<([f32; 3], f32, f32)>,
    runtime: MainThreadOnly<SceneGpuRuntime>,
    desired_px: (u32, u32),
    rendered_px: (u32, u32),
    last_configure_logical: Option<(f32, f32)>,
    scale_factor: f32,
    focused: bool,
    visible: bool,
    dirty: bool,
    texture_registered: bool,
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
            desired_px: (w, h),
            rendered_px: (w, h),
            last_configure_logical: None,
            scale_factor: 1.0,
            focused: false,
            visible: true,
            dirty: true,
            texture_registered: true,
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
            desired_px: (w, h),
            rendered_px: (w, h),
            last_configure_logical: None,
            scale_factor: 1.0,
            focused: false,
            visible: true,
            dirty: false,
            texture_registered: false,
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

    /// Launch the background walk + HyperLayout worker thread for this loading provider.
    pub fn start_async_load(&self, home: SlotHome) {
        let (Some(active), Some(loader)) = (self.active_load.as_ref(), self.loader.as_ref()) else {
            return;
        };
        let Some(shared_atlas) = self.runtime.get().shared_atlas.as_ref() else {
            return;
        };
        spawn_repo_load_worker(
            self.surface_id,
            active.load_id,
            self.repo_dir.clone(),
            self.canon_dir.clone(),
            home,
            Arc::clone(shared_atlas),
            loader.limits,
            Arc::clone(&active.cancel),
            loader.tx.clone(),
            Arc::clone(&loader.wake),
            #[cfg(test)]
            loader.on_stage.clone(),
        );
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

        let max_dim = gpu
            .device
            .limits()
            .max_texture_dimension_2d
            .min(MAX_SCENE_PX);
        let w = self.desired_px.0.clamp(MIN_SCENE_PX, max_dim);
        let h = self.desired_px.1.clamp(MIN_SCENE_PX, max_dim);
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

        self.rendered_px = (target.width, target.height);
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
        self.rendered_px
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
            self.drag_button = None;
            self.drag_origin = None;
            self.dragged = false;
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

        let (w, h) = self.rendered_px;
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

    /// Update this scene's display DPI scale factor, rescaling the desired offscreen target
    /// resolution when a logical configure size is already known. Idempotent when unchanged.
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if !scale_factor.is_finite() || scale_factor <= 0.0 {
            return;
        }
        let clamped = scale_factor.max(0.25);
        if (clamped - self.scale_factor).abs() < 1e-4 {
            return;
        }
        self.scale_factor = clamped;
        if let Some((lw, lh)) = self.last_configure_logical {
            let w = ((lw * self.scale_factor).round() as u32).clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            let h = ((lh * self.scale_factor).round() as u32).clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            if (w, h) != self.desired_px {
                self.desired_px = (w, h);
                if self.runtime.get().ready.is_some() {
                    self.dirty = true;
                }
            }
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn desired_px(&self) -> (u32, u32) {
        self.desired_px
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.visible
            && self.runtime.get().ready.is_some()
            && (self.dirty || !self.held_fly_keys.is_empty())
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
        if self.runtime.get().ready.is_none() {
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
        let Some(ready) = rt.ready.as_mut() else {
            return false;
        };

        if needs_resize || ready.target.is_none() {
            let new_target = OffscreenTarget::new(gpu, w, h);
            compositor.register_texture(self.texture_id, new_target.compositor_view());
            self.texture_registered = true;
            ready
                .scene
                .set_viewport(new_target.width, new_target.height);
            self.rendered_px = (new_target.width, new_target.height);
            ready.target = Some(new_target);
        }

        let (Some(renderer), Some(target)) = (ready.renderer.as_mut(), ready.target.as_ref())
        else {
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
        renderer.render(
            gpu,
            &mut encoder,
            &frame_target,
            &*ready.scene,
            elapsed_secs,
        );
        gpu.queue.submit(std::iter::once(encoder.finish()));

        self.dirty = false;
        self.content_gen += 1;
        true
    }

    /// Remove this surface's offscreen texture view from `compositor`.
    pub fn unregister_texture(&mut self, compositor: &mut StageCompositor) {
        if self.texture_registered {
            compositor.unregister_texture(self.texture_id);
            self.texture_registered = false;
        }
    }

    fn release_all_fly_keys(&mut self) {
        let held: Vec<SceneKey> = std::mem::take(&mut self.held_fly_keys);
        if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
            for sk in held {
                ready.scene.on_key(sk, false);
            }
        }
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        if self.runtime.get().ready.is_none() {
            if matches!(event, SurfaceInput::PointerLeave) {
                self.drag_button = None;
                self.drag_origin = None;
                self.dragged = false;
            }
            return;
        }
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
                    if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
                        ready.scene.on_key(sk, pressed);
                    }
                    self.dirty = true;
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                let (px, py) = (x * scale, y * scale);
                let (prev_x, prev_y) = self.pointer_pos;
                self.pointer_pos = (px, py);
                let Some(ready) = self.runtime.get_mut().ready.as_mut() else {
                    return;
                };
                ready.scene.on_cursor(px, py);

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
                        ready.scene.on_mouse_look(dx, dy);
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
                let Some(ready) = self.runtime.get_mut().ready.as_mut() else {
                    return;
                };
                ready.scene.on_cursor(px, py);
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
                        ready.scene.on_click(px, py);
                        self.dirty = true;
                    }
                }
            }
            SurfaceInput::Scroll { dy, .. } => {
                if dy.abs() > f32::EPSILON {
                    if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
                        ready.scene.on_scroll(dy);
                    }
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

        if self.visible {
            let dt = dt_secs.clamp(0.0, 0.1);
            if dt > 0.0 {
                if let Some(ready) = self.runtime.get_mut().ready.as_mut() {
                    ready.scene.tick(dt);
                    ready.scene.animate(dt);
                    if !self.held_fly_keys.is_empty() {
                        self.dirty = true;
                    }
                }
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
                self.last_configure_logical = Some((configure.width, configure.height));
                let w = ((configure.width * self.scale_factor).round() as u32)
                    .clamp(MIN_SCENE_PX, MAX_SCENE_PX);
                let h = ((configure.height * self.scale_factor).round() as u32)
                    .clamp(MIN_SCENE_PX, MAX_SCENE_PX);
                self.pending_ack = Some(configure.serial);
                if (w, h) != self.desired_px {
                    self.desired_px = (w, h);
                    if self.runtime.get().ready.is_some() {
                        self.dirty = true;
                    }
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if visible == self.visible {
                    return;
                }
                self.visible = visible;
                if visible {
                    if self.runtime.get().ready.is_some() {
                        self.dirty = true;
                    }
                } else {
                    self.release_all_fly_keys();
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
                self.cancel_pending_load();
                self.release_all_fly_keys();
            }
        }
    }

    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        if !self.texture_registered {
            return None;
        }
        Some(ExternalTextureDesc {
            texture_id: self.texture_id,
            width: self.rendered_px.0,
            height: self.rendered_px.1,
            expect_px: self.desired_px,
            premultiplied: false,
        })
    }

    fn set_scale_factor(&mut self, scale: f32) {
        Scene3DProvider::set_scale_factor(self, scale);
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
        pub(crate) fn from_scene_for_test(
            surface_id: SurfaceId,
            texture_id: u64,
            title: impl Into<String>,
            scene: Box<dyn SceneLike>,
            initial_px: (u32, u32),
        ) -> Self {
            let w = initial_px.0.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            let h = initial_px.1.clamp(MIN_SCENE_PX, MAX_SCENE_PX);
            let title_str = title.into();
            Self {
                surface_id,
                texture_id,
                repo_dir: PathBuf::from("."),
                canon_dir: PathBuf::from("."),
                ready_title: title_str.clone(),
                meta: SurfaceMeta {
                    title: title_str,
                    app_id: "glyph.repo3d".to_owned(),
                    kind: ContentKind::Scene3D,
                    constraints: SizeConstraints::default(),
                    initial_depth: DEFAULT_SCENE_DEPTH,
                    takes_key_focus: true,
                },
                active_load: None,
                loader: None,
                last_load_id: 0,
                reload_pose: None,
                runtime: MainThreadOnly::new(SceneGpuRuntime {
                    ready: Some(ReadyScene {
                        scene,
                        renderer: None,
                        target: None,
                    }),
                    shared_pipelines: None,
                    shared_atlas: None,
                }),
                desired_px: (w, h),
                rendered_px: (w, h),
                last_configure_logical: None,
                scale_factor: 1.0,
                focused: false,
                visible: true,
                dirty: true,
                texture_registered: true,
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
        /// Build a headless spy-backed `Scene3DProvider` returning `(provider, (ticks, animates))`
        /// counters for deterministic visibility/DPI unit tests in `glyph-host`.
        pub(crate) fn new_spy_for_test(
            surface_id: SurfaceId,
            texture_id: u64,
            title: impl Into<String>,
            initial_px: (u32, u32),
        ) -> (Self, Arc<Mutex<(usize, usize)>>) {
            let counts = Arc::new(Mutex::new((0usize, 0usize)));
            let spy = SpyScene {
                log: Arc::new(Mutex::new(RecordedEvents::default())),
                counts: Some(Arc::clone(&counts)),
            };
            let provider =
                Self::from_scene_for_test(surface_id, texture_id, title, Box::new(spy), initial_px);
            (provider, counts)
        }
    }

    #[derive(Default)]
    struct RecordedEvents {
        keys: Vec<(SceneKey, bool)>,
        looks: Vec<(f32, f32)>,
        scrolls: Vec<f32>,
        clicks: Vec<(f32, f32)>,
        ticks: usize,
        animates: usize,
    }

    struct SpyScene {
        log: Arc<Mutex<RecordedEvents>>,
        counts: Option<Arc<Mutex<(usize, usize)>>>,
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
            if let Some(c) = &self.counts {
                c.lock().expect("lock").0 += 1;
            }
        }

        fn animate(&mut self, _dt: f32) {
            self.log.lock().expect("lock").animates += 1;
            if let Some(c) = &self.counts {
                c.lock().expect("lock").1 += 1;
            }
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
            counts: None,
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
            counts: None,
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

    #[test]
    fn single_pass_bounded_walk_enforces_path_guard_and_all_limits() {
        let tmp = TempTree::new("single-pass");
        let fake_home = tmp.path.join("home");
        let repo = fake_home.join("dev").join("sample-repo");
        std::fs::create_dir_all(repo.join("src").join("sub")).expect("create src/sub");
        std::fs::create_dir_all(repo.join("target")).expect("create skipped target");
        std::fs::write(repo.join("src").join("a.rs"), "fn a() {}\n").expect("write a.rs");
        std::fs::write(repo.join("src").join("b.rs"), "fn b() {}\n").expect("write b.rs");
        std::fs::write(repo.join("src").join("sub").join("c.rs"), "fn c() {}\n")
            .expect("write c.rs");
        std::fs::write(repo.join("src").join("ignored.bin"), [0u8; 64]).expect("write bin");
        std::fs::write(repo.join("target").join("gen.rs"), "fn skip() {}\n").expect("write target");

        let params = default_stage_repo_params();

        // Non-directory fails immediately in the cheap path guard.
        let not_dir_err =
            validate_stage_repo_path_with_home(&repo.join("src").join("a.rs"), Some(&fake_home))
                .expect_err("file path must be refused");
        assert!(not_dir_err.contains("not a directory"), "{not_dir_err}");

        // Filesystem root is refused with zero traversal.
        let root_err = walk_stage_repo_with_limits(
            Path::new("/"),
            Some(&fake_home),
            params,
            STAGE_REPO_WALK_LIMITS,
        )
        .err()
        .expect("filesystem root must be refused");
        assert!(root_err.contains("filesystem root"), "{root_err}");

        // $HOME is refused with zero traversal.
        let home_err = walk_stage_repo_with_limits(
            &fake_home,
            Some(&fake_home),
            params,
            STAGE_REPO_WALK_LIMITS,
        )
        .err()
        .expect("home directory must be refused");
        assert!(home_err.contains("home directory"), "{home_err}");

        // Single-pass bounded walk succeeds and skips `target/` and `.bin`.
        let (canon, prefetched) = walk_stage_repo_with_limits(
            &repo,
            Some(&fake_home),
            params,
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 1024,
                max_dirs: 10,
            },
        )
        .expect("valid small repo must succeed in single pass");
        assert_eq!(canon, std::fs::canonicalize(&repo).expect("canon repo"));
        assert_eq!(prefetched.walk.files.len(), 3);
        assert_eq!(prefetched.file_params.len(), 3);
        assert_eq!(prefetched.walk.total_bytes, 30);
        assert_eq!(prefetched.walk.dirs_visited, 3);

        // Exceeding max_files returns Stage preflight limit wording.
        let files_err = walk_stage_repo_with_limits(
            &repo,
            Some(&fake_home),
            params,
            RepoWalkLimits {
                max_files: 2,
                max_bytes: 1024,
                max_dirs: 10,
            },
        )
        .err()
        .expect("max_files=2 on 3 files must fail");
        assert!(files_err.contains("Stage preflight limit"), "{files_err}");
        assert!(files_err.contains("source files"), "{files_err}");

        // Exceeding max_bytes returns Stage preflight limit wording.
        let bytes_err = walk_stage_repo_with_limits(
            &repo,
            Some(&fake_home),
            params,
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 20,
                max_dirs: 10,
            },
        )
        .err()
        .expect("max_bytes=20 on 30 B must fail");
        assert!(bytes_err.contains("Stage preflight limit"), "{bytes_err}");
        assert!(bytes_err.contains("source text"), "{bytes_err}");

        // Exceeding max_dirs returns Stage preflight limit wording.
        let dirs_err = walk_stage_repo_with_limits(
            &repo,
            Some(&fake_home),
            params,
            RepoWalkLimits {
                max_files: 10,
                max_bytes: 1024,
                max_dirs: 2,
            },
        )
        .err()
        .expect("max_dirs=2 on 3 dirs must fail");
        assert!(dirs_err.contains("Stage preflight limit"), "{dirs_err}");
        assert!(dirs_err.contains("directories"), "{dirs_err}");

        // MiB formatting threshold check.
        let mib_msg = format_stage_walk_error(RepoWalkError::TooManyBytes {
            path: repo,
            source_bytes: 600 * 1024 * 1024,
            max_bytes: 512 * 1024 * 1024,
        });
        assert!(mib_msg.contains(">512 MiB of source text"), "{mib_msg}");
    }

    #[test]
    fn async_repo_load_types_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<StagedRepoPayload>();
        assert_send::<RepoLoadCompletion>();
    }

    #[test]
    fn stage_repo_defaults_inherit_z_wrap_spacing_and_step_long_lines_in_negative_z() {
        let params = default_stage_repo_params();
        assert_eq!(params.z_wrap_spacing, RepoParams::default().z_wrap_spacing);
        assert_eq!(params.z_wrap_spacing, 0.5);

        // `build_repo_scene_and_renderer_from_prefetched`'s SceneChoice must stay in lockstep
        // with `default_stage_repo_params()`.
        let choice = stage_repo_scene_choice(Path::new("/tmp/stage-repo-choice"));
        match choice {
            SceneChoice::Repo {
                wrap_mode,
                z_wrap_spacing,
                cluster_mode,
                tab_width,
                layout_mode,
                ..
            } => {
                assert_eq!(wrap_mode, params.wrap_mode);
                assert_eq!(z_wrap_spacing, params.z_wrap_spacing);
                assert_eq!(cluster_mode, params.cluster_mode);
                assert_eq!(tab_width, params.tab_width);
                assert_eq!(layout_mode, params.layout_mode);
            }
            other => panic!("expected SceneChoice::Repo, got {other:?}"),
        }

        // Lay out a repo with a short line (<=100 cols), a 150-col line (2 wrap segments), and
        // a 250-col line (3 wrap segments) using Stage's default params and verify negative-Z
        // stepping by -0.5 per wrap segment (`CELL_HEIGHT_WORLD == 1.0`).
        let tmp = TempTree::new("z-wrap-step");
        let repo = tmp.path.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        std::fs::write(repo.join("short.rs"), format!("{}\n", "a".repeat(50)))
            .expect("write short.rs");
        std::fs::write(repo.join("wrap1.rs"), format!("{}\n", "b".repeat(150)))
            .expect("write wrap1.rs");
        std::fs::write(repo.join("wrap2.rs"), format!("{}\n", "c".repeat(250)))
            .expect("write wrap2.rs");

        let loaded = glyph_engine::repo::try_load_repo_with_limits(
            &repo,
            &params,
            Strategy::Hyper,
            STAGE_REPO_WALK_LIMITS,
        )
        .expect("load wrapped test repo");

        let expected_step = glyph_text::text::CELL_HEIGHT_WORLD * params.z_wrap_spacing as f32;
        assert!((expected_step - 0.5).abs() < 1e-6);

        let file_named = |name: &str| {
            loaded
                .files
                .iter()
                .find(|f| f.rel_path == name)
                .unwrap_or_else(|| panic!("missing file view {name}"))
        };

        let short = file_named("short.rs");
        assert_eq!(short.item.z_step, f64::from(expected_step));
        assert_eq!(short.ink.min[2], 0.0);
        assert_eq!(short.ink.max[2], 0.0);

        let wrap1 = file_named("wrap1.rs");
        assert!(wrap1.ink.min[2] < 0.0, "150-col line must step into -Z");
        assert!(
            (wrap1.ink.min[2] - (-expected_step)).abs() < 1e-6,
            "150-col line (2 segments) expected ink.min[2] = {}, got {}",
            -expected_step,
            wrap1.ink.min[2]
        );
        assert_eq!(wrap1.ink.max[2], 0.0);

        let wrap2 = file_named("wrap2.rs");
        assert!(wrap2.ink.min[2] < 0.0, "250-col line must step into -Z");
        assert!(
            (wrap2.ink.min[2] - (-2.0 * expected_step)).abs() < 1e-6,
            "250-col line (3 segments) expected ink.min[2] = {}, got {}",
            -2.0 * expected_step,
            wrap2.ink.min[2]
        );
        assert_eq!(wrap2.ink.max[2], 0.0);
    }

    #[test]
    fn hidden_scene3d_stops_ticking_and_committing_and_redraws_on_reveal() {
        let log = Arc::new(Mutex::new(RecordedEvents::default()));
        let spy = SpyScene {
            log: Arc::clone(&log),
            counts: None,
        };
        let mut provider = Scene3DProvider::from_scene_for_test(
            SurfaceId(9),
            99,
            "Hidden 3D",
            Box::new(spy),
            (640, 480),
        );

        // Initial visible poll ticks, animates, and emits Register + Commit.
        let init = provider.poll(0.016);
        assert!(init
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Register { .. })));
        assert!(init
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
        assert_eq!(log.lock().unwrap().ticks, 1);
        assert_eq!(log.lock().unwrap().animates, 1);

        // Press a fly key so the scene would keep dirtied while animating, then hide it.
        provider.handle_message(CompositorMessage::Input {
            surface: SurfaceId(9),
            event: SurfaceInput::Key {
                key: "w".to_owned(),
                code: Some("KeyW".to_owned()),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers::default(),
            },
        });
        assert!(provider.is_animating());

        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(9),
            visible: false,
        });
        assert!(!provider.is_visible());
        assert!(!provider.is_animating());

        // Clear dirty to simulate an already-rendered hidden surface, then poll repeatedly:
        // zero ticks, zero animates, zero commits.
        provider.dirty = false;
        for _ in 0..5 {
            let msgs = provider.poll(0.016);
            assert!(
                msgs.is_empty(),
                "hidden Scene3D must emit no Commit while hidden: {msgs:?}"
            );
        }
        assert_eq!(log.lock().unwrap().ticks, 1);
        assert_eq!(log.lock().unwrap().animates, 1);

        // Reveal marks dirty and resumes ticking + emitting Commit.
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(9),
            visible: true,
        });
        assert!(provider.is_visible());
        assert!(provider.dirty);
        let revealed = provider.poll(0.016);
        assert!(revealed
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
        assert_eq!(log.lock().unwrap().ticks, 2);
        assert_eq!(log.lock().unwrap().animates, 2);

        // Idempotent Visibility(true) when already visible and clean must NOT re-dirty.
        provider.dirty = false;
        provider.handle_message(CompositorMessage::Visibility {
            surface: SurfaceId(9),
            visible: true,
        });
        assert!(!provider.dirty);
    }
}
