//! Shared `clap` CLI definition for `glyph-appbox` and `glyph-appboxd`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::AppBoxConfig;
use crate::daemon::{run_daemon, send_daemon_request, DaemonRequest};
use crate::doctor::{collect_doctor_report, format_doctor_report};
use crate::image::{init_data_dir, inspect_images};
use crate::spikes::{run_spike1, run_spike3, run_spike4, AllSpikesReport};

/// Command-line interface for `glyph-appbox`.
#[derive(Debug, Parser)]
#[command(
    name = "glyph-appbox",
    about = "Stage Inverted-OS Virtualization.framework VM host daemon, CLI, and M0 spike harness"
)]
pub struct AppBoxCli {
    /// Path to TOML configuration file (defaults to ~/.config/glyph-appbox/config.toml).
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Stage group name (defaults to `default`).
    #[arg(long, global = true)]
    pub group: Option<String>,

    /// Emit machine-readable JSON where supported.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: AppBoxCommand,
}

/// Top-level `glyph-appbox` subcommands.
#[derive(Debug, Subcommand)]
pub enum AppBoxCommand {
    /// Run the single-instance host VM daemon (`glyph-appboxd`).
    Serve,
    /// Launch a GUI/CLI command inside the supervised Linux app-box VM.
    Run {
        /// Working directory inside the guest.
        #[arg(long)]
        cwd: Option<String>,
        /// Extra `KEY=VALUE` environment variables for the guest process.
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Command and arguments to execute inside the guest.
        #[arg(required = true, trailing_var_arg = true)]
        argv: Vec<String>,
    },
    /// List running processes tracked by `glyph-appboxd`.
    Ps,
    /// Capture a disk-welded RO-erofs golden snapshot before mounting the user overlay.
    SaveGolden,
    /// Stop the running Linux VM (or shut down the daemon with `--daemon`).
    Stop {
        /// Shut down `glyph-appboxd` itself after stopping the VM.
        #[arg(long)]
        daemon: bool,
    },
    /// Inspect or initialize local VM image storage under `~/.local/share/glyph-appbox/`.
    Image {
        #[command(subcommand)]
        action: ImageCommand,
    },
    /// Run Milestone 0 empirical Virtualization.framework spikes on Apple Silicon.
    Spike {
        /// Override local spike image directory (defaults to ~/.local/share/glyph-appbox/m0-spike).
        #[arg(long)]
        dir: Option<PathBuf>,
        #[command(subcommand)]
        which: SpikeCommand,
    },
    /// Inspect host Virtualization.framework capabilities, entitlements, Stage socket, and images.
    Doctor,
}

/// Subcommands under `glyph-appbox image`.
#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    /// Print local image inventory under `~/.local/share/glyph-appbox/`.
    Status,
    /// Create `~/.local/share/glyph-appbox/` directories and optional sparse overlay disk.
    Init {
        /// Optional sparse `user-overlay.img` size in MiB.
        #[arg(long)]
        overlay_mib: Option<u64>,
    },
}

/// Subcommands under `glyph-appbox spike`.
#[derive(Debug, Subcommand)]
pub enum SpikeCommand {
    /// Run M0 Spikes 1, 3, and 4 sequentially.
    All,
    /// Spike 1: Driverless VZGuestMemoryMapping + udmabuf + compact_memory + save/restore.
    Spike1,
    /// Spike 3: Disk-welded RO erofs golden snapshot + post-restore MountOverlay safety.
    Spike3,
    /// Spike 4: Cold boot, warm restore, and real remote v2 TileBatch throughput over vsock.
    Spike4,
}

/// Execute a parsed [`AppBoxCli`] invocation.
pub fn dispatch(cli: AppBoxCli) -> ExitCode {
    let mut cfg = match AppBoxConfig::load_or_default(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    if let Some(group) = cli.group {
        cfg.stage_group = group;
    }

    match run_command(cfg, cli.command, cli.json) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_command(cfg: AppBoxConfig, cmd: AppBoxCommand, as_json: bool) -> Result<(), String> {
    match cmd {
        AppBoxCommand::Serve => run_daemon(cfg),
        AppBoxCommand::Run { cwd, envs, argv } => {
            let mut env_pairs = Vec::with_capacity(envs.len());
            for raw in envs {
                let (k, v) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --env `{raw}` (expected KEY=VALUE)"))?;
                env_pairs.push((k.to_owned(), v.to_owned()));
            }
            let resp = send_daemon_request(
                &cfg.stage_group,
                &DaemonRequest::Run {
                    argv,
                    cwd,
                    env: env_pairs,
                },
            )?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::Ps => {
            let resp = send_daemon_request(&cfg.stage_group, &DaemonRequest::Ps)?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::SaveGolden => {
            let resp = send_daemon_request(&cfg.stage_group, &DaemonRequest::SaveGolden)?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::Stop { daemon } => {
            let req = if daemon {
                DaemonRequest::Shutdown
            } else {
                DaemonRequest::StopVm
            };
            let resp = send_daemon_request(&cfg.stage_group, &req)?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::Image { action } => {
            let inv = match action {
                ImageCommand::Status => inspect_images(&cfg)?,
                ImageCommand::Init { overlay_mib } => init_data_dir(&cfg, overlay_mib)?,
            };
            let out = serde_json::to_string_pretty(&inv)
                .map_err(|e| format!("failed formatting image inventory: {e}"))?;
            println!("{out}");
            Ok(())
        }
        AppBoxCommand::Spike { dir, which } => {
            let spike_dir = match dir {
                Some(d) => d,
                None => cfg.resolved_spike_dir()?,
            };
            match which {
                SpikeCommand::Spike1 => {
                    let rep = run_spike1(&spike_dir)?;
                    let out = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("format spike1 report: {e}"))?;
                    println!("{out}");
                    if rep.pass {
                        Ok(())
                    } else {
                        Err("M0 Spike 1 failed".to_owned())
                    }
                }
                SpikeCommand::Spike3 => {
                    let rep = run_spike3(&spike_dir)?;
                    let out = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("format spike3 report: {e}"))?;
                    println!("{out}");
                    if rep.pass {
                        Ok(())
                    } else {
                        Err("M0 Spike 3 failed".to_owned())
                    }
                }
                SpikeCommand::Spike4 => {
                    let rep = run_spike4(&spike_dir)?;
                    let out = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("format spike4 report: {e}"))?;
                    println!("{out}");
                    if rep.pass {
                        Ok(())
                    } else {
                        Err("M0 Spike 4 failed".to_owned())
                    }
                }
                SpikeCommand::All => {
                    let s1 = run_spike1(&spike_dir)?;
                    let s3 = run_spike3(&spike_dir)?;
                    let s4 = run_spike4(&spike_dir)?;
                    let all_pass = s1.pass && s3.pass && s4.pass;
                    let rep = AllSpikesReport {
                        spike1: s1,
                        spike3: s3,
                        spike4: s4,
                    };
                    let out = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("format all-spikes report: {e}"))?;
                    println!("{out}");
                    if all_pass {
                        Ok(())
                    } else {
                        Err("one or more M0 spikes failed".to_owned())
                    }
                }
            }
        }
        AppBoxCommand::Doctor => {
            let report = collect_doctor_report(&cfg)?;
            if as_json {
                let out = serde_json::to_string_pretty(&report)
                    .map_err(|e| format!("format doctor report: {e}"))?;
                println!("{out}");
            } else {
                print!("{}", format_doctor_report(&report));
            }
            Ok(())
        }
    }
}

fn print_daemon_resp(resp: &crate::daemon::DaemonResponse, as_json: bool) -> Result<(), String> {
    if !resp.ok {
        return Err(resp
            .error
            .clone()
            .unwrap_or_else(|| "daemon request failed".to_owned()));
    }
    if as_json {
        let out = serde_json::to_string_pretty(resp)
            .map_err(|e| format!("format daemon response: {e}"))?;
        println!("{out}");
    } else if let Some(ref val) = resp.result {
        let out =
            serde_json::to_string_pretty(val).map_err(|e| format!("format daemon result: {e}"))?;
        println!("{out}");
    }
    Ok(())
}
