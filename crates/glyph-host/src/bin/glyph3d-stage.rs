//! `glyph3d-stage`: the Stage window host. Flags and environment in, [`run_stage`] out.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use glyph_host::{init_stage_logging, run_stage, StageModKey, StageOptions};

/// Open Stage: terminals, 3D repos, Wayland apps and pixel streams as windows in a 3D strip.
#[derive(Parser)]
#[command(name = "glyph3d-stage", version)]
struct Args {
    /// `g3d-termd` namespace for Stage's terminals
    #[arg(long, value_name = "NAME", default_value = "default")]
    stage_ns: String,
    /// Repository directory to open as a live 3D Repo window
    #[arg(long, value_name = "DIR")]
    stage_repo: Option<PathBuf>,
    /// Unix socket path for the ControlPort JSON server (`stagectl`; defaults to per-group socket, `none` disables)
    #[arg(long, value_name = "PATH")]
    stage_socket: Option<PathBuf>,
    /// Unix socket path for the out-of-process SurfacePort (`FrameRing`) server
    #[arg(long, value_name = "PATH")]
    stage_surface_socket: Option<PathBuf>,
    /// Nested Linux Wayland display socket name (`none` disables)
    #[arg(long, value_name = "NAME")]
    stage_wayland: Option<String>,
    /// Wayland app command to launch at start (repeatable)
    #[arg(long, value_name = "CMD")]
    stage_app: Vec<String>,
    /// Primary WM modifier key: `super` (default) or `ctrl-alt` (KDE-safe)
    #[arg(long, value_name = "MOD", value_parser = StageModKey::parse)]
    stage_mod: Option<StageModKey>,
    /// JSON file that saves and restores workspaces and terminal bindings
    #[arg(long, value_name = "PATH")]
    stage_state: Option<PathBuf>,
    /// Directory of live-reloaded Stage WGSL shaders (`GLYPH_STAGE_SHADER_DIR`)
    #[arg(long, value_name = "DIR")]
    stage_shader_dir: Option<PathBuf>,
    /// JSON live-configuration file to watch (`GLYPH_STAGE_CONFIG`)
    #[arg(long, value_name = "PATH")]
    stage_config: Option<PathBuf>,
    /// Isolate config and kept live programs under `<config_dir>/instances/<ns>/` (seeds `stage.json` once from base config if absent)
    #[arg(long)]
    stage_isolated: bool,
    /// Directory for kept live resident programs and `state.json` (`GLYPH_STAGE_LIVE_DIR`)
    #[arg(long, value_name = "DIR")]
    stage_live_dir: Option<PathBuf>,
    /// Session log path, or `none` (`GLYPH_STAGE_LOG`)
    #[arg(long, value_name = "PATH")]
    stage_log: Option<PathBuf>,
    /// Enable dev-only `cdylib` UI hot-reload
    #[arg(long)]
    stage_dev_plugins: bool,
    /// Allowlisted directory for dev `cdylib` plugins
    #[arg(long, value_name = "DIR")]
    stage_plugin_dir: Option<PathBuf>,
    /// Initial, watched UI chrome `cdylib`
    #[arg(long, value_name = "PATH")]
    stage_ui_plugin: Option<PathBuf>,
    /// Start in the 3D perspective camera instead of the orthographic one
    #[arg(long)]
    stage_perspective: bool,
    /// Take synthetic pointer, key and text input over the control socket (`stagectl input`; for UI tests on a private Stage)
    #[arg(long)]
    stage_allow_input_injection: bool,
}

impl Args {
    /// The options these flags mean, with `env` filling the flags left out.
    fn into_options(self, env: impl Fn(&str) -> Option<String>) -> StageOptions {
        let env = |key: &str| env(key).filter(|v| !v.is_empty());
        let path = |flag: Option<PathBuf>, key: &str| flag.or_else(|| env(key).map(PathBuf::from));
        StageOptions {
            termd_ns: self.stage_ns,
            repo_dir: self.stage_repo,
            control_socket: self.stage_socket,
            surface_socket: self.stage_surface_socket,
            wayland_display: self.stage_wayland,
            launch_apps: self.stage_app,
            wm_mod: self.stage_mod.unwrap_or(StageModKey::Super),
            wm_mod_explicit: self.stage_mod.is_some(),
            state_path: self.stage_state,
            shader_dir: path(self.stage_shader_dir, "GLYPH_STAGE_SHADER_DIR"),
            config_path: path(self.stage_config, "GLYPH_STAGE_CONFIG"),
            isolated: self.stage_isolated,
            live_dir: path(self.stage_live_dir, "GLYPH_STAGE_LIVE_DIR"),
            log_path: self.stage_log,
            dev_plugins: self.stage_dev_plugins,
            plugin_dir: self.stage_plugin_dir,
            ui_plugin: self.stage_ui_plugin,
            initial_perspective: self.stage_perspective,
            allow_input_injection: self.stage_allow_input_injection,
            ..StageOptions::default()
        }
    }
}

/// Strip macOS LaunchServices process serial number flags (`-psn_*`) injected when launched
/// from Finder, Spotlight, or `open -a`, preserving `argv[0]` and every other argument.
fn filter_launch_args<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut out = Vec::new();
    if let Some(program) = iter.next() {
        out.push(program);
    }
    for arg in iter {
        if arg.to_str().is_some_and(|s| s.starts_with("-psn_")) {
            continue;
        }
        out.push(arg);
    }
    out
}

fn main() -> ExitCode {
    let args = filter_launch_args(std::env::args_os());
    let mut opts = Args::parse_from(args).into_options(|key| std::env::var(key).ok());
    opts.log_path = init_stage_logging(&opts.termd_ns, opts.log_path.as_deref()).log_path;
    match run_stage(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Also in the log: `g3d-stage` starts Stage detached, with no stderr to read.
            tracing::error!("Stage failed: {e}");
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str], env: &[(&str, &str)]) -> StageOptions {
        let args = filter_launch_args(std::iter::once("glyph3d-stage").chain(args.iter().copied()));
        Args::try_parse_from(args).unwrap().into_options(|key| {
            env.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    #[test]
    fn no_flags_means_the_default_options() {
        let want = format!("{:?}", StageOptions::default());
        assert_eq!(format!("{:?}", options(&[], &[])), want);
    }

    #[test]
    fn a_flag_beats_the_environment_and_an_empty_variable_is_unset() {
        let env = [
            ("GLYPH_STAGE_CONFIG", "/env.json"),
            ("GLYPH_STAGE_SHADER_DIR", ""),
        ];
        let o = options(&[], &env);
        assert_eq!(o.config_path, Some("/env.json".into()));
        assert_eq!(o.shader_dir, None);
        let o = options(&["--stage-config", "/flag.json"], &env);
        assert_eq!(o.config_path, Some("/flag.json".into()));
    }

    /// Code loading is opt-in by flag only: apps Stage launches inherit its environment.
    #[test]
    fn the_environment_cannot_enable_dev_plugins() {
        let env = [
            ("GLYPH_STAGE_DEV_PLUGINS", "1"),
            ("GLYPH_STAGE_PLUGIN_DIR", "/plugins"),
            ("GLYPH_STAGE_UI_PLUGIN", "/plugins/ui.so"),
        ];
        let o = options(&[], &env);
        assert!(!o.dev_plugins);
        assert_eq!(o.plugin_dir, None);
        assert_eq!(o.ui_plugin, None);
        let o = options(
            &["--stage-dev-plugins", "--stage-ui-plugin", "/flag/ui.so"],
            &env,
        );
        assert!(o.dev_plugins);
        assert_eq!(o.ui_plugin, Some("/flag/ui.so".into()));
    }

    /// Synthetic input is opt-in by flag only: apps Stage launches inherit its environment.
    #[test]
    fn the_environment_cannot_enable_input_injection() {
        let env = [
            ("GLYPH_STAGE_ALLOW_INPUT_INJECTION", "1"),
            ("STAGE_ALLOW_INPUT_INJECTION", "1"),
        ];
        assert!(!options(&[], &env).allow_input_injection);
        assert!(!options(&[], &[]).allow_input_injection);
        assert!(options(&["--stage-allow-input-injection"], &[]).allow_input_injection);
    }

    #[test]
    fn a_typed_modifier_is_explicit_even_when_it_is_the_default() {
        assert!(!options(&[], &[]).wm_mod_explicit);
        assert!(options(&["--stage-mod", "super"], &[]).wm_mod_explicit);
        let o = options(&["--stage-mod", "ctrl-alt"], &[]);
        assert_eq!(o.wm_mod, StageModKey::CtrlAlt);
        assert!(Args::try_parse_from(["glyph3d-stage", "--stage-mod", "hyper"]).is_err());
    }

    #[test]
    fn isolated_and_live_dir_flags_respect_env_precedence() {
        let env = [("GLYPH_STAGE_LIVE_DIR", "/env/live")];
        let o = options(&[], &env);
        assert!(!o.isolated);
        assert_eq!(o.live_dir, Some("/env/live".into()));

        let o = options(
            &[
                "--stage-ns",
                "live-play",
                "--stage-isolated",
                "--stage-live-dir",
                "/flag/live",
            ],
            &env,
        );
        assert_eq!(o.termd_ns, "live-play");
        assert!(o.isolated);
        assert_eq!(o.live_dir, Some("/flag/live".into()));
    }

    #[test]
    fn macos_launch_services_psn_args_are_ignored() {
        let bare = options(&["-psn_0_123456"], &[]);
        assert_eq!(
            format!("{bare:?}"),
            format!("{:?}", StageOptions::default())
        );

        let combined = options(
            &[
                "-psn_0_123456",
                "--stage-ns",
                "work",
                "--stage-perspective",
                "--stage-mod",
                "ctrl-alt",
                "-psn_0_999999",
            ],
            &[],
        );
        assert_eq!(combined.termd_ns, "work");
        assert!(combined.initial_perspective);
        assert_eq!(combined.wm_mod, StageModKey::CtrlAlt);
        assert!(combined.wm_mod_explicit);

        // Unrelated invalid short flags (including bare `-psn`) still fail clap parsing.
        assert!(Args::try_parse_from(filter_launch_args(["glyph3d-stage", "-psn"])).is_err());
    }

    fn render_stage_cli_table() -> String {
        use std::fmt::Write as _;

        use clap::{ArgAction, CommandFactory};
        use glyph_host::escape_md_cell;

        let cmd = Args::command();
        let mut out = String::new();
        out.push_str("| Flag | Value | Default | Description |\n");
        out.push_str("|---|---|---|---|\n");
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if id == "help" || id == "version" {
                continue;
            }
            let Some(long) = arg.get_long() else {
                continue;
            };
            let flag = format!("`--{long}`");
            let takes_values = arg.get_action().takes_values();
            let value = if takes_values {
                let name = arg
                    .get_value_names()
                    .and_then(|names| names.first())
                    .map_or("VALUE", |s| s.as_str());
                if matches!(arg.get_action(), ArgAction::Append) {
                    format!("`{}` (repeatable)", escape_md_cell(name))
                } else {
                    format!("`{}`", escape_md_cell(name))
                }
            } else {
                "—".to_owned()
            };
            let default = if !takes_values {
                "`false`".to_owned()
            } else {
                let defs: Vec<String> = arg
                    .get_default_values()
                    .iter()
                    .map(|v| format!("`{}`", escape_md_cell(&v.to_string_lossy())))
                    .collect();
                if defs.is_empty() {
                    "—".to_owned()
                } else {
                    defs.join(", ")
                }
            };
            let desc = arg
                .get_help()
                .map(|h| escape_md_cell(&h.to_string()))
                .unwrap_or_default();
            let _ = writeln!(out, "| {flag} | {value} | {default} | {desc} |");
        }
        out
    }

    #[test]
    fn stage_guide_cli_block_stays_in_sync() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("docs")
            .join("stage-guide.md");
        glyph_host::sync_guide_block(&path, "stage-cli", &render_stage_cli_table())
            .expect("docs/stage-guide.md stage-cli block drifted");
    }
}
