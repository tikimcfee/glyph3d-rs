//! glyph3d-native library — core engine for glyph layout, text parsing, and GPU rendering.

use std::path::{Path, PathBuf};

pub mod agent_transcript;
pub mod atlas;
pub mod budget;
pub mod cli;
pub mod config;
pub mod fixture;
pub mod float_tables;
pub mod fold;
pub mod glyph_scene;
pub mod glyph_trie;
#[cfg(feature = "wgpu")]
pub mod gpu;
pub mod hyper_oracle;
pub mod launch_config;
#[cfg(feature = "launcher")]
pub mod launcher;
pub mod layout;
pub mod layout_hyper;
pub mod layout_stack;
pub mod library;
#[cfg(feature = "wgpu")]
pub mod offscreen;
pub mod relayout;
pub mod repo;
pub mod revision;
pub mod scene;
pub mod seam;
pub mod spatial_scene;
pub mod text;
pub mod text_scene;
pub mod views;
pub mod wall;
#[cfg(feature = "windowed")]
pub mod windowed;

pub use atlas::default_trie;
pub use cli::{apply_op, parse_verb, Op};
pub use glyph_scene::{CameraMode, GlyphScene};
#[cfg(feature = "wgpu")]
pub use gpu::GpuContext;
pub use layout::{LayoutEngine, LayoutGlyphs, VerifyLayout};
#[cfg(feature = "wgpu")]
pub use scene::SceneRenderer;
pub use scene::{DemoScene, SceneLike};

pub const OFFSCREEN_WIDTH: u32 = 1600;
pub const OFFSCREEN_HEIGHT: u32 = 1000;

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
        strategy: repo::Strategy,
        focus: Option<String>,
        wrap_mode: fold::WrapMode,
        z_wrap_spacing: f64,
        cluster_mode: fold::ClusterMode,
        tab_width: fold::TabWidth,
        layout_mode: repo::RepoLayoutMode,
        emoji_sheet: PathBuf,
    },
}

/// Compile-time repository `assets/` root (`<crate>/../assets`).
pub fn repo_assets_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets")
}

/// Installed resource roots relative to `exe`:
/// - macOS `.app` bundle (`Contents/MacOS/<bin>` -> `Contents/Resources`)
/// - Unix/XDG prefix install (`<prefix>/bin/<bin>` -> `<prefix>/share/glyph3d-wall`)
fn installed_resource_dirs_for(exe: &Path) -> Vec<PathBuf> {
    let Some(bin_dir) = exe.parent() else {
        return Vec::new();
    };
    let Some(prefix) = bin_dir.parent() else {
        return Vec::new();
    };
    let mut dirs = Vec::with_capacity(2);
    if bin_dir.file_name().is_some_and(|n| n == "MacOS") {
        dirs.push(prefix.join("Resources"));
    }
    if bin_dir.file_name().is_some_and(|n| n == "bin") {
        dirs.push(prefix.join("share/glyph3d-wall"));
    }
    dirs
}

/// Resolve a runtime asset in one place:
/// 1. `explicit` flag path (`--emoji-sheet PATH`), when given
/// 2. Bundle `Contents/Resources/<rel>` (macOS `.app`) or `<prefix>/share/glyph3d-wall/<rel>`
///    (Linux/XDG prefix install), when present on disk
/// 3. Repository checkout `<repo>/assets/<rel>`
pub fn resolve_runtime_asset(explicit: Option<&Path>, rel: &str) -> PathBuf {
    resolve_runtime_asset_with(
        explicit,
        std::env::current_exe().ok().as_deref(),
        &repo_assets_dir(),
        rel,
    )
}

/// Pure, testable core of [`resolve_runtime_asset`].
pub fn resolve_runtime_asset_with(
    explicit: Option<&Path>,
    current_exe: Option<&Path>,
    repo_assets: &Path,
    rel: &str,
) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(exe) = current_exe {
        for resources in installed_resource_dirs_for(exe) {
            let candidate = resources.join(rel);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    repo_assets.join(rel)
}

pub fn atlas_dir() -> PathBuf {
    resolve_runtime_asset(None, "atlas/codepoints.bin")
        .parent()
        .expect("atlas/codepoints.bin has a parent directory")
        .to_path_buf()
}

/// Resolve the colour-emoji sheet path: explicit `--emoji-sheet` flag first,
/// then bundle `Contents/Resources/atlas/emoji-sheet.bin` (or Linux XDG share),
/// then the repository checkout's `assets/atlas/emoji-sheet.bin`.
pub fn resolve_emoji_sheet(explicit: Option<&Path>) -> PathBuf {
    resolve_runtime_asset(explicit, "atlas/emoji-sheet.bin")
}

pub fn default_emoji_sheet() -> PathBuf {
    resolve_emoji_sheet(None)
}

/// Display name set on `NSProcessInfo` before winit builds the macOS application menu.
pub const WALL_MACOS_APP_NAME: &str = "Glyph3D Wall";

/// Set macOS `NSProcessInfo.processName` so winit 0.30's default application menu
/// (`About …`, `Hide …`, `Quit …`) and standard About panel show `name` rather
/// than the binary filename (`glyph3d-native`). Must run before `EventLoop::build`.
#[cfg(all(feature = "windowed", target_os = "macos"))]
pub fn set_macos_process_name(name: &str) {
    let ns_name = objc2_foundation::NSString::from_str(name);
    // SAFETY: Foundation documents `setProcessName:` as unsynchronised against
    // concurrent readers of `processName`; callers run this once at startup
    // before spawning worker threads or creating winit's `EventLoop`.
    unsafe {
        objc2_foundation::NSProcessInfo::processInfo().setProcessName(&ns_name);
    }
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
    pub field_mode: glyph_scene::GlyphFieldMode,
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
            field_mode: glyph_scene::GlyphFieldMode::default(),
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
    pub walk:
        std::sync::Arc<std::sync::Mutex<Option<std::thread::JoinHandle<repo::PrefetchedRepo>>>>,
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

/// Build a GlyphScene from ALREADY-STAGED content — the P1-live entry for
/// callers that OWN their content (the seam's envelope path: bytes through
/// `repo::load_items` + `into_staged`, `PickContext::content` injected by
/// the caller). No probe: this is the offscreen/linked-embedder shape.
/// Builds the default field (Derived since 2026-10-11);
/// [`build_scene_from_staged_mode`] takes the mode.
pub fn build_scene_from_staged(
    atlas: std::sync::Arc<atlas::Atlas>,
    staged: text::StagedText,
    camera_mode: CameraMode,
    cull: bool,
) -> Box<dyn SceneLike> {
    build_scene_from_staged_mode(
        atlas,
        staged,
        camera_mode,
        cull,
        glyph_scene::GlyphFieldMode::default(),
    )
}

/// [`build_scene_from_staged`] with the field mode threaded through: the
/// live loop's rebuilds keep the mode the run was launched with (until
/// 2026-10-10 they hardcoded Instanced, so a `--field-mode derived` live
/// session silently rebuilt as Instanced on the first edit).
pub fn build_scene_from_staged_mode(
    atlas: std::sync::Arc<atlas::Atlas>,
    staged: text::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_scene::GlyphFieldMode,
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
    staged: text::StagedText,
    camera_mode: CameraMode,
    cull: bool,
    field_mode: glyph_scene::GlyphFieldMode,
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
    params: &repo::RepoParams,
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
    let params = repo::RepoParams {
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
            let params = repo::RepoParams {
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
            let staged = agent_transcript::stage_agent_session_with_options(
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
            let params = repo::RepoParams {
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
                    let res = h
                        .join()
                        .unwrap_or_else(|_| repo::prefetch_repo(dir, params, *strategy));
                    log::info!("joined prefetched repo in {:?}", t_wait.elapsed());
                    res
                } else {
                    repo::prefetch_repo(dir, params, *strategy)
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
