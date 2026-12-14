//! glyph3d-native — the glyph3d renderer: source text, whole repositories of
//! it, laid out in 3D and drawn on the GPU with analytic (Slug) glyph
//! coverage.
//!
//! Run modes (`--help` has every flag; `cargo glyph run` builds first):
//!   (no arguments) / `--wall`
//!                    the wall (`wall/`): the infinite canvas of live
//!                    terminals in `g3d-termd` (default namespace `rs-wall`).
//!   `--launcher`     the terminal launcher (`launcher/`): pick the wall or a
//!                    scene and its options, Enter starts the renderer on them.
//!   `--load-repo DIR`  a repository as a field of files (HyperLayout;
//!                    `--field-mode derived`, the one field mode since
//!                    2026-10-31).
//!   `--render-file P`  one text file; `--agent-session P` an agent transcript;
//!                    `--demo` the quad-field stress demo.
//!   `--screenshot PATH [--frames N]`
//!                    offscreen: render, write a PNG, exit. Deterministic (a
//!                    fixed virtual clock), which is what the golden views
//!                    rest on.
//!   check instruments  `--fixture-*`, `--hyper-oracle-check`, `--gpu-key`,
//!                    ...: run by the `cargo glyph` gates.
//!
//! This file is the CLI SHELL (clap parsing, run-mode dispatch, help); the
//! renderer lives in the library — `src/lib.rs`.

use clap::CommandFactory;
use glyph3d_native::cli::{parse_cli_from, Cli, CliCommand, FixtureTask};
#[cfg(feature = "wgpu")]
use glyph3d_native::cli::{GpuInfoMode, RenderTarget};
#[cfg(feature = "windowed")]
use glyph3d_native::launch_config;
#[cfg(feature = "launcher")]
use glyph3d_native::launcher;
#[cfg(feature = "windowed")]
use glyph3d_native::wall;
#[cfg(feature = "windowed")]
use glyph3d_native::windowed;
#[cfg(all(feature = "windowed", target_os = "macos"))]
use glyph3d_native::{set_macos_process_name, WALL_MACOS_APP_NAME};
#[cfg(feature = "wgpu")]
use glyph_engine::{offscreen, Prefetch, SceneChoice};
#[cfg(feature = "wgpu")]
use glyph_gpu::gpu;
use glyph_layout::{fixture, hyper_oracle};
#[cfg(feature = "wgpu")]
use glyph_text::atlas;

/// The log filter when neither `GLYPH_TRACE` nor `RUST_LOG` is set: this binary's info
/// lines, wgpu's (hardware initialization diagnostics across machines) and naga's
/// warnings. A record's target is its crate's module path, so every crate the t40
/// refactor (2026-12-05) lifted out of `glyph3d-native` is named here, or its info lines,
/// on by default while they were `glyph3d_native::*`, would be dropped:
/// - `glyph_text` (A2): the atlas and emoji sheet lines (`atlas:`, `emoji sheet:`);
/// - `glyph_config` (A3) and `glyph_gpu` (A4): config, and the adapter and profile lines;
/// - `glyph_scene_data` (F2), `glyph_layout` (F3): records, `HyperLayout` and repo walks;
/// - `glyph_library` (F4), `agent_scene` (F5), `glyph_engine` (F6): the library, the
///   Agent Carrel, and the scene, repo loads (`focus:`) and offscreen driver;
/// - `wall_render` (C2), `wall_agents` (B2), `wall_ui` (E2), `wall_app` (G1): the wall.
///
/// Crates that never lived in `glyph3d-native` (`term_session` and the like) keep the
/// default they always had: not named, so off.
const DEFAULT_LOG_FILTER: &str = "glyph3d_native=info,\
glyph_text=info,glyph_config=info,glyph_gpu=info,\
glyph_scene_data=info,glyph_layout=info,glyph_library=info,agent_scene=info,glyph_engine=info,\
glyph_wm=info,glyph_port=info,glyph_ui=info,glyph_compose=info,glyph_host=info,glyph_wayland=info,\
wall_render=info,wall_agents=info,wall_ui=info,wall_app=info,\
wgpu=info,naga=warn";

fn init_default_logging() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_env("GLYPH_TRACE")
        .or_else(|_| tracing_subscriber::EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(std::io::stderr)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .try_init();
}

/// Parse the CLI and dispatch one run mode: a render (windowed or offscreen),
/// a repo scan, or one of the exit-driver instruments (fixture, GPU info).
fn main() {
    wall_render::startup::init_process_start();

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            Some(*s)
        } else {
            info.payload().downcast_ref::<String>().map(|s| s.as_str())
        };
        if let Some(msg) = payload {
            if msg.contains("Broken pipe") || msg.contains("os error 32") {
                std::process::exit(0);
            }
        }
        default_hook(info);
    }));

    // The launcher before the config merge: it loads the file itself and
    // shows a bad one on its status line instead of exiting on it.
    let matches = Cli::command().get_matches();
    #[cfg(feature = "launcher")]
    if launcher::wanted(&matches) {
        init_default_logging();
        std::process::exit(launcher::run(
            matches
                .get_one::<std::path::PathBuf>("launch_config")
                .cloned(),
        ));
    }
    #[cfg(not(feature = "launcher"))]
    if matches.get_flag("launcher") {
        eprintln!("error: --launcher: this build has no launcher (the `launcher` feature is off)");
        std::process::exit(1);
    }
    let cli = parse_cli_from(matches).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });

    let action = cli.action();
    #[cfg(feature = "windowed")]
    let is_stage = matches!(action, CliCommand::Stage { .. });
    #[cfg(not(feature = "windowed"))]
    let is_stage = false;
    if !is_stage {
        init_default_logging();
    }

    match action {
        CliCommand::GenerateCompletion { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "glyph3d-native", &mut std::io::stdout());
        }
        #[cfg(not(feature = "wgpu"))]
        CliCommand::GpuInfo(_)
        | CliCommand::Render(_)
        | CliCommand::Stage { .. }
        | CliCommand::Wall { .. }
        | CliCommand::WallTestPattern { .. }
        | CliCommand::WallChromePattern { .. }
        | CliCommand::WallGolden { .. }
        | CliCommand::WallReplay { .. } => {
            eprintln!("error: this build has no renderer (the `wgpu` feature is off); it lays out and checks, it does not draw");
            std::process::exit(1);
        }
        #[cfg(feature = "wgpu")]
        CliCommand::GpuInfo(mode) => {
            let ctx = pollster::block_on(gpu::init(None));
            match mode {
                GpuInfoMode::Key => println!("{}", ctx.profile.key()),
                GpuInfoMode::Profile => print!("{}", ctx.profile.render_text()),
            }
        }
        CliCommand::Fixture(task) => match task {
            FixtureTask::Reference(paths) => fixture::run_fixture_reference(&paths),
            FixtureTask::Trie(paths) => fixture::run_fixture_trie(&paths),
            FixtureTask::Fold(paths) => fixture::run_fixture_fold(&paths),
            FixtureTask::HyperOracle(paths, mode, tab_width) => {
                hyper_oracle::run_hyper_oracle_check(&paths, mode, tab_width)
            }
        },
        CliCommand::RepoScanOnly {
            dir,
            params,
            strategy,
        } => {
            let load = glyph_engine::repo::load_repo(&dir, &params, strategy);
            load.print_stats();
        }
        #[cfg(feature = "windowed")]
        CliCommand::Stage {
            namespace,
            repo_dir,
            control_socket,
            surface_socket,
            wayland_display,
            launch_apps,
            wm_mod,
            wm_mod_explicit,
            state_path,
            shader_dir,
            config_path,
            log_path,
            dev_plugins,
            plugin_dir,
            ui_plugin,
            initial_perspective,
        } => {
            let log_session = glyph_host::logging::init_stage_logging(
                &namespace,
                log_path.as_deref(),
                DEFAULT_LOG_FILTER,
            );
            let wm_mod = glyph_host::StageModKey::parse(&wm_mod).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let opts = glyph_host::StageOptions {
                termd_ns: namespace,
                repo_dir,
                control_socket,
                surface_socket,
                wayland_display,
                launch_apps,
                wm_mod,
                wm_mod_explicit,
                state_path,
                shader_dir,
                config_path,
                log_path: log_session.log_path,
                dev_plugins,
                plugin_dir,
                ui_plugin,
                initial_perspective,
                ..Default::default()
            };
            if let Err(e) = glyph_host::run_stage(opts) {
                eprintln!("error: --stage: {e}");
                std::process::exit(1);
            }
        }
        #[cfg(all(feature = "wgpu", not(feature = "windowed")))]
        CliCommand::Stage { .. } => {
            eprintln!("error: --stage needs a window, and this build has none (the `windowed` feature is off)");
            std::process::exit(1);
        }
        #[cfg(feature = "windowed")]
        CliCommand::Wall {
            emoji_sheet,
            pattern,
            namespace,
            extra_namespaces,
            frames,
        } => {
            #[cfg(target_os = "macos")]
            set_macos_process_name(WALL_MACOS_APP_NAME);
            let ctx = {
                let _s = wall_render::startup::span("gpu_adapter_device");
                pollster::block_on(gpu::init(None))
            };
            // The test pattern needs no daemon: one fixed screen.
            let namespace = (!pattern).then_some(namespace);
            let reload_source = cli.wall_reload_source.clone();
            let agent_launch_override = cli.launch_config.clone();
            let reload_config: Option<wall_app::app::ConfigReloader> =
                reload_source.map(|(user_path, launch_path, require_launch)| {
                    Box::new(move || {
                        launch_config::reload_wall_runtime_config(
                            user_path.as_deref(),
                            launch_path.as_deref(),
                            require_launch,
                        )
                    }) as wall_app::app::ConfigReloader
                });
            wall_app::app::run(
                ctx,
                wall_app::app::WallOptions {
                    emoji_sheet,
                    namespace,
                    extra_namespaces,
                    exit_after: frames.map(u64::from),
                    initial_config: cli.wall_runtime.clone(),
                    cli_overrides: cli.wall_cli_overrides,
                    watch_config_paths: cli.wall_watch_paths.clone(),
                    reload_config,
                    agent_options: Box::new(move || {
                        let loaded = launch_config::load_layered_or_default(
                            agent_launch_override.as_deref(),
                        );
                        wall::agents::options_from_launch_config(&loaded.launch)
                    }),
                },
            );
        }
        #[cfg(all(feature = "wgpu", not(feature = "windowed")))]
        CliCommand::Wall { .. } => {
            eprintln!("error: the wall needs a window, and this build has none (the `windowed` feature is off); render a glyph scene offscreen with --screenshot PATH");
            std::process::exit(1);
        }
        #[cfg(feature = "wgpu")]
        CliCommand::WallTestPattern {
            emoji_sheet,
            screenshot,
            frames,
            zoom,
        } => {
            let Some(path) = screenshot else {
                eprintln!("error: --wall-test-pattern requires --screenshot PATH");
                std::process::exit(1);
            };
            let ctx = pollster::block_on(gpu::init(None));
            wall_render::render_test_pattern_offscreen(&ctx, &emoji_sheet, &path, frames, zoom);
        }
        #[cfg(feature = "wgpu")]
        CliCommand::WallChromePattern {
            emoji_sheet,
            screenshot,
            frames,
            zoom,
        } => {
            let Some(path) = screenshot else {
                eprintln!("error: --wall-chrome-pattern requires --screenshot PATH");
                std::process::exit(1);
            };
            let ctx = pollster::block_on(gpu::init(None));
            wall_render::render_chrome_pattern_offscreen(&ctx, &emoji_sheet, &path, frames, zoom);
        }
        #[cfg(feature = "wgpu")]
        CliCommand::WallGolden {
            scene,
            emoji_sheet,
            screenshot,
            frames,
        } => {
            let Some(path) = screenshot else {
                eprintln!("error: --wall-golden requires --screenshot PATH");
                std::process::exit(1);
            };
            let scene = wall_render::WallGoldenScene::parse(&scene).unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
            let ctx = pollster::block_on(gpu::init(None));
            wall_render::render_wall_golden_offscreen(&ctx, scene, &emoji_sheet, &path, frames);
        }
        #[cfg(feature = "wgpu")]
        CliCommand::WallReplay {
            file,
            cols,
            rows,
            emoji_sheet,
            screenshot,
            frames,
            zoom,
        } => {
            let Some(path) = screenshot else {
                eprintln!("error: --wall-replay requires --screenshot PATH");
                std::process::exit(1);
            };
            let bytes = std::fs::read(&file).unwrap_or_else(|e| {
                eprintln!("error: --wall-replay '{}': {e}", file.display());
                std::process::exit(1);
            });
            let ctx = pollster::block_on(gpu::init(None));
            wall_render::render_replay_offscreen(
                &ctx,
                &bytes,
                cols,
                rows,
                &emoji_sheet,
                &path,
                frames,
                zoom,
            );
        }
        #[cfg(feature = "wgpu")]
        CliCommand::Render(plan) => {
            let prefetched_walk = if let SceneChoice::Repo {
                dir,
                strategy,
                wrap_mode,
                z_wrap_spacing,
                cluster_mode,
                tab_width,
                layout_mode,
                ..
            } = &plan.choice
            {
                let dir = dir.clone();
                let strategy = *strategy;
                // The SAME recipe the scene's load builds (lib.rs): the
                // prefetched Pass 1 is that load's Pass 1.
                let params = glyph_layout::repo::RepoParams {
                    wrap_mode: *wrap_mode,
                    z_wrap_spacing: *z_wrap_spacing,
                    cluster_mode: *cluster_mode,
                    tab_width: *tab_width,
                    layout_mode: *layout_mode,
                    field_mode: plan.cull_opts.field_mode,
                    ..Default::default()
                };
                Some(std::thread::spawn(move || {
                    glyph_layout::repo::prefetch_repo(&dir, params, strategy)
                }))
            } else {
                None
            };

            let ctx = pollster::block_on(gpu::init(None));
            let prefetch = Prefetch::default();
            *prefetch.walk.lock().unwrap_or_else(|e| e.into_inner()) = prefetched_walk;

            let emoji_sheet_path = match &plan.choice {
                SceneChoice::Repo { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                SceneChoice::Text { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                SceneChoice::AgentSession { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                _ => None,
            };
            if let Some(emoji_sheet) = emoji_sheet_path {
                let atlas_handle = std::thread::spawn(move || {
                    let t = std::time::Instant::now();
                    let a = atlas::Atlas::load(&emoji_sheet);
                    log::info!("prefetched atlas loaded in {:?}", t.elapsed());
                    a
                });
                *prefetch.atlas.lock().unwrap_or_else(|e| e.into_inner()) = Some(atlas_handle);
            }

            match plan.target {
                RenderTarget::Offscreen { path, frames, zoom } => {
                    offscreen::run_with_prefetch(
                        &ctx,
                        &prefetch,
                        &plan.choice,
                        &path,
                        frames,
                        zoom,
                        plan.cull_opts,
                        &plan.ops,
                    );
                }
                #[cfg(feature = "windowed")]
                RenderTarget::Windowed {
                    no_ui,
                    shot,
                    present_mode,
                    frames,
                } => {
                    windowed::run_with_prefetch(
                        ctx,
                        prefetch,
                        plan.choice,
                        plan.cull_opts,
                        &plan.ops,
                        !no_ui,
                        shot,
                        present_mode.into(),
                        None,
                        frames,
                    );
                }
                #[cfg(not(feature = "windowed"))]
                RenderTarget::Windowed { .. } => {
                    eprintln!("error: this build has no window (the `windowed` feature is off); render offscreen with --screenshot PATH");
                    std::process::exit(1);
                }
            }
        }
    }
}
