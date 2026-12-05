//! The launcher's state: a `LaunchConfig` (the file it loaded, edited by
//! the controls) over the CLI's own defaults, and the UI state around it.
//!
//! There is no second copy of an option here. A choice row lists its enum's
//! clap `ValueEnum` variants, spelled and described by the derive the flag
//! uses; a value the user has not touched shows the CLI default (a `Cli`
//! parsed from no arguments); and what launches is the config itself,
//! written by the struct that reads it (`LaunchConfig::to_toml_string`).

use std::path::{Path, PathBuf};

use clap::{Parser, ValueEnum};

use crate::cli::Cli;
use crate::launch_config::{value_name, LaunchConfig};
use agent_scene::agent_transcript::agent_cli::{describe_dirs, nest_subagents};
use agent_scene::agent_transcript::SessionInfo;

/// Repo presets the repo field cycles through when the config names none.
/// Both are repo-relative, so they exist in every checkout.
pub const DEFAULT_REPO_PRESETS: &[&str] = &[".", "native/fixtures/g-pick-repo"];

/// Most-recent sessions (subagents left out) the session field cycles through.
const SESSION_PICKS: usize = 20;

/// How many repos `repo_presets` keeps once launches start adding to it;
/// the oldest added one goes first.
const REPO_PRESETS_MAX: usize = 16;

/// Which scene a launch opens — the config's scene keys, one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Wall,
    Repo,
    File,
    Agent,
    Demo,
}

impl Target {
    pub const ALL: [Target; 5] = [
        Target::Wall,
        Target::Repo,
        Target::File,
        Target::Agent,
        Target::Demo,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Target::Wall => "Wall",
            Target::Repo => "Repo",
            Target::File => "File",
            Target::Agent => "Agent",
            Target::Demo => "Demo",
        }
    }
}

/// Which panel a control is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Target,
    Layout,
    Graphics,
}

/// Every control, in focus (and drawing) order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Target,
    WallNamespace,
    RepoPath,
    FocusFile,
    FilePath,
    SessionPath,
    LayoutMode,
    WrapMode,
    ZWrapSpacing,
    RepoEngine,
    ClusterMode,
    FieldMode,
    TextDetail,
    ShowGlyphs,
    Greeking,
    FileBackgrounds,
    Cull,
    UiOverlay,
    PresentMode,
}

impl Control {
    pub const ALL: &'static [Control] = &[
        Control::Target,
        Control::WallNamespace,
        Control::RepoPath,
        Control::FocusFile,
        Control::FilePath,
        Control::SessionPath,
        Control::LayoutMode,
        Control::WrapMode,
        Control::ZWrapSpacing,
        Control::RepoEngine,
        Control::ClusterMode,
        Control::FieldMode,
        Control::TextDetail,
        Control::ShowGlyphs,
        Control::Greeking,
        Control::FileBackgrounds,
        Control::Cull,
        Control::UiOverlay,
        Control::PresentMode,
    ];

    pub fn section(self) -> Section {
        use Control::*;
        match self {
            Target | WallNamespace | RepoPath | FocusFile | FilePath | SessionPath => {
                Section::Target
            }
            LayoutMode | WrapMode | ZWrapSpacing | RepoEngine | ClusterMode => Section::Layout,
            FieldMode | TextDetail | ShowGlyphs | Greeking | FileBackgrounds | Cull | UiOverlay
            | PresentMode => Section::Graphics,
        }
    }

    pub fn label(self) -> &'static str {
        use Control::*;
        match self {
            Target => "Target",
            WallNamespace => "Namespace",
            RepoPath => "Repo",
            FocusFile => "Focus",
            FilePath => "File",
            SessionPath => "Session",
            LayoutMode => "Layout",
            WrapMode => "Wrap",
            ZWrapSpacing => "Z spacing",
            RepoEngine => "Engine",
            ClusterMode => "Cluster",
            FieldMode => "Field mode",
            TextDetail => "Text detail",
            ShowGlyphs => "Show glyphs",
            Greeking => "Greeking",
            FileBackgrounds => "File cards",
            Cull => "Culling",
            UiOverlay => "Egui overlay",
            PresentMode => "Present",
        }
    }

    pub fn is_text_input(self) -> bool {
        matches!(
            self,
            Control::WallNamespace
                | Control::RepoPath
                | Control::FocusFile
                | Control::FilePath
                | Control::SessionPath
        )
    }
}

/// One choice of a choice row: its CLI name, its help, whether it is the
/// current value.
#[derive(Clone, Debug, PartialEq)]
pub struct Opt {
    pub name: String,
    pub help: Option<String>,
    pub selected: bool,
}

/// What a control shows.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Choice(Vec<Opt>),
    Toggle(bool),
    /// A number, or `None` when it is the renderer's config default (shown
    /// with that default).
    Dial {
        value: Option<f64>,
        default: f64,
        unit: &'static str,
    },
    Text {
        value: String,
        placeholder: &'static str,
    },
}

fn options<T: ValueEnum + PartialEq>(current: &T) -> Vec<Opt> {
    T::value_variants()
        .iter()
        .map(|v| Opt {
            name: value_name(v),
            help: v
                .to_possible_value()
                .and_then(|p| p.get_help().map(|h| h.to_string())),
            selected: v == current,
        })
        .collect()
}

fn step_enum<T: ValueEnum + PartialEq + Clone>(current: &T, dir: i32) -> T {
    let all = T::value_variants();
    let i = all.iter().position(|v| v == current).unwrap_or(0) as i32;
    all[(i + dir).rem_euclid(all.len() as i32) as usize].clone()
}

/// The launcher.
pub struct Launcher {
    /// The options as loaded and edited. Scene keys live in the fields below
    /// until a launch writes the chosen one back.
    pub cfg: LaunchConfig,
    /// The config as loaded (scene keys included): what a save compares
    /// against, so only what the launcher changed is written.
    baseline: LaunchConfig,
    /// The CLI with no arguments: every default a control shows.
    defaults: Cli,
    /// `[lod]` as the renderer would resolve it under `cfg`'s sections.
    lod_defaults: (f64, f64),
    pub target: Target,
    pub wall_ns: String,
    pub repo_path: String,
    pub file_path: String,
    pub session_path: String,
    pub focus: Control,
    pub status: String,
    /// The file the options came from, if any.
    pub config_source: Option<PathBuf>,
    /// A config that failed to load: shown, and launching is refused until
    /// it loads (`r`), because the launch would silently drop it.
    pub config_error: Option<String>,
    /// Newest first, as rmuxai lists them; listed on first use, and again
    /// on reload.
    sessions: Option<Vec<SessionInfo>>,
    /// Where rmuxai looked (`agent sessions --dirs`, one line), or why the
    /// listing failed.
    session_dirs_report: String,
    /// The file the last launch wrote, kept so a launch can be repeated.
    pub last_launch: Option<PathBuf>,
}

impl Launcher {
    /// Built-in defaults only: reads no file and scans no directory (tests).
    pub fn defaults() -> Self {
        let defaults =
            Cli::try_parse_from(["glyph3d-native"]).expect("the CLI parses with no arguments");
        let wall_ns = defaults.wall_ns.clone();
        let mut l = Self {
            cfg: LaunchConfig::default(),
            baseline: LaunchConfig::default(),
            defaults,
            lod_defaults: (0.0, 0.0),
            target: Target::Repo,
            wall_ns,
            repo_path: ".".to_string(),
            file_path: crate::cli::default_text_file().display().to_string(),
            session_path: String::new(),
            focus: Control::Target,
            status: "Ready to launch".to_string(),
            config_source: None,
            config_error: None,
            sessions: Some(Vec::new()),
            session_dirs_report: "not listed (tests)".to_string(),
            last_launch: None,
        };
        l.resolve_lod_defaults();
        l
    }

    /// The launcher as a user opens it: the given config file, else
    /// `launch_config.toml` where the renderer looks for it.
    pub fn open(explicit: Option<PathBuf>) -> Self {
        let mut l = Self::defaults();
        l.sessions = None;
        l.load(explicit);
        l
    }

    fn resolve_lod_defaults(&mut self) {
        let lod = glyph_config::Settings::with_overrides(self.cfg.settings.clone())
            .map(|s| s.lod)
            .unwrap_or_else(|_| {
                glyph_config::Settings::with_overrides(toml::Table::new())
                    .expect("defaults load")
                    .lod
            });
        self.lod_defaults = (lod.text_detail_px as f64, lod.show_glyphs_px as f64);
    }

    /// (Re)load the config. The scene keys become the target and its path.
    pub fn load(&mut self, explicit: Option<PathBuf>) {
        let path = explicit.or_else(|| {
            [
                Path::new("launch_config.toml"),
                Path::new("../launch_config.toml"),
            ]
            .into_iter()
            .find(|p| p.is_file())
            .map(Path::to_path_buf)
        });
        self.sessions = None;
        let Some(path) = path else {
            self.baseline = LaunchConfig::default();
            self.config_source = None;
            self.config_error = None;
            self.status = "No launch_config.toml: CLI defaults".to_string();
            return;
        };
        match LaunchConfig::from_file(&path) {
            Ok(cfg) => {
                self.adopt(cfg);
                self.config_error = None;
                self.status = format!("Loaded {}", path.display());
            }
            Err(e) => {
                self.config_error = Some(e);
                self.status = "Config did not load: fix it and press [R]".to_string();
            }
        }
        self.config_source = Some(path);
    }

    /// Take a loaded config as the launcher's state.
    pub fn adopt(&mut self, mut cfg: LaunchConfig) {
        self.baseline = cfg.clone();
        self.target = if cfg.wall == Some(true) {
            Target::Wall
        } else if cfg.demo == Some(true) {
            Target::Demo
        } else if cfg.agent_session.is_some() {
            Target::Agent
        } else if cfg.load_repo.is_some() {
            Target::Repo
        } else if cfg.render_file.is_some() {
            Target::File
        } else {
            Target::Repo
        };
        if let Some(ns) = cfg.wall_ns.take() {
            self.wall_ns = ns;
        }
        if let Some(p) = cfg.load_repo.take() {
            self.repo_path = p.display().to_string();
        }
        if let Some(p) = cfg.render_file.take() {
            self.file_path = p.display().to_string();
        }
        if let Some(p) = cfg.agent_session.take() {
            // As written (`~` and all): a save writes it back unchanged.
            self.session_path = p;
        }
        cfg.wall = None;
        cfg.demo = None;
        self.cfg = cfg;
        self.resolve_lod_defaults();
    }

    pub fn repo_presets(&self) -> Vec<String> {
        self.cfg
            .repo_presets
            .clone()
            .unwrap_or_else(|| DEFAULT_REPO_PRESETS.iter().map(|p| p.to_string()).collect())
    }

    pub fn is_applicable(&self, c: Control) -> bool {
        if self.target == Target::Wall {
            return matches!(c, Control::Target | Control::WallNamespace);
        }
        match c {
            Control::WallNamespace => false,
            Control::RepoPath | Control::FocusFile | Control::LayoutMode | Control::RepoEngine => {
                self.target == Target::Repo
            }
            Control::FilePath => self.target == Target::File,
            Control::SessionPath => self.target == Target::Agent,
            Control::ZWrapSpacing | Control::WrapMode | Control::ClusterMode => {
                self.target != Target::Demo
            }
            _ => true,
        }
    }

    pub fn focus_next(&mut self, dir: i32) {
        let all = Control::ALL;
        let mut i = all.iter().position(|&c| c == self.focus).unwrap_or(0) as i32;
        loop {
            i = (i + dir).rem_euclid(all.len() as i32);
            if self.is_applicable(all[i as usize]) {
                self.focus = all[i as usize];
                return;
            }
        }
    }

    /// What `c` shows now.
    pub fn view(&self, c: Control) -> View {
        let d = &self.defaults;
        let cfg = &self.cfg;
        match c {
            Control::Target => View::Choice(
                Target::ALL
                    .iter()
                    .map(|t| Opt {
                        name: t.label().to_string(),
                        help: None,
                        selected: *t == self.target,
                    })
                    .collect(),
            ),
            Control::WallNamespace => View::Text {
                value: self.wall_ns.clone(),
                placeholder: "rs-wall",
            },
            Control::RepoPath => View::Text {
                value: self.repo_path.clone(),
                placeholder: ".",
            },
            Control::FocusFile => View::Text {
                value: cfg.focus_file.clone().unwrap_or_default(),
                placeholder: "(all files)",
            },
            Control::FilePath => View::Text {
                value: self.file_path.clone(),
                placeholder: "(this crate's main.rs)",
            },
            Control::SessionPath => View::Text {
                value: self.session_path.clone(),
                placeholder: "(◄/► picks a recent one)",
            },
            Control::LayoutMode => View::Choice(options(&cfg.layout_mode.unwrap_or(d.layout_mode))),
            Control::WrapMode => View::Choice(options(&cfg.wrap_mode.unwrap_or(d.wrap_mode))),
            Control::ZWrapSpacing => View::Dial {
                value: Some(cfg.z_wrap_spacing.unwrap_or(d.z_wrap_spacing)),
                default: d.z_wrap_spacing,
                unit: "x em",
            },
            Control::RepoEngine => View::Choice(options(&cfg.repo_engine.unwrap_or(d.repo_engine))),
            Control::ClusterMode => {
                View::Choice(options(&cfg.cluster_mode.unwrap_or(d.cluster_mode)))
            }
            Control::FieldMode => View::Choice(options(&cfg.field_mode.unwrap_or(d.field_mode))),
            Control::TextDetail => View::Dial {
                value: cfg.text_detail_px.map(f64::from),
                default: self.lod_defaults.0,
                unit: "px/row",
            },
            Control::ShowGlyphs => View::Dial {
                value: cfg.show_glyphs_px.map(f64::from),
                default: self.lod_defaults.1,
                unit: "px/row",
            },
            Control::Greeking => View::Toggle(cfg.greeking.unwrap_or(!d.no_greeking)),
            Control::FileBackgrounds => {
                View::Toggle(cfg.file_backgrounds.unwrap_or(d.file_backgrounds))
            }
            Control::Cull => View::Toggle(!cfg.no_cull.unwrap_or(d.no_cull)),
            Control::UiOverlay => View::Toggle(!cfg.no_ui.unwrap_or(d.no_ui)),
            Control::PresentMode => {
                View::Choice(options(&cfg.present_mode.unwrap_or(d.present_mode)))
            }
        }
    }

    /// ◄ (-1) / ► (+1) on the focused control: the previous/next choice, a
    /// dial step, a preset or a recent session, a toggle flipped.
    pub fn step(&mut self, dir: i32) {
        let d = &self.defaults;
        let cfg = &mut self.cfg;
        match self.focus {
            Control::Target => {
                let i = Target::ALL
                    .iter()
                    .position(|t| *t == self.target)
                    .unwrap_or(0) as i32;
                self.target = Target::ALL[(i + dir).rem_euclid(Target::ALL.len() as i32) as usize];
            }
            Control::RepoPath => {
                let presets = self.repo_presets();
                if presets.is_empty() {
                    return;
                }
                let n = presets.len() as i32;
                let i = match presets.iter().position(|p| *p == self.repo_path) {
                    Some(i) => (i as i32 + dir).rem_euclid(n),
                    None if dir > 0 => 0,
                    None => n - 1,
                };
                self.repo_path = presets[i as usize].clone();
            }
            Control::SessionPath => self.step_session(dir),
            Control::WallNamespace | Control::FocusFile | Control::FilePath => {}
            Control::LayoutMode => {
                cfg.layout_mode = Some(step_enum(&cfg.layout_mode.unwrap_or(d.layout_mode), dir))
            }
            Control::WrapMode => {
                cfg.wrap_mode = Some(step_enum(&cfg.wrap_mode.unwrap_or(d.wrap_mode), dir))
            }
            Control::RepoEngine => {
                cfg.repo_engine = Some(step_enum(&cfg.repo_engine.unwrap_or(d.repo_engine), dir))
            }
            Control::ClusterMode => {
                cfg.cluster_mode = Some(step_enum(&cfg.cluster_mode.unwrap_or(d.cluster_mode), dir))
            }
            Control::FieldMode => {
                cfg.field_mode = Some(step_enum(&cfg.field_mode.unwrap_or(d.field_mode), dir))
            }
            Control::PresentMode => {
                cfg.present_mode = Some(step_enum(&cfg.present_mode.unwrap_or(d.present_mode), dir))
            }
            Control::ZWrapSpacing => {
                let v = cfg.z_wrap_spacing.unwrap_or(d.z_wrap_spacing);
                // No ceiling: the layout takes any finite pitch >= 0
                // (`--z-wrap-spacing` refuses only negatives).
                cfg.z_wrap_spacing = Some(dial(v, dir, 0.05, 0.0, f64::INFINITY));
            }
            Control::TextDetail => {
                let v = cfg
                    .text_detail_px
                    .map(f64::from)
                    .unwrap_or(self.lod_defaults.0);
                cfg.text_detail_px = Some(dial(v, dir, 1.0, 1.0, 64.0) as f32);
            }
            Control::ShowGlyphs => {
                let v = cfg
                    .show_glyphs_px
                    .map(f64::from)
                    .unwrap_or(self.lod_defaults.1);
                cfg.show_glyphs_px = Some(dial(v, dir, 0.25, 0.0, 32.0) as f32);
            }
            Control::Greeking | Control::FileBackgrounds | Control::Cull | Control::UiOverlay => {
                self.toggle()
            }
        }
    }

    /// Space: flip a toggle, or step a choice forward.
    pub fn toggle(&mut self) {
        let d = &self.defaults;
        let cfg = &mut self.cfg;
        match self.focus {
            Control::Greeking => cfg.greeking = Some(!cfg.greeking.unwrap_or(!d.no_greeking)),
            Control::FileBackgrounds => {
                cfg.file_backgrounds = Some(!cfg.file_backgrounds.unwrap_or(d.file_backgrounds))
            }
            Control::Cull => cfg.no_cull = Some(!cfg.no_cull.unwrap_or(d.no_cull)),
            Control::UiOverlay => cfg.no_ui = Some(!cfg.no_ui.unwrap_or(d.no_ui)),
            c if c.is_text_input() => {}
            _ => self.step(1),
        }
    }

    /// The focused text field, for typing into.
    pub fn text_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            Control::WallNamespace => Some(&mut self.wall_ns),
            Control::RepoPath => Some(&mut self.repo_path),
            Control::FilePath => Some(&mut self.file_path),
            Control::SessionPath => Some(&mut self.session_path),
            Control::FocusFile => Some(self.cfg.focus_file.get_or_insert_with(String::new)),
            _ => None,
        }
    }

    /// The recent sessions, listed once by rmuxai's `agent sessions`
    /// (top-level sessions only: a subagent is opened by its id or path).
    /// A listing that fails says why in the status line and the sidebar.
    pub fn sessions(&mut self) -> &[SessionInfo] {
        if self.sessions.is_none() {
            let listed = crate::agent_transcript::agent_cli_from_launch_config(&self.cfg).and_then(
                |agent| {
                    self.session_dirs_report = describe_dirs(&agent.dirs()?);
                    agent.sessions()
                },
            );
            let found = match listed {
                Ok(all) => nest_subagents(&all)
                    .into_iter()
                    .map(|(top, _)| top.clone())
                    .take(SESSION_PICKS)
                    .collect(),
                Err(e) => {
                    self.session_dirs_report = e;
                    Vec::new()
                }
            };
            self.sessions = Some(found);
        }
        self.sessions.as_deref().unwrap_or_default()
    }

    /// The selected session's title and project, when it is a listed one.
    pub fn session_title(&self) -> Option<String> {
        let current = crate::launch_config::expand_home(Path::new(&self.session_path))
            .display()
            .to_string();
        let s = self
            .sessions
            .as_ref()?
            .iter()
            .find(|s| s.path == current || s.session_id == current)?;
        Some(match s.project.as_str() {
            "" => s.title.clone(),
            p => format!("{p} — {}", s.title),
        })
    }

    fn step_session(&mut self, dir: i32) {
        let current = crate::launch_config::expand_home(Path::new(&self.session_path))
            .display()
            .to_string();
        let paths: Vec<String> = self.sessions().iter().map(|s| s.path.clone()).collect();
        if paths.is_empty() {
            self.status = format!("No sessions in: {}", self.session_dirs_report);
            return;
        }
        let n = paths.len() as i32;
        let i = match paths.iter().position(|p| *p == current) {
            Some(i) => (i as i32 + dir).rem_euclid(n),
            None if dir > 0 => 0,
            None => n - 1,
        };
        self.session_path = paths[i as usize].clone();
    }

    /// Where rmuxai looks for sessions, or why it couldn't list them.
    pub fn session_dirs_report(&self) -> &str {
        match self.sessions {
            None => "not listed yet (◄/► on the session field lists them)",
            Some(_) => &self.session_dirs_report,
        }
    }

    /// The config a launch writes: the options as edited, plus the chosen
    /// scene's one key, its path made absolute against `cwd` (`run` resolves
    /// paths against where you typed it; the file outlives that).
    pub fn launch_config(&self, cwd: &Path) -> LaunchConfig {
        self.scene_config(Some(cwd))
    }

    /// The same config with the paths as typed: what a save writes into the
    /// user's own file.
    pub fn saved_config(&self) -> LaunchConfig {
        self.scene_config(None)
    }

    fn scene_config(&self, cwd: Option<&Path>) -> LaunchConfig {
        let abs = |s: &str, fallback: &str| -> PathBuf {
            let s = if s.trim().is_empty() {
                fallback
            } else {
                s.trim()
            };
            let Some(cwd) = cwd else {
                return PathBuf::from(s);
            };
            let p = crate::launch_config::expand_home(Path::new(s));
            if p.is_absolute() {
                p
            } else {
                cwd.join(p)
            }
        };
        let mut cfg = self.cfg.clone();
        if cfg
            .focus_file
            .as_deref()
            .is_some_and(|f| f.trim().is_empty())
        {
            cfg.focus_file = None;
        }
        match self.target {
            Target::Wall => {
                cfg.wall = Some(true);
                let ns = self.wall_ns.trim();
                if !ns.is_empty() && ns != self.defaults.wall_ns {
                    cfg.wall_ns = Some(ns.to_string());
                }
            }
            Target::Repo => cfg.load_repo = Some(abs(&self.repo_path, ".")),
            Target::File => {
                cfg.render_file = Some(abs(
                    &self.file_path,
                    &crate::cli::default_text_file().display().to_string(),
                ))
            }
            Target::Agent => cfg.agent_session = Some(session_arg(&self.session_path, cwd)),
            Target::Demo => cfg.demo = Some(true),
        }
        if self.target != Target::Repo {
            cfg.focus_file = None;
        }
        cfg
    }
}

impl Launcher {
    /// Add the repo about to launch to `repo_presets` if it is not there, so
    /// ◄/► offers it next time. Built-in presets are written out the first
    /// time, so the list in the file is the whole cycle.
    pub fn remember_repo(&mut self) {
        let repo = self.repo_path.trim();
        if self.target != Target::Repo || repo.is_empty() {
            return;
        }
        let mut presets = self.repo_presets();
        if presets.iter().any(|p| p == repo) {
            return;
        }
        presets.push(repo.to_string());
        let builtin = |p: &String| DEFAULT_REPO_PRESETS.contains(&p.as_str());
        while presets.len() > REPO_PRESETS_MAX {
            match presets.iter().position(|p| !builtin(p)) {
                Some(i) => presets.remove(i),
                None => break,
            };
        }
        self.cfg.repo_presets = Some(presets);
    }

    /// Where a save goes: the file the options came from, else a new
    /// `launch_config.toml` here (the first place the renderer looks).
    pub fn save_path(&self) -> PathBuf {
        self.config_source
            .clone()
            .unwrap_or_else(|| PathBuf::from("launch_config.toml"))
    }

    /// Save what the launcher changed into the user's config (see `save`).
    /// `Ok(false)`: nothing had changed.
    pub fn save(&mut self) -> Result<bool, String> {
        if self.config_error.is_some() {
            return Err("the config did not load; not saving over it".to_string());
        }
        let path = self.save_path();
        let changed = self.saved_config();
        let wrote = super::save::save(&path, &self.baseline, &changed)?;
        self.baseline = changed;
        self.config_source = Some(path);
        Ok(wrote)
    }
}

fn dial(v: f64, dir: i32, step: f64, lo: f64, hi: f64) -> f64 {
    let stepped = ((v / step).round() + dir as f64) * step;
    // Two decimals: 0.15 + 0.05 is 0.2, not 0.20000000000000001.
    ((stepped.clamp(lo, hi)) * 100.0).round() / 100.0
}

/// What a launch passes as `agent_session`: a path that names a file
/// (relative to `cwd`) made absolute, as the other scene paths are; anything
/// else (a session id, an agent's name) as typed, for rmuxai to resolve.
/// With no `cwd` (a save into the user's own file), as typed.
fn session_arg(typed: &str, cwd: Option<&Path>) -> String {
    let typed = typed.trim();
    let Some(cwd) = cwd else {
        return typed.to_string();
    };
    let p = crate::launch_config::expand_home(Path::new(typed));
    let full = if p.is_absolute() { p } else { cwd.join(p) };
    if !typed.is_empty() && full.is_file() {
        full.display().to_string()
    } else {
        typed.to_string()
    }
}
