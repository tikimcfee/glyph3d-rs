//! The glyph engine, lifted out of `glyph3d-native`: the 3D scene ([`glyph_scene`], [`scene`]),
//! layout stacking and its controller ([`layout_stack`]), repository loads ([`repo`]),
//! relayout ([`relayout`]), text scenes ([`text_scene`]), agent-session staging ([`staging`]),
//! the scripted op stream ([`ops`]), the scene builders (`build_scene*`, [`SceneLoad`],
//! [`SceneChoice`]) and, under `wgpu`, the offscreen driver ([`offscreen`]). It sits above the
//! foundation crates and `agent-scene`, and below the CLI, the launch config and the windows.

#![recursion_limit = "256"]

use std::path::PathBuf;
#[cfg(feature = "wgpu")]
use std::sync::{Arc, Mutex};

use agent_scene::{agent_transcript, spatial_scene};
use glyph_config as config;
use glyph_gpu::budget;
#[cfg(feature = "wgpu")]
use glyph_gpu::gpu::GpuContext;
use glyph_layout::layout;
use glyph_text::fold;

pub mod atlas;
pub mod glyph_scene;
pub mod layout_stack;
#[cfg(feature = "wgpu")]
pub mod offscreen;
pub mod ops;
pub mod relayout;
pub mod repo;
pub mod scene;
pub mod staging;
pub mod text_scene;

pub use atlas::{repo_family_id, EngineAtlas};
pub use glyph_layout::repo::{RepoWalkError, RepoWalkLimits};
pub use glyph_scene::world;

#[cfg(test)]
mod library_witness;
#[cfg(test)]
mod transcript_tests;

pub use glyph_scene::{CameraMode, GlyphScene};
pub use ops::{apply_op, Op};
#[cfg(feature = "wgpu")]
pub use scene::SceneRenderer;
pub use scene::{DemoScene, SceneLike};

/// An Agent Carrel's session once read: a rebuild (a deck dial moved)
/// restages it without running `agent transcript` again.
pub type CachedAgentSession =
    std::sync::Arc<std::sync::RwLock<Option<agent_transcript::LoadedSession>>>;

/// Which scene a run mode builds.
#[derive(Clone, Debug)]
pub enum SceneChoice {
    /// Stage A stress demo (1M colored quads).
    Demo,
    /// One text file as a repo load of that file (`repo::load_file`, since
    /// 2026-10-11): `copies` views over it, tiled.
    Text {
        file: PathBuf,
        copies: u32,
        emoji_sheet: PathBuf,
        cluster_mode: fold::ClusterMode,
        /// `--tab-width`, else `[layout] render_file_tab_width_cells`.
        tab_width: fold::TabWidth,
        wrap_mode: fold::WrapMode,
        z_wrap_spacing: f64,
    },
    /// Agent Session: 3D Agent Carrel with Turn Deck and Workdesk.
    AgentSession {
        /// What `agent transcript` is given: a session id (or the start of
        /// only one), an rmuxai agent's name, or a transcript's path.
        session: String,
        agent: agent_transcript::AgentCli,
        emoji_sheet: PathBuf,
        layout_options: spatial_scene::CarrelLayoutOptions,
        cached_session: CachedAgentSession,
    },
    /// Stage E2: load a whole repository as a field of code pages — one group
    /// per file, one shared glyph arena, grid layout.
    Repo {
        dir: PathBuf,
        strategy: glyph_layout::repo::Strategy,
        focus: Option<String>,
        wrap_mode: fold::WrapMode,
        z_wrap_spacing: f64,
        cluster_mode: fold::ClusterMode,
        tab_width: fold::TabWidth,
        layout_mode: glyph_layout::repo::RepoLayoutMode,
        emoji_sheet: PathBuf,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SceneCullOptions {
    pub cull: bool,
    pub file_backgrounds: bool,
    pub file_bg_color: [f32; 4],
    pub lod_min_px: Option<f32>,
    pub greeking: bool,
    pub greek_pure: bool,
    pub greek_onset_px: Option<f32>,
    /// Which glyph-field implementation the scene builds (`--field-mode`).
    pub field_mode: glyph_field::GlyphFieldMode,
    /// The ground/sky environment (`--environment`, `[environment] mode`).
    pub environment: config::EnvironmentMode,
    /// Explicit ground height (`--ground-y`); None = below the scene.
    pub ground_y: Option<f32>,
}

impl Default for SceneCullOptions {
    fn default() -> Self {
        Self {
            cull: true,
            file_backgrounds: false,
            file_bg_color: config::settings().glyph_scene.file_bg_color,
            lod_min_px: None,
            greeking: true,
            greek_pure: true,
            greek_onset_px: None,
            field_mode: glyph_field::GlyphFieldMode::default(),
            environment: config::settings().environment.mode,
            ground_y: None,
        }
    }
}

/// Loads a driver starts before it builds its scene (the repo walk and the
/// host `EngineAtlas`, on their own threads), which the build joins instead of
/// doing them again. Default: none started.
#[derive(Clone, Default)]
pub struct Prefetch {
    pub walk: std::sync::Arc<
        std::sync::Mutex<Option<std::thread::JoinHandle<glyph_layout::repo::PrefetchedRepo>>>,
    >,
    pub atlas: std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<EngineAtlas>>>>,
}

/// What building a scene takes beyond its choice (2026-10-31: in place of
/// the GPU context and colour format it took; a scene holds no device
/// type, and its renderer is built from it afterwards).
///
/// Hosts that already own a shared `DerivedPipelines` + `SharedGlyphAtlas`
/// (`StageApp`, `Scene3DProvider`, windowed `relayout`/`poll_live`) attach them
/// via [`Self::with_shared`] so layout writes directly into the shared `FontAtlas`
/// with zero duplicate GPU atlas upload.
#[derive(Clone)]
pub struct SceneLoad {
    /// Where the scene's glyph slots will live.
    pub home: budget::SlotHome,
    pub prefetch: Prefetch,
    /// Optional single-pass walk bounds enforced by [`try_build_scene_with_options`] when
    /// walking a [`SceneChoice::Repo`] directory without an already-completed walk.
    pub walk_limits: Option<RepoWalkLimits>,
    /// Optional already-completed [`glyph_layout::repo::PrefetchedRepo`] (for example from
    /// an async background `walk_only_prefetched_with_limits` worker) consumed directly with
    /// zero additional filesystem traversal.
    prefetched_repo: std::sync::Arc<std::sync::Mutex<Option<glyph_layout::repo::PrefetchedRepo>>>,
    #[cfg(feature = "wgpu")]
    pub shared_pipelines: Option<Arc<Mutex<glyph_field_derived::DerivedPipelines>>>,
    #[cfg(feature = "wgpu")]
    pub shared_atlas: Option<Arc<Mutex<glyph_text::SharedGlyphAtlas>>>,
}

impl SceneLoad {
    #[cfg(feature = "wgpu")]
    /// A wgpu driver's: its adapter's memory and a device copy of the slots.
    /// Attach background-prefetched loads with [`Self::with_prefetch`], single-pass
    /// walk bounds with [`Self::with_walk_limits`], or existing shared GPU resources
    /// with [`Self::with_shared`].
    pub fn of(ctx: &GpuContext) -> Self {
        Self {
            home: budget::SlotHome::of(ctx),
            prefetch: Prefetch::default(),
            walk_limits: None,
            prefetched_repo: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shared_pipelines: None,
            shared_atlas: None,
        }
    }

    /// A host that draws the scene with its own renderer: the host's
    /// memory, no device copy, nothing prefetched.
    pub fn host() -> Self {
        Self {
            home: budget::SlotHome::host(),
            prefetch: Prefetch::default(),
            walk_limits: None,
            prefetched_repo: std::sync::Arc::new(std::sync::Mutex::new(None)),
            #[cfg(feature = "wgpu")]
            shared_pipelines: None,
            #[cfg(feature = "wgpu")]
            shared_atlas: None,
        }
    }

    /// Attach loads started before the scene is built.
    pub fn with_prefetch(mut self, prefetch: Prefetch) -> Self {
        self.prefetch = prefetch;
        self
    }

    /// Enforce single-pass [`RepoWalkLimits`] during [`SceneChoice::Repo`] walks
    /// (eliminating redundant preflight + walk double traversals).
    pub fn with_walk_limits(mut self, limits: RepoWalkLimits) -> Self {
        self.walk_limits = Some(limits);
        self
    }

    /// Attach an already-completed [`glyph_layout::repo::PrefetchedRepo`] so building a
    /// [`SceneChoice::Repo`] skips filesystem traversal altogether.
    pub fn with_prefetched_repo(self, prefetched: glyph_layout::repo::PrefetchedRepo) -> Self {
        *self
            .prefetched_repo
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(prefetched);
        self
    }

    /// Attach an existing shared `DerivedPipelines` cache and `SharedGlyphAtlas`
    /// so layout populates the shared `FontAtlas` in place with zero duplicate
    /// GPU atlas upload.
    #[cfg(feature = "wgpu")]
    pub fn with_shared(
        mut self,
        pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
        atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    ) -> Self {
        self.shared_pipelines = Some(pipelines);
        self.shared_atlas = Some(atlas);
        self
    }
}

pub fn build_scene(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull: bool,
) -> Box<dyn SceneLike> {
    build_scene_impl(
        load,
        choice,
        camera_mode,
        SceneCullOptions {
            cull,
            ..Default::default()
        },
        false,
    )
    .0
}

pub fn build_scene_with_options(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
) -> Box<dyn SceneLike> {
    build_scene_impl(load, choice, camera_mode, cull_opts, false).0
}

/// Fallible counterpart to [`build_scene_with_options`]: validates required baked atlas
/// assets and target paths up front, propagates memory-budget refusals and layout errors
/// through `Result` instead of panicking, and returns a human-readable error message.
pub fn try_build_scene_with_options(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
) -> Result<Box<dyn SceneLike>, String> {
    try_build_scene_impl(load, choice, camera_mode, cull_opts, false).map(|(scene, _)| scene)
}

/// Build a GlyphScene from ALREADY-STAGED content using a standalone [`EngineAtlas`].
pub fn build_scene_from_staged(
    atlas: EngineAtlas,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
) -> Box<dyn SceneLike> {
    build_scene_from_staged_mode(
        atlas,
        staged,
        camera_mode,
        cull,
        glyph_field::GlyphFieldMode::default(),
    )
}

/// [`build_scene_from_staged`] with the field mode threaded through.
pub fn build_scene_from_staged_mode(
    atlas: EngineAtlas,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_field::GlyphFieldMode,
) -> Box<dyn SceneLike> {
    Box::new(GlyphScene::new(
        atlas,
        staged,
        camera_mode,
        cull,
        field_mode,
    ))
}

/// The PROBED twin of [`build_scene_from_staged_mode`].
pub fn build_scene_from_staged_probed(
    atlas: EngineAtlas,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_field::GlyphFieldMode,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
    let probe = scene.init_ui_probe();
    (Box::new(scene), Some(probe))
}

/// Build a [`GlyphScene`] from already-staged content sharing an existing
/// `DerivedPipelines` cache and `SharedGlyphAtlas` (zero atlas re-upload).
#[cfg(feature = "wgpu")]
pub fn build_scene_from_staged_shared(
    pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
    shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    trie: Arc<glyph_text::TrieSnapshot>,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_field::GlyphFieldMode,
) -> Box<dyn SceneLike> {
    Box::new(GlyphScene::new_shared(
        pipelines,
        shared_atlas,
        trie,
        staged,
        camera_mode,
        cull,
        field_mode,
    ))
}

/// Probed twin of [`build_scene_from_staged_shared`] for windowed live rebuilds.
#[cfg(feature = "wgpu")]
pub fn build_scene_from_staged_shared_probed(
    pipelines: Arc<Mutex<glyph_field_derived::DerivedPipelines>>,
    shared_atlas: Arc<Mutex<glyph_text::SharedGlyphAtlas>>,
    trie: Arc<glyph_text::TrieSnapshot>,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_field::GlyphFieldMode,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    let mut scene = GlyphScene::new_shared(
        pipelines,
        shared_atlas,
        trie,
        staged,
        camera_mode,
        cull,
        field_mode,
    );
    let probe = scene.init_ui_probe();
    (Box::new(scene), Some(probe))
}

pub fn build_scene_probed(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    build_scene_impl(load, choice, camera_mode, cull_opts, true)
}

/// A built glyph scene given the options every build applies (file
/// backgrounds, LOD, greeking, environment) and, when asked, its probe;
/// then erased. Shared by [`build_scene_impl`] and [`build_text_scene`] so
/// a host-built scene looks like a command-line one.
fn configure_glyph_scene(
    mut scene: GlyphScene,
    cull_opts: &SceneCullOptions,
    probe: bool,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    scene.set_file_backgrounds(cull_opts.file_backgrounds);
    scene.set_file_bg_color(cull_opts.file_bg_color);
    if let Some(lod) = cull_opts.lod_min_px {
        scene.set_lod_min_px(lod);
    }
    let mode = if !cull_opts.greeking {
        0
    } else if cull_opts.greek_pure {
        2
    } else {
        1
    };
    scene.set_greek_mode(mode);
    if let Some(onset) = cull_opts.greek_onset_px {
        scene.set_greek_onset_px(onset);
    }
    scene.set_environment(cull_opts.environment, cull_opts.ground_y);
    let p = probe.then(|| scene.init_ui_probe());
    (Box::new(scene) as Box<dyn SceneLike>, p)
}

/// One text a host places in its own scene ([`build_text_scene`]).
pub struct PlacedText {
    /// The view's name: what a pick reports, unique in the scene.
    pub rel_path: String,
    pub bytes: Vec<u8>,
    /// Where the text's pen origin sits in the world.
    pub offset: [f32; 3],
}

/// A scene of texts held in memory, each at the offset its host gives
/// (2026-10-31): `repo::load_texts` laid out by the same HyperLayout as a
/// repo load, with the pick context reading the texts from memory, then
/// configured as a command-line build is. A host that changes a text builds
/// again (the texts are small: the definition engine's passage and cards).
pub fn build_text_scene(
    load: &SceneLoad,
    mut atlas: EngineAtlas,
    texts: Vec<PlacedText>,
    params: &glyph_layout::repo::RepoParams,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
    probe: bool,
) -> Result<(Box<dyn SceneLike>, Option<glyph_scene::UiProbe>), String> {
    let content: std::collections::HashMap<String, std::sync::Arc<Vec<u8>>> = texts
        .iter()
        .map(|t| (t.rel_path.clone(), std::sync::Arc::new(t.bytes.clone())))
        .collect();
    let offsets = texts.iter().map(|t| t.offset).collect();
    let texts = texts.into_iter().map(|t| (t.rel_path, t.bytes)).collect();
    let params = glyph_layout::repo::RepoParams {
        field_mode: cull_opts.field_mode,
        ..*params
    };
    let emoji = atlas.emoji_source.clone();
    let loaded = repo::load_texts_with_atlas(
        texts,
        offsets,
        &params,
        Some(&load.home),
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )?;
    let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
    let mut staged = loaded.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
    if let Some(pick) = &mut staged.pick {
        pick.content = Some(content);
    }
    let mut scene = GlyphScene::new(
        atlas,
        staged,
        camera_mode,
        cull_opts.cull,
        cull_opts.field_mode,
    );
    scene.set_probe_cluster_mode(matches!(params.cluster_mode, fold::ClusterMode::Cluster));
    Ok(configure_glyph_scene(scene, &cull_opts, probe))
}

fn build_scene_impl(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
    probe: bool,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    let glyph = |scene: GlyphScene| configure_glyph_scene(scene, &cull_opts, probe);
    let cull = cull_opts.cull;
    let field_mode = cull_opts.field_mode;
    match choice {
        SceneChoice::Demo => (Box::new(scene::DemoScene), None),
        SceneChoice::Text {
            file,
            copies,
            emoji_sheet,
            cluster_mode,
            tab_width,
            wrap_mode,
            z_wrap_spacing,
        } => {
            let params = glyph_layout::repo::RepoParams {
                wrap_mode: *wrap_mode,
                z_wrap_spacing: *z_wrap_spacing,
                cluster_mode: *cluster_mode,
                tab_width: *tab_width,
                field_mode,
                ..Default::default()
            };
            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let loaded = repo::load_file_with_atlas(
                        file,
                        *copies,
                        &params,
                        Some(&load.home),
                        atlas.font_atlas_mut(),
                        family,
                        emoji.as_deref().map(|s| s.index()),
                    );
                    log::info!(
                        "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                        file.display(),
                        loaded.files.len(),
                        loaded.stats.records,
                        loaded.stats.instances,
                        loaded.stats.blanks,
                    );
                    let trie = Arc::clone(&loaded.trie);
                    let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
                    (
                        loaded.into_staged(None, slot_ink.as_deref().unwrap_or(&[])),
                        trie,
                    )
                };
                let mut scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                scene.set_probe_cluster_mode(matches!(cluster_mode, fold::ClusterMode::Cluster));
                return glyph(scene);
            }

            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let mut atlas = match prefetched_atlas_handle {
                Some(handle) => handle.join().expect("prefetched atlas thread panicked"),
                None => EngineAtlas::open_with_emoji_or_fallback(emoji_sheet),
            };
            let emoji = atlas.emoji_source.clone();
            let loaded = repo::load_file_with_atlas(
                file,
                *copies,
                &params,
                Some(&load.home),
                &mut atlas.font_atlas,
                atlas.family,
                emoji.as_deref().map(|s| s.index()),
            );
            log::info!(
                "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                file.display(),
                loaded.files.len(),
                loaded.stats.records,
                loaded.stats.instances,
                loaded.stats.blanks,
            );
            let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
            let staged = loaded.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
            let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            scene.set_probe_cluster_mode(matches!(cluster_mode, fold::ClusterMode::Cluster));
            glyph(scene)
        }
        SceneChoice::AgentSession {
            session,
            agent,
            emoji_sheet,
            layout_options,
            cached_session,
        } => {
            let cached_opt = cached_session.read().ok().and_then(|g| g.clone());
            let loaded = match cached_opt {
                Some(loaded) => loaded,
                None => {
                    let loaded = agent_transcript::load_session(agent, session)
                        .unwrap_or_else(|e| panic!("agent session {session:?}: {e}"));
                    if let Ok(mut g) = cached_session.write() {
                        *g = Some(loaded.clone());
                    }
                    loaded
                }
            };
            let (session, rev_engine) = (*loaded).clone();

            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let staged = staging::stage_agent_session_with_options(
                        Some(atlas.font_atlas_mut()),
                        family,
                        session,
                        rev_engine,
                        *layout_options,
                    );
                    let trie = Arc::new(glyph_text::TrieSnapshot::new(
                        atlas.font_atlas_mut(),
                        family,
                        glyph_font::Face::Regular,
                        emoji.as_deref().map(|s| s.index()),
                    ));
                    (staged, trie)
                };
                let scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                return glyph(scene);
            }

            let mut atlas = EngineAtlas::open_with_emoji_or_fallback(emoji_sheet);
            let staged = staging::stage_agent_session_with_options(
                Some(&mut atlas.font_atlas),
                atlas.family,
                session,
                rev_engine,
                *layout_options,
            );
            let scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            glyph(scene)
        }
        SceneChoice::Repo {
            dir,
            strategy,
            focus,
            wrap_mode,
            z_wrap_spacing,
            cluster_mode,
            tab_width,
            layout_mode,
            emoji_sheet,
        } => {
            let params = glyph_layout::repo::RepoParams {
                wrap_mode: *wrap_mode,
                z_wrap_spacing: *z_wrap_spacing,
                cluster_mode: *cluster_mode,
                tab_width: *tab_width,
                layout_mode: *layout_mode,
                field_mode,
                ..Default::default()
            };
            let t_visual_start = std::time::Instant::now();
            let ready_prefetched = load
                .prefetched_repo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let prefetched_walk_handle = load
                .prefetch
                .walk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let prefetched = if let Some(ready) = ready_prefetched {
                ready
            } else if let Some(h) = prefetched_walk_handle {
                let t_wait = std::time::Instant::now();
                let res = h
                    .join()
                    .unwrap_or_else(|_| repo::walk_only_prefetched(dir, params));
                log::info!("joined prefetched repo in {:?}", t_wait.elapsed());
                res
            } else if let Some(limits) = load.walk_limits {
                repo::walk_only_prefetched_with_limits(dir, params, limits)
                    .unwrap_or_else(|e| panic!("{e}"))
            } else {
                repo::walk_only_prefetched(dir, params)
            };

            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let t_staged_all = std::time::Instant::now();
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let loaded = repo::load_repo_from_prefetched_with_atlas(
                        dir,
                        prefetched,
                        &params,
                        *strategy,
                        Some(&load.home),
                        layout::GlyphArena::new(),
                        None,
                        atlas.font_atlas_mut(),
                        family,
                        emoji.as_deref().map(|s| s.index()),
                    );
                    loaded.print_stats();
                    let trie = Arc::clone(&loaded.trie);
                    let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
                    (
                        loaded.into_staged(focus.as_deref(), slot_ink.as_deref().unwrap_or(&[])),
                        trie,
                    )
                };
                let staged_dur = t_staged_all.elapsed();
                let t_scene = std::time::Instant::now();
                let mut scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                scene.set_probe_layout_mode(*layout_mode);
                scene.set_probe_strategy(*strategy);
                let scene_dur = t_scene.elapsed();
                let visual_total = t_visual_start.elapsed();
                println!(
                    "visual: shared atlas | layout+staged {:.3}s | scene {:.3}s | total visual init {:.3}s",
                    staged_dur.as_secs_f64(),
                    scene_dur.as_secs_f64(),
                    visual_total.as_secs_f64(),
                );
                return glyph(scene);
            }

            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let t_atlas = std::time::Instant::now();
            let mut atlas = if let Some(h) = prefetched_atlas_handle {
                let res = h.join().expect("prefetched atlas thread panicked");
                log::info!("joined prefetched atlas in {:?}", t_atlas.elapsed());
                res
            } else {
                EngineAtlas::open_with_emoji_or_fallback(emoji_sheet)
            };
            let atlas_wall = t_atlas.elapsed();

            let emoji = atlas.emoji_source.clone();
            let loaded = repo::load_repo_from_prefetched_with_atlas(
                dir,
                prefetched,
                &params,
                *strategy,
                Some(&load.home),
                layout::GlyphArena::new(),
                None,
                &mut atlas.font_atlas,
                atlas.family,
                emoji.as_deref().map(|s| s.index()),
            );
            loaded.print_stats();

            let t_staged = std::time::Instant::now();
            let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
            let staged = loaded.into_staged(focus.as_deref(), slot_ink.as_deref().unwrap_or(&[]));
            let staged_dur = t_staged.elapsed();

            let t_scene = std::time::Instant::now();
            let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            scene.set_probe_layout_mode(*layout_mode);
            scene.set_probe_strategy(*strategy);
            let scene_dur = t_scene.elapsed();
            let visual_total = t_visual_start.elapsed();

            println!(
                "visual: atlas {:.3}s | staged {:.3}s | scene {:.3}s | total visual init {:.3}s",
                atlas_wall.as_secs_f64(),
                staged_dur.as_secs_f64(),
                scene_dur.as_secs_f64(),
                visual_total.as_secs_f64(),
            );
            glyph(scene)
        }
    }
}

fn panic_payload_to_string(context: &str, payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("{context} failed: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("{context} failed: {s}")
    } else {
        format!("{context} failed with non-string panic")
    }
}

fn try_build_scene_impl(
    load: &SceneLoad,
    choice: &SceneChoice,
    camera_mode: CameraMode,
    cull_opts: SceneCullOptions,
    probe: bool,
) -> Result<(Box<dyn SceneLike>, Option<glyph_scene::UiProbe>), String> {
    let glyph = |scene: GlyphScene| configure_glyph_scene(scene, &cull_opts, probe);
    let cull = cull_opts.cull;
    let field_mode = cull_opts.field_mode;
    match choice {
        SceneChoice::Demo => Ok((Box::new(scene::DemoScene), None)),
        SceneChoice::Text {
            file,
            copies,
            emoji_sheet,
            cluster_mode,
            tab_width,
            wrap_mode,
            z_wrap_spacing,
        } => {
            let params = glyph_layout::repo::RepoParams {
                wrap_mode: *wrap_mode,
                z_wrap_spacing: *z_wrap_spacing,
                cluster_mode: *cluster_mode,
                tab_width: *tab_width,
                field_mode,
                ..Default::default()
            };
            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let loaded = repo::try_load_file_with_atlas(
                        file,
                        *copies,
                        &params,
                        Some(&load.home),
                        atlas.font_atlas_mut(),
                        family,
                        emoji.as_deref().map(|s| s.index()),
                    )?;
                    log::info!(
                        "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                        file.display(),
                        loaded.files.len(),
                        loaded.stats.records,
                        loaded.stats.instances,
                        loaded.stats.blanks,
                    );
                    let trie = Arc::clone(&loaded.trie);
                    let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
                    (
                        loaded.into_staged(None, slot_ink.as_deref().unwrap_or(&[])),
                        trie,
                    )
                };
                let mut scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                scene.set_probe_cluster_mode(matches!(cluster_mode, fold::ClusterMode::Cluster));
                return Ok(glyph(scene));
            }

            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let mut atlas = match prefetched_atlas_handle {
                Some(handle) => handle
                    .join()
                    .map_err(|p| panic_payload_to_string("prefetched atlas", p))?,
                None => EngineAtlas::open(Some(emoji_sheet))?,
            };
            let emoji = atlas.emoji_source.clone();
            let loaded = repo::try_load_file_with_atlas(
                file,
                *copies,
                &params,
                Some(&load.home),
                &mut atlas.font_atlas,
                atlas.family,
                emoji.as_deref().map(|s| s.index()),
            )?;
            log::info!(
                "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                file.display(),
                loaded.files.len(),
                loaded.stats.records,
                loaded.stats.instances,
                loaded.stats.blanks,
            );
            let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
            let staged = loaded.into_staged(None, slot_ink.as_deref().unwrap_or(&[]));
            let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            scene.set_probe_cluster_mode(matches!(cluster_mode, fold::ClusterMode::Cluster));
            Ok(glyph(scene))
        }
        SceneChoice::AgentSession {
            session,
            agent,
            emoji_sheet,
            layout_options,
            cached_session,
        } => {
            let cached_opt = cached_session.read().ok().and_then(|g| g.clone());
            let loaded = match cached_opt {
                Some(loaded) => loaded,
                None => {
                    let loaded = agent_transcript::load_session(agent, session)
                        .map_err(|e| format!("agent session {session:?}: {e}"))?;
                    if let Ok(mut g) = cached_session.write() {
                        *g = Some(loaded.clone());
                    }
                    loaded
                }
            };
            let (session, rev_engine) = (*loaded).clone();

            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let staged = staging::stage_agent_session_with_options(
                        Some(atlas.font_atlas_mut()),
                        family,
                        session,
                        rev_engine,
                        *layout_options,
                    );
                    let trie = Arc::new(glyph_text::TrieSnapshot::new(
                        atlas.font_atlas_mut(),
                        family,
                        glyph_font::Face::Regular,
                        emoji.as_deref().map(|s| s.index()),
                    ));
                    (staged, trie)
                };
                let scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                return Ok(glyph(scene));
            }

            let mut atlas = EngineAtlas::open(Some(emoji_sheet))?;
            let staged = staging::stage_agent_session_with_options(
                Some(&mut atlas.font_atlas),
                atlas.family,
                session,
                rev_engine,
                *layout_options,
            );
            let scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            Ok(glyph(scene))
        }
        SceneChoice::Repo {
            dir,
            strategy,
            focus,
            wrap_mode,
            z_wrap_spacing,
            cluster_mode,
            tab_width,
            layout_mode,
            emoji_sheet,
        } => {
            if !dir.is_dir() {
                return Err(format!(
                    "repo scene path is not a directory: {}",
                    dir.display()
                ));
            }
            let params = glyph_layout::repo::RepoParams {
                wrap_mode: *wrap_mode,
                z_wrap_spacing: *z_wrap_spacing,
                cluster_mode: *cluster_mode,
                tab_width: *tab_width,
                layout_mode: *layout_mode,
                field_mode,
                ..Default::default()
            };
            let t_visual_start = std::time::Instant::now();
            let ready_prefetched = load
                .prefetched_repo
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let prefetched_walk_handle = load
                .prefetch
                .walk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let prefetched = if let Some(ready) = ready_prefetched {
                ready
            } else if let Some(h) = prefetched_walk_handle {
                let t_wait = std::time::Instant::now();
                let res = h
                    .join()
                    .unwrap_or_else(|_| repo::walk_only_prefetched(dir, params));
                log::info!("joined prefetched repo in {:?}", t_wait.elapsed());
                res
            } else if let Some(limits) = load.walk_limits {
                repo::walk_only_prefetched_with_limits(dir, params, limits)
                    .map_err(|e| e.to_string())?
            } else {
                repo::walk_only_prefetched(dir, params)
            };

            #[cfg(feature = "wgpu")]
            if let (Some(pipelines), Some(shared_atlas)) =
                (&load.shared_pipelines, &load.shared_atlas)
            {
                let t_staged_all = std::time::Instant::now();
                let (staged, trie) = {
                    let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
                    let family = repo_family_id(atlas.font_atlas());
                    let emoji = atlas.emoji_source().cloned();
                    let loaded = repo::try_load_repo_from_prefetched_with_atlas(
                        dir,
                        prefetched,
                        &params,
                        *strategy,
                        Some(&load.home),
                        layout::GlyphArena::new(),
                        None,
                        atlas.font_atlas_mut(),
                        family,
                        emoji.as_deref().map(|s| s.index()),
                    )?;
                    let trie = Arc::clone(&loaded.trie);
                    let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
                    (
                        loaded.into_staged(focus.as_deref(), slot_ink.as_deref().unwrap_or(&[])),
                        trie,
                    )
                };
                let staged_dur = t_staged_all.elapsed();
                let t_scene = std::time::Instant::now();
                let mut scene = GlyphScene::new_shared(
                    Arc::clone(pipelines),
                    Arc::clone(shared_atlas),
                    trie,
                    staged,
                    camera_mode,
                    cull,
                    field_mode,
                );
                scene.set_probe_layout_mode(*layout_mode);
                scene.set_probe_strategy(*strategy);
                let scene_dur = t_scene.elapsed();
                let visual_total = t_visual_start.elapsed();
                tracing::info!(
                    target: "glyph_engine::repo",
                    dir = %dir.display(),
                    staged_ms = staged_dur.as_secs_f64() * 1000.0,
                    scene_ms = scene_dur.as_secs_f64() * 1000.0,
                    total_ms = visual_total.as_secs_f64() * 1000.0,
                    "built 3D repo scene (shared atlas)"
                );
                return Ok(glyph(scene));
            }

            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let t_atlas = std::time::Instant::now();
            let mut atlas = if let Some(h) = prefetched_atlas_handle {
                let res = h
                    .join()
                    .map_err(|p| panic_payload_to_string("prefetched atlas", p))?;
                log::info!("joined prefetched atlas in {:?}", t_atlas.elapsed());
                res
            } else {
                EngineAtlas::open(Some(emoji_sheet))?
            };
            let atlas_wall = t_atlas.elapsed();

            let emoji = atlas.emoji_source.clone();
            let loaded = repo::try_load_repo_from_prefetched_with_atlas(
                dir,
                prefetched,
                &params,
                *strategy,
                Some(&load.home),
                layout::GlyphArena::new(),
                None,
                &mut atlas.font_atlas,
                atlas.family,
                emoji.as_deref().map(|s| s.index()),
            )?;

            let t_staged = std::time::Instant::now();
            let slot_ink = loaded.needs_slot_ink().then(|| atlas.slot_ink_table());
            let staged = loaded.into_staged(focus.as_deref(), slot_ink.as_deref().unwrap_or(&[]));
            let staged_dur = t_staged.elapsed();

            let t_scene = std::time::Instant::now();
            let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
            scene.set_probe_layout_mode(*layout_mode);
            scene.set_probe_strategy(*strategy);
            let scene_dur = t_scene.elapsed();
            let visual_total = t_visual_start.elapsed();

            tracing::info!(
                target: "glyph_engine::repo",
                dir = %dir.display(),
                atlas_ms = atlas_wall.as_secs_f64() * 1000.0,
                staged_ms = staged_dur.as_secs_f64() * 1000.0,
                scene_ms = scene_dur.as_secs_f64() * 1000.0,
                total_ms = visual_total.as_secs_f64() * 1000.0,
                "built 3D repo scene"
            );
            Ok(glyph(scene))
        }
    }
}

#[cfg(test)]
mod fallible_load_tests {
    use super::*;
    use glyph_gpu::budget::{Machine, SlotHome};
    use glyph_layout::repo::{RepoLayoutMode, RepoParams, Strategy, WalkResult};
    use glyph_scene_data::layout_types::RepoFile;

    fn tiny_budget_home() -> SlotHome {
        SlotHome {
            machine: Machine {
                host_available: Some(64),
                device_name: "test-tiny".into(),
                device: None,
                unified: false,
            },
            device_copy: false,
        }
    }

    #[test]
    fn try_load_repo_from_prefetched_returns_err_on_budget_refusal() {
        // Enough non-blank bytes that slot allocation exceeds a 64-byte host budget.
        let body = "fn main() { println!(\"hello world\"); }\n"
            .repeat(64)
            .into_bytes();
        let walk = WalkResult::from_files(vec![RepoFile::in_memory("src/main.rs", body)]);
        let params = RepoParams::default();
        let file_params = walk
            .files
            .iter()
            .map(|f| glyph_layout::repo::file_item_params(&params, f.bytes.len(), f.newline_count))
            .collect();
        let prefetched = glyph_layout::repo::PrefetchedRepo {
            walk,
            file_params,
            hyper_data: None,
        };
        let home = tiny_budget_home();
        let err = repo::try_load_repo_from_prefetched(
            std::path::Path::new("."),
            prefetched,
            &params,
            Strategy::Direct,
            Some(&home),
            layout::GlyphArena::new(),
            None,
        )
        .err()
        .expect("tiny 64-byte budget must return Err, not panic");
        assert!(
            err.contains("Refused") || err.contains("budget") || err.contains("host"),
            "unexpected budget error: {err}"
        );
    }

    #[test]
    fn try_build_scene_with_options_returns_err_on_missing_dir_and_missing_assets() {
        let load = SceneLoad::host();
        let choice_missing_dir = SceneChoice::Repo {
            dir: PathBuf::from("/nonexistent/glyph3d/repo/path"),
            strategy: Strategy::Hyper,
            focus: None,
            wrap_mode: fold::WrapMode::Back,
            z_wrap_spacing: 0.0,
            cluster_mode: fold::ClusterMode::Leader,
            tab_width: fold::TabWidth::ONE_CELL,
            layout_mode: RepoLayoutMode::Shelf,
            emoji_sheet: glyph_text::default_emoji_sheet(),
        };
        let err = try_build_scene_with_options(
            &load,
            &choice_missing_dir,
            CameraMode::Fly,
            SceneCullOptions::default(),
        )
        .err()
        .expect("nonexistent repo dir must return Err");
        assert!(err.contains("not a directory"), "unexpected err: {err}");

        let choice_missing_emoji = SceneChoice::Repo {
            dir: std::env::temp_dir(),
            strategy: Strategy::Hyper,
            focus: None,
            wrap_mode: fold::WrapMode::Back,
            z_wrap_spacing: 0.0,
            cluster_mode: fold::ClusterMode::Leader,
            tab_width: fold::TabWidth::ONE_CELL,
            layout_mode: RepoLayoutMode::Shelf,
            emoji_sheet: PathBuf::from("/nonexistent/glyph3d/emoji-sheet.bin"),
        };
        let err2 = try_build_scene_with_options(
            &load,
            &choice_missing_emoji,
            CameraMode::Fly,
            SceneCullOptions::default(),
        )
        .err()
        .expect("missing emoji sheet must return Err without panicking");
        assert!(err2.contains("emoji sheet"), "unexpected err: {err2}");
    }

    #[test]
    fn try_build_scene_respects_walk_limits_and_ready_prefetched_repo() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/fixtures/g-pick-repo");
        let choice = SceneChoice::Repo {
            dir: fixture.clone(),
            strategy: Strategy::Hyper,
            focus: None,
            wrap_mode: fold::WrapMode::Back,
            z_wrap_spacing: 0.0,
            cluster_mode: fold::ClusterMode::Leader,
            tab_width: fold::TabWidth::ONE_CELL,
            layout_mode: RepoLayoutMode::Shelf,
            emoji_sheet: glyph_text::default_emoji_sheet(),
        };

        // Tight file limit returns Err cleanly without panicking.
        let tight = SceneLoad::host().with_walk_limits(RepoWalkLimits {
            max_files: 1,
            max_bytes: 1024 * 1024,
            max_dirs: 100,
        });
        let err = try_build_scene_with_options(
            &tight,
            &choice,
            CameraMode::Fly,
            SceneCullOptions::default(),
        )
        .err()
        .expect("tight walk_limits must return Err");
        assert!(err.contains("source files"), "unexpected err: {err}");

        // Ready prefetched walk succeeds via single-pass bounded walk.
        let params = RepoParams {
            cluster_mode: fold::ClusterMode::Leader,
            tab_width: fold::TabWidth::ONE_CELL,
            layout_mode: RepoLayoutMode::Shelf,
            ..Default::default()
        };
        let prefetched = repo::walk_only_prefetched_with_limits(
            &fixture,
            params,
            RepoWalkLimits {
                max_files: 100,
                max_bytes: 10 * 1024 * 1024,
                max_dirs: 100,
            },
        )
        .expect("generous bounded walk must succeed");
        assert_eq!(prefetched.walk.files.len(), 5);
        let ready = SceneLoad::host().with_prefetched_repo(prefetched);
        let scene = try_build_scene_with_options(
            &ready,
            &choice,
            CameraMode::Fly,
            SceneCullOptions::default(),
        )
        .expect("ready prefetched repo must build cleanly");
        assert!(scene.instance_count() > 0);
    }
}
