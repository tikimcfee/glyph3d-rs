//! glyph3d-native — the glyph3d renderer: source text, whole repositories of
//! it, laid out in 3D and drawn on the GPU with analytic (Slug) glyph
//! coverage.
//!
//! Run modes (`--help` has every flag; `cargo glyph run` builds first):
//!   (no arguments)   prints `--help` and exits 2: name a scene.
//!   `--launcher`     the terminal launcher (`launcher/`): pick a scene and
//!                    its options, Enter starts the renderer on them.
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
#[cfg(feature = "launcher")]
use glyph3d_native::launcher;
#[cfg(feature = "windowed")]
use glyph3d_native::windowed;
#[cfg(feature = "wgpu")]
use glyph_engine::{offscreen, EngineAtlas, Prefetch, SceneChoice};
#[cfg(feature = "wgpu")]
use glyph_gpu::gpu;
use glyph_layout::{fixture, hyper_oracle};

/// The log filter when neither `GLYPH_TRACE` nor `RUST_LOG` is set: this binary's info
/// lines, wgpu's (hardware initialization diagnostics across machines) and naga's
/// warnings. A record's target is its crate's module path, so every crate the t40
/// refactor (2026-12-05) lifted out of `glyph3d-native` is named here, or its info lines,
/// on by default while they were `glyph3d_native::*`, would be dropped:
/// - `glyph_text` (A2): the atlas and emoji sheet lines (`atlas:`, `emoji sheet:`);
/// - `glyph_config` (A3) and `glyph_gpu` (A4): config, and the adapter and profile lines;
/// - `glyph_scene_data` (F2), `glyph_layout` (F3): records, `HyperLayout` and repo walks;
/// - `glyph_library` (F4), `agent_scene` (F5), `glyph_engine` (F6): the library, the
///   Agent Carrel, and the scene, repo loads (`focus:`) and offscreen driver.
///
/// Crates that never lived in `glyph3d-native` (`term_session` and the like) keep the
/// default they always had: not named, so off.
const DEFAULT_LOG_FILTER: &str = "glyph3d_native=info,\
glyph_text=info,glyph_config=info,glyph_gpu=info,\
glyph_scene_data=info,glyph_layout=info,glyph_library=info,agent_scene=info,glyph_engine=info,\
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
    init_default_logging();

    match action {
        CliCommand::Usage => {
            // Nothing to show was named: say how to name it, and fail so a
            // script that forgot its scene does not pass.
            let _ = Cli::command().print_help();
            std::process::exit(2);
        }
        CliCommand::GenerateCompletion { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "glyph3d-native", &mut std::io::stdout());
        }
        #[cfg(not(feature = "wgpu"))]
        CliCommand::GpuInfo(_) | CliCommand::Render(_) => {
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
        #[cfg(feature = "wgpu")]
        CliCommand::Render(plan) => {
            let prefetched_walk = if let SceneChoice::Repo {
                dir,
                wrap_mode,
                z_wrap_spacing,
                cluster_mode,
                tab_width,
                layout_mode,
                ..
            } = &plan.choice
            {
                let dir = dir.clone();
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
                    glyph_engine::repo::walk_only_prefetched(&dir, params)
                }))
            } else {
                None
            };

            // Overlap host-side font + sparse-emoji atlas warm-up with Vulkan/wgpu init
            // (`gpu::init` takes ~90 ms; starting both before blocking hides atlas I/O).
            let emoji_sheet_path = match &plan.choice {
                SceneChoice::Repo { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                SceneChoice::Text { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                SceneChoice::AgentSession { emoji_sheet, .. } => Some(emoji_sheet.clone()),
                _ => None,
            };
            let prefetched_atlas = emoji_sheet_path.map(|emoji_sheet| {
                std::thread::spawn(move || {
                    let t = std::time::Instant::now();
                    let a = EngineAtlas::open_with_emoji_or_fallback(&emoji_sheet);
                    log::info!(
                        "prefetched FontAtlas + sparse emoji loaded in {:?}",
                        t.elapsed()
                    );
                    a
                })
            });

            let ctx = pollster::block_on(gpu::init(None));
            let prefetch = Prefetch::default();
            *prefetch.walk.lock().unwrap_or_else(|e| e.into_inner()) = prefetched_walk;
            *prefetch.atlas.lock().unwrap_or_else(|e| e.into_inner()) = prefetched_atlas;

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
