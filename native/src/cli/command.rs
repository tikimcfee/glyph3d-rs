//! Strongly-typed execution commands dispatched from CLI options.

use super::args::{default_text_file, Cli};
use crate::launch_config::PresentMode;
use glyph_engine::ops::Op;
use glyph_engine::{SceneChoice, SceneCullOptions};
use glyph_layout::repo::{RepoParams, Strategy};
use glyph_text::resolve_emoji_sheet;
use std::path::PathBuf;

/// Top-level action requested via the CLI.
#[derive(Debug)]
pub enum CliCommand {
    /// Generate shell completions and exit.
    GenerateCompletion { shell: clap_complete::Shell },
    /// Inspect and print GPU device profile / key, then exit.
    GpuInfo(GpuInfoMode),
    /// Reference port parity check over .pipe.bin fixtures.
    Fixture(FixtureTask),
    /// Headless repo scan, layout, and statistics measurement without a GPU.
    RepoScanOnly {
        dir: PathBuf,
        params: RepoParams,
        strategy: Strategy,
    },
    /// Render execution plan (windowed or offscreen).
    Render(RenderPlan),
    /// Open the 3D-by-default window manager & compositor (`--stage`).
    Stage {
        namespace: String,
        repo_dir: Option<PathBuf>,
        control_socket: Option<PathBuf>,
        surface_socket: Option<PathBuf>,
        wayland_display: Option<String>,
        launch_apps: Vec<String>,
        wm_mod: String,
        wm_mod_explicit: bool,
        state_path: Option<PathBuf>,
        shader_dir: Option<PathBuf>,
        config_path: Option<PathBuf>,
        log_path: Option<PathBuf>,
        dev_plugins: bool,
        plugin_dir: Option<PathBuf>,
        ui_plugin: Option<PathBuf>,
        initial_perspective: bool,
    },
    /// Open the wall's window. `pattern`: show the fixed test screen
    /// instead of live terminals.
    Wall {
        emoji_sheet: PathBuf,
        pattern: bool,
        /// The termd namespace its terminals live in.
        namespace: String,
        /// Extra termd namespaces to attach alongside `namespace` (defaults to `["agents"]`).
        extra_namespaces: Vec<String>,
        /// Exit after this many frames (`--frames`).
        frames: Option<u32>,
    },
    /// Render the wall cell renderer test pattern offscreen.
    WallTestPattern {
        emoji_sheet: PathBuf,
        screenshot: Option<PathBuf>,
        frames: u32,
        zoom: f32,
    },
    /// Render the wall chrome showcase pattern offscreen.
    WallChromePattern {
        emoji_sheet: PathBuf,
        screenshot: Option<PathBuf>,
        frames: u32,
        zoom: f32,
    },
    /// Render a deterministic wall golden layout scene offscreen.
    WallGolden {
        scene: String,
        emoji_sheet: PathBuf,
        screenshot: Option<PathBuf>,
        frames: u32,
    },
    /// Replay a recorded terminal byte stream on the wall renderer offscreen.
    WallReplay {
        file: PathBuf,
        cols: u16,
        rows: u16,
        emoji_sheet: PathBuf,
        screenshot: Option<PathBuf>,
        frames: u32,
        zoom: f32,
    },
}

/// Mode for GPU information inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuInfoMode {
    Key,
    Profile,
}

/// Fixture parity tasks.
#[derive(Debug, Clone)]
pub enum FixtureTask {
    Reference(Vec<PathBuf>),
    Trie(Vec<PathBuf>),
    Fold(Vec<PathBuf>),
    /// HyperLayout vs the oracle-backed fold; the mode and the tab width
    /// apply to directory and text inputs (fixtures carry their own).
    HyperOracle(
        Vec<PathBuf>,
        glyph_text::fold::ClusterMode,
        glyph_text::fold::TabWidth,
    ),
}

/// Execution plan for rendering a scene.
#[derive(Debug)]
pub struct RenderPlan {
    pub choice: SceneChoice,
    pub cull_opts: SceneCullOptions,
    pub ops: Vec<Op>,
    pub target: RenderTarget,
}

/// Render output target: offscreen screenshot vs interactive window.
#[derive(Debug)]
pub enum RenderTarget {
    Offscreen {
        path: PathBuf,
        frames: u32,
        zoom: f32,
    },
    Windowed {
        no_ui: bool,
        shot: Option<(u64, PathBuf)>,
        present_mode: PresentMode,
        frames: Option<u32>,
    },
}

impl Cli {
    /// The tab stops a repo load lays out with: `--tab-width`, else the
    /// config's `[layout] tab_width_cells` (2026-10-11).
    pub fn resolved_tab_width(&self) -> glyph_text::fold::TabWidth {
        self.tab_width
            .unwrap_or_else(|| glyph_config::settings().layout.tab_width())
    }

    /// The tab stops `--render-file`'s one-item load lays out with:
    /// `--tab-width`, else the config's `[layout] render_file_tab_width_cells`
    /// (4, what the CPU text stager it replaced laid out; 2026-10-11).
    pub fn resolved_render_file_tab_width(&self) -> glyph_text::fold::TabWidth {
        self.tab_width
            .unwrap_or_else(|| glyph_config::settings().layout.render_file_tab_width())
    }

    /// Resolve the parsed CLI flags into an explicit, strongly typed command.
    pub fn action(&self) -> CliCommand {
        if let Some(shell) = self.generate {
            return CliCommand::GenerateCompletion { shell };
        }

        if self.gpu_key {
            return CliCommand::GpuInfo(GpuInfoMode::Key);
        }
        if self.gpu_profile {
            return CliCommand::GpuInfo(GpuInfoMode::Profile);
        }

        // Fixture parity tasks
        if !self.fixture_reference.is_empty() {
            return CliCommand::Fixture(FixtureTask::Reference(self.fixture_reference.clone()));
        }
        if !self.fixture_trie.is_empty() {
            return CliCommand::Fixture(FixtureTask::Trie(self.fixture_trie.clone()));
        }
        if !self.fixture_fold.is_empty() {
            return CliCommand::Fixture(FixtureTask::Fold(self.fixture_fold.clone()));
        }
        if !self.hyper_oracle_check.is_empty() {
            return CliCommand::Fixture(FixtureTask::HyperOracle(
                self.hyper_oracle_check.clone(),
                self.cluster_mode,
                self.resolved_tab_width(),
            ));
        }

        if self.repo_scan_only {
            let dir = self
                .load_repo
                .clone()
                .expect("--repo-scan-only needs --load-repo");
            let params = RepoParams {
                wrap_mode: self.wrap_mode,
                z_wrap_spacing: self.z_wrap_spacing,
                cluster_mode: self.cluster_mode,
                tab_width: self.resolved_tab_width(),
                layout_mode: self.layout_mode,
                field_mode: self.field_mode,
                ..Default::default()
            };
            return CliCommand::RepoScanOnly {
                dir,
                params,
                strategy: self.repo_engine,
            };
        }

        let emoji_sheet = resolve_emoji_sheet(self.emoji_sheet.as_deref());
        let wall_extra_ns = wall_core::live_config::resolve_extra_namespaces(
            self.wall_extra_ns_explicit
                .then_some(self.wall_extra_ns.as_slice()),
            &self.wall_ns,
        );
        if self.stage
            || self.stage_repo.is_some()
            || self.stage_socket.is_some()
            || self.stage_surface_socket.is_some()
            || self.stage_wayland.is_some()
            || !self.stage_app.is_empty()
            || self.stage_mod.is_some()
            || self.stage_state.is_some()
            || self.stage_shader_dir.is_some()
            || self.stage_config.is_some()
            || self.stage_log.is_some()
            || self.stage_dev_plugins
            || self.stage_plugin_dir.is_some()
            || self.stage_ui_plugin.is_some()
            || self.stage_perspective
        {
            let env_dev_plugins = std::env::var("GLYPH_STAGE_DEV_PLUGINS")
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                .unwrap_or(false);
            return CliCommand::Stage {
                namespace: self.stage_ns.clone(),
                repo_dir: self.stage_repo.clone().or_else(|| self.load_repo.clone()),
                control_socket: self.stage_socket.clone(),
                surface_socket: self.stage_surface_socket.clone(),
                wayland_display: self.stage_wayland.clone(),
                launch_apps: self.stage_app.clone(),
                wm_mod: self.stage_mod.clone().unwrap_or_else(|| "super".to_owned()),
                wm_mod_explicit: self.stage_mod.is_some(),
                state_path: self.stage_state.clone(),
                shader_dir: self.stage_shader_dir.clone().or_else(|| {
                    std::env::var_os("GLYPH_STAGE_SHADER_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                }),
                config_path: self.stage_config.clone().or_else(|| {
                    std::env::var_os("GLYPH_STAGE_CONFIG")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                }),
                log_path: self.stage_log.clone(),
                dev_plugins: self.stage_dev_plugins || env_dev_plugins,
                plugin_dir: self.stage_plugin_dir.clone().or_else(|| {
                    std::env::var_os("GLYPH_STAGE_PLUGIN_DIR")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                }),
                ui_plugin: self.stage_ui_plugin.clone().or_else(|| {
                    std::env::var_os("GLYPH_STAGE_UI_PLUGIN")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                }),
                initial_perspective: self.stage_perspective,
            };
        }
        if self.wall {
            return CliCommand::Wall {
                emoji_sheet,
                pattern: self.wall_test_pattern,
                namespace: self.wall_ns.clone(),
                extra_namespaces: wall_extra_ns,
                frames: self.frames,
            };
        }
        if self.wall_test_pattern {
            return CliCommand::WallTestPattern {
                emoji_sheet,
                screenshot: self.screenshot.clone(),
                frames: self.frames.unwrap_or(1),
                zoom: self.zoom,
            };
        }
        if self.wall_chrome_pattern {
            return CliCommand::WallChromePattern {
                emoji_sheet,
                screenshot: self.screenshot.clone(),
                frames: self.frames.unwrap_or(1),
                zoom: self.zoom,
            };
        }
        if let Some(scene) = &self.wall_golden {
            return CliCommand::WallGolden {
                scene: scene.clone(),
                emoji_sheet,
                screenshot: self.screenshot.clone(),
                frames: self.frames.unwrap_or(2),
            };
        }
        if let Some(file) = &self.wall_replay {
            let (cols, rows) = self.wall_size.unwrap_or((80, 24));
            return CliCommand::WallReplay {
                file: file.clone(),
                cols,
                rows,
                emoji_sheet,
                screenshot: self.screenshot.clone(),
                frames: self.frames.unwrap_or(1),
                zoom: self.zoom,
            };
        }
        // With no scene, offscreen render, or pick/verb script named, open the wall.
        let has_glyph_scene = self.demo
            || self.agent_session.is_some()
            || self.load_repo.is_some()
            || self.render_file.is_some()
            || self.screenshot.is_some()
            || self.screenshot_frame.is_some()
            || !self.ops.is_empty()
            || self.copies != 1;
        if !has_glyph_scene {
            return CliCommand::Wall {
                emoji_sheet,
                pattern: false,
                namespace: self.wall_ns.clone(),
                extra_namespaces: wall_extra_ns,
                frames: self.frames,
            };
        }
        let choice = if self.demo {
            SceneChoice::Demo
        } else if let Some(session) = &self.agent_session {
            SceneChoice::AgentSession {
                session: session.clone(),
                agent: self.agent.clone(),
                emoji_sheet,
                layout_options: agent_scene::spatial_scene::CarrelLayoutOptions {
                    deck_window_limit: self.deck_window_limit,
                    deck_scroll_offset: self.deck_scroll_offset,
                    desk_revision_limit: self.desk_revision_limit,
                    desk_scroll_offset: 0,
                    max_file_stacks: self.max_file_stacks,
                    active_beat: None,
                },
                cached_session: std::sync::Arc::new(std::sync::RwLock::new(None)),
            }
        } else if let Some(dir) = &self.load_repo {
            SceneChoice::Repo {
                dir: dir.clone(),
                strategy: self.repo_engine,
                focus: self.focus_file.clone(),
                wrap_mode: self.wrap_mode,
                z_wrap_spacing: self.z_wrap_spacing,
                cluster_mode: self.cluster_mode,
                tab_width: self.resolved_tab_width(),
                layout_mode: self.layout_mode,
                emoji_sheet,
            }
        } else {
            SceneChoice::Text {
                file: self.render_file.clone().unwrap_or_else(default_text_file),
                copies: self.copies,
                emoji_sheet,
                cluster_mode: self.cluster_mode,
                tab_width: self.resolved_render_file_tab_width(),
                wrap_mode: self.wrap_mode,
                z_wrap_spacing: self.z_wrap_spacing,
            }
        };

        let greek_pure = !self.greek_smooth;
        let cull_opts = SceneCullOptions {
            cull: !self.no_cull,
            file_backgrounds: self.file_backgrounds,
            file_bg_color: self
                .file_bg_color
                .unwrap_or(glyph_config::settings().glyph_scene.file_bg_color),
            lod_min_px: self.show_glyphs_px,
            greeking: !self.no_greeking,
            greek_pure,
            greek_onset_px: self.text_detail_px,
            field_mode: self.field_mode,
            environment: self
                .environment
                .unwrap_or(glyph_config::settings().environment.mode),
            ground_y: self.ground_y,
        };

        let target = match &self.screenshot {
            Some(path) => RenderTarget::Offscreen {
                path: path.clone(),
                frames: self.frames.unwrap_or(1),
                zoom: self.zoom,
            },
            None => {
                let shot = self.screenshot_frame.zip(self.screenshot_out.clone());
                RenderTarget::Windowed {
                    no_ui: self.no_ui,
                    shot,
                    present_mode: self.present_mode,
                    frames: self.frames,
                }
            }
        };

        CliCommand::Render(RenderPlan {
            choice,
            cull_opts,
            ops: self.ops.clone(),
            target,
        })
    }
}
