//! The glyph engine, lifted out of `glyph3d-native`: the 3D scene ([`glyph_scene`], [`scene`]),
//! layout stacking and its controller ([`layout_stack`]), repository loads ([`repo`]),
//! relayout ([`relayout`]), text scenes ([`text_scene`]), agent-session staging ([`staging`]),
//! the scripted op stream ([`ops`]), the scene builders (`build_scene*`, [`SceneLoad`],
//! [`SceneChoice`]) and, under `wgpu`, the offscreen driver ([`offscreen`]). It sits above the
//! foundation crates and `agent-scene`, and below the CLI, the launch config and the windows.

use std::path::PathBuf;

use agent_scene::{agent_transcript, spatial_scene};
use glyph_config as config;
use glyph_gpu::budget;
#[cfg(feature = "wgpu")]
use glyph_gpu::gpu::GpuContext;
use glyph_layout::layout;
use glyph_text::{atlas, fold};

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
/// atlas, on their own threads), which the build joins instead of doing
/// them again. Default: none started.
#[derive(Clone, Default)]
pub struct Prefetch {
    pub walk: std::sync::Arc<
        std::sync::Mutex<Option<std::thread::JoinHandle<glyph_layout::repo::PrefetchedRepo>>>,
    >,
    pub atlas: std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<atlas::Atlas>>>>,
}

/// What building a scene takes beyond its choice (2026-10-31: in place of
/// the GPU context and colour format it took; a scene holds no device
/// type, and its renderer is built from it afterwards).
#[derive(Clone)]
pub struct SceneLoad {
    /// Where the scene's glyph slots will live.
    pub home: budget::SlotHome,
    pub prefetch: Prefetch,
}

impl SceneLoad {
    #[cfg(feature = "wgpu")]
    /// A wgpu driver's: its adapter's memory and a device copy of the slots.
    /// Attach background-prefetched loads with [`Self::with_prefetch`].
    pub fn of(ctx: &GpuContext) -> Self {
        Self {
            home: budget::SlotHome::of(ctx),
            prefetch: Prefetch::default(),
        }
    }

    /// A host that draws the scene with its own renderer: the host's
    /// memory, no device copy, nothing prefetched.
    pub fn host() -> Self {
        Self {
            home: budget::SlotHome::host(),
            prefetch: Prefetch::default(),
        }
    }

    /// Attach loads started before the scene is built.
    pub fn with_prefetch(mut self, prefetch: Prefetch) -> Self {
        self.prefetch = prefetch;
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

/// Build a GlyphScene from ALREADY-STAGED content — the P1-live entry for
/// callers that OWN their content (the seam's envelope path: bytes through
/// `repo::load_items` + `into_staged`, `PickContext::content` injected by
/// the caller). No probe: this is the offscreen/linked-embedder shape.
/// Builds the default field (Derived since 2026-10-11);
/// [`build_scene_from_staged_mode`] takes the mode.
pub fn build_scene_from_staged(
    atlas: std::sync::Arc<atlas::Atlas>,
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

/// [`build_scene_from_staged`] with the field mode threaded through: the
/// live loop's rebuilds keep the mode the run was launched with (until
/// 2026-10-10 they hardcoded Instanced, so a `--field-mode derived` live
/// session silently rebuilt as Instanced on the first edit).
pub fn build_scene_from_staged_mode(
    atlas: std::sync::Arc<atlas::Atlas>,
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

/// The PROBED twin of [`build_scene_from_staged_mode`] — installs the Debug
/// panel's read-back channel before type erasure, so a live rebuilt scene
/// keeps its panel (the windowed live loop's shape: rebuild + restyle while
/// the viewer watches).
pub fn build_scene_from_staged_probed(
    atlas: std::sync::Arc<atlas::Atlas>,
    staged: text_scene::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_field::GlyphFieldMode,
) -> (Box<dyn SceneLike>, Option<glyph_scene::UiProbe>) {
    let mut scene = GlyphScene::new(atlas, staged, camera_mode, cull, field_mode);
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
    atlas: std::sync::Arc<atlas::Atlas>,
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
    let loaded = repo::load_texts(texts, offsets, &params, Some(&load.home))?;
    let mut staged = loaded.into_staged(None, &atlas.slot_ink);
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
            // A one-file repo load (2026-10-11): HyperLayout, flat paint and
            // whichever field was asked for.
            let params = glyph_layout::repo::RepoParams {
                wrap_mode: *wrap_mode,
                z_wrap_spacing: *z_wrap_spacing,
                cluster_mode: *cluster_mode,
                tab_width: *tab_width,
                field_mode,
                ..Default::default()
            };
            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let atlas = std::sync::Arc::new(match prefetched_atlas_handle {
                Some(handle) => handle.join().expect("prefetched atlas thread panicked"),
                None => atlas::Atlas::load(emoji_sheet),
            });
            let home = &load.home;
            let load = repo::load_file(file, *copies, &params, Some(home));
            log::info!(
                "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                file.display(),
                load.files.len(),
                load.stats.records,
                load.stats.instances,
                load.stats.blanks,
            );
            let staged = load.into_staged(None, &atlas.slot_ink);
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
                    // Fail loud: a session that can't be read (no `agent`, an
                    // unknown session, a stream off the contract) is the
                    // finding, never an empty carrel.
                    let loaded = agent_transcript::load_session(agent, session)
                        .unwrap_or_else(|e| panic!("agent session {session:?}: {e}"));
                    if let Ok(mut g) = cached_session.write() {
                        *g = Some(loaded.clone());
                    }
                    loaded
                }
            };
            let (session, rev_engine) = (*loaded).clone();

            let atlas = std::sync::Arc::new(atlas::Atlas::load(emoji_sheet));
            let staged = staging::stage_agent_session_with_options(
                Some(&atlas.trie),
                &atlas.slot_ink,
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
            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let prefetched_walk_handle = load
                .prefetch
                .walk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let home = &load.home;
            let (load, atlas, atlas_wall) = std::thread::scope(|s| {
                let atlas_handle = s.spawn(move || {
                    let t = std::time::Instant::now();
                    let a = if let Some(h) = prefetched_atlas_handle {
                        let res = h.join().expect("prefetched atlas thread panicked");
                        log::info!("joined prefetched atlas in {:?}", t.elapsed());
                        res
                    } else {
                        atlas::Atlas::load(emoji_sheet)
                    };
                    (a, t.elapsed())
                });
                let prefetched = if let Some(h) = prefetched_walk_handle {
                    let t_wait = std::time::Instant::now();
                    let res = h.join().unwrap_or_else(|_| {
                        glyph_layout::repo::prefetch_repo(dir, params, *strategy)
                    });
                    log::info!("joined prefetched repo in {:?}", t_wait.elapsed());
                    res
                } else {
                    glyph_layout::repo::prefetch_repo(dir, params, *strategy)
                };
                let arena = layout::GlyphArena::new();
                let load = repo::load_repo_from_prefetched(
                    dir,
                    prefetched,
                    &params,
                    *strategy,
                    Some(home),
                    arena,
                    None,
                );
                let (a, dur) = atlas_handle.join().expect("atlas load thread panicked");
                (load, a, dur)
            });
            load.print_stats();

            let t_staged = std::time::Instant::now();
            let staged = load.into_staged(focus.as_deref(), &atlas.slot_ink);
            let staged_dur = t_staged.elapsed();

            let t_scene = std::time::Instant::now();
            let mut scene = GlyphScene::new(
                std::sync::Arc::new(atlas),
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
                "visual: atlas {:.3}s (concurrent) | staged {:.3}s | scene {:.3}s | total visual init {:.3}s",
                atlas_wall.as_secs_f64(),
                staged_dur.as_secs_f64(),
                scene_dur.as_secs_f64(),
                visual_total.as_secs_f64(),
            );
            glyph(scene)
        }
    }
}

fn verify_atlas_assets(
    atlas_dir: &std::path::Path,
    emoji_sheet: &std::path::Path,
) -> Result<(), String> {
    for name in ["curves.bin", "glyphmap.bin", "glyphs.bin", "codepoints.bin"] {
        let path = atlas_dir.join(name);
        let meta = std::fs::metadata(&path).map_err(|e| {
            format!(
                "missing or unreadable baked atlas asset {}: {e}",
                path.display()
            )
        })?;
        if !meta.is_file() {
            return Err(format!(
                "baked atlas asset is not a regular file: {}",
                path.display()
            ));
        }
    }
    let emoji_meta = std::fs::metadata(emoji_sheet).map_err(|e| {
        format!(
            "missing or unreadable emoji sheet {}: {e}",
            emoji_sheet.display()
        )
    })?;
    if !emoji_meta.is_file() {
        return Err(format!(
            "emoji sheet is not a regular file: {}",
            emoji_sheet.display()
        ));
    }
    Ok(())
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

fn try_load_atlas_from(
    atlas_dir: &std::path::Path,
    emoji_sheet: &std::path::Path,
) -> Result<atlas::Atlas, String> {
    verify_atlas_assets(atlas_dir, emoji_sheet)?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atlas::Atlas::load_from(atlas_dir, emoji_sheet)
    }))
    .map_err(|payload| panic_payload_to_string("atlas load", payload))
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
            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let atlas = std::sync::Arc::new(match prefetched_atlas_handle {
                Some(handle) => handle
                    .join()
                    .map_err(|p| panic_payload_to_string("prefetched atlas", p))?,
                None => try_load_atlas_from(&glyph_text::atlas_dir(), emoji_sheet)?,
            });
            let loaded = repo::try_load_file(file, *copies, &params, Some(&load.home))?;
            log::info!(
                "loaded {}: {} views over one buffer, {} records → {} glyph instances ({} blank/missing dropped)",
                file.display(),
                loaded.files.len(),
                loaded.stats.records,
                loaded.stats.instances,
                loaded.stats.blanks,
            );
            let staged = loaded.into_staged(None, &atlas.slot_ink);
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
            let atlas =
                std::sync::Arc::new(try_load_atlas_from(&glyph_text::atlas_dir(), emoji_sheet)?);
            let staged = staging::stage_agent_session_with_options(
                Some(&atlas.trie),
                &atlas.slot_ink,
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
            let atlas_dir = glyph_text::atlas_dir();
            let prefetched_atlas_handle = load
                .prefetch
                .atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if prefetched_atlas_handle.is_none() {
                verify_atlas_assets(&atlas_dir, emoji_sheet)?;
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
            let prefetched_walk_handle = load
                .prefetch
                .walk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let home = &load.home;
            let (loaded, atlas, atlas_wall) = std::thread::scope(|s| {
                let atlas_dir_ref = &atlas_dir;
                let atlas_handle = s.spawn(
                    move || -> Result<(atlas::Atlas, std::time::Duration), String> {
                        let t = std::time::Instant::now();
                        let a = if let Some(h) = prefetched_atlas_handle {
                            let res = h
                                .join()
                                .map_err(|p| panic_payload_to_string("prefetched atlas", p))?;
                            log::info!("joined prefetched atlas in {:?}", t.elapsed());
                            res
                        } else {
                            try_load_atlas_from(atlas_dir_ref, emoji_sheet)?
                        };
                        Ok((a, t.elapsed()))
                    },
                );
                let prefetched = if let Some(h) = prefetched_walk_handle {
                    let t_wait = std::time::Instant::now();
                    let res = h.join().unwrap_or_else(|_| {
                        glyph_layout::repo::prefetch_repo(dir, params, *strategy)
                    });
                    log::info!("joined prefetched repo in {:?}", t_wait.elapsed());
                    res
                } else {
                    glyph_layout::repo::prefetch_repo(dir, params, *strategy)
                };
                let arena = layout::GlyphArena::new();
                let load_res = repo::try_load_repo_from_prefetched(
                    dir,
                    prefetched,
                    &params,
                    *strategy,
                    Some(home),
                    arena,
                    None,
                );
                let atlas_res = atlas_handle
                    .join()
                    .map_err(|p| panic_payload_to_string("atlas load thread", p))?;
                match (load_res, atlas_res) {
                    (Ok(loaded), Ok((a, dur))) => Ok((loaded, a, dur)),
                    (Err(e), _) => Err(e),
                    (_, Err(e)) => Err(e),
                }
            })?;

            let t_staged = std::time::Instant::now();
            let staged = loaded.into_staged(focus.as_deref(), &atlas.slot_ink);
            let staged_dur = t_staged.elapsed();

            let t_scene = std::time::Instant::now();
            let mut scene = GlyphScene::new(
                std::sync::Arc::new(atlas),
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
}
