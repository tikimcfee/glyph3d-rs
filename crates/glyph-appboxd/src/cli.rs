//! Single `clap` CLI definition for `glyph-appbox` (on-demand zero-idle VM host daemon,
//! guest app runner, image manager, diagnostics, and M0 spikes).

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};

use crate::config::AppBoxConfig;
use crate::daemon::{
    install_signal_handlers, run_daemon_with_options, send_daemon_request, try_send_daemon_request,
    DaemonClientError, DaemonRequest, DaemonResponse, ServeOptions,
};
use crate::doctor::{collect_doctor_report, format_doctor_report};
use crate::image::{init_data_dir, inspect_images};
use crate::spikes::{run_spike1, run_spike3, run_spike4, AllSpikesReport};

const AUTOSTART_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDLE_GRACE_SECS: u64 = 5;
const DEFAULT_STARTUP_GRACE_SECS: u64 = 15;

/// Command-line interface for `glyph-appbox`.
#[derive(Debug, Parser)]
#[command(
    name = "glyph-appbox",
    about = "Single zero-idle Virtualization.framework VM host CLI/daemon and M0 spike harness"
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
    /// Run the single-instance host VM supervisor daemon (auto-started on demand by `run`).
    Serve {
        /// Exit cleanly once zero tracked processes and zero active Stage relays remain.
        #[arg(long)]
        exit_when_idle: bool,
        /// Idle grace window in seconds when `--exit-when-idle` is set.
        #[arg(long, default_value_t = DEFAULT_IDLE_GRACE_SECS)]
        idle_grace_secs: u64,
        /// Startup grace window in seconds if no client connects after auto-start.
        #[arg(long, default_value_t = DEFAULT_STARTUP_GRACE_SECS)]
        startup_grace_secs: u64,
    },
    /// Launch a GUI/CLI command inside the supervised Linux app-box VM (auto-starts a zero-idle
    /// `glyph-appbox serve --exit-when-idle` daemon if none is running).
    Run {
        /// Working directory inside the guest.
        #[arg(long)]
        cwd: Option<String>,
        /// Extra `KEY=VALUE` environment variables for the guest process.
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Refuse to auto-start `glyph-appbox serve` when no daemon is running.
        #[arg(long)]
        no_autostart: bool,
        /// Command and arguments to execute inside the guest.
        #[arg(required = true, trailing_var_arg = true)]
        argv: Vec<String>,
    },
    /// Report live daemon and Linux VM status (prints stopped cleanly when zero-idle).
    Status,
    /// List running processes tracked by the active `glyph-appbox` daemon.
    Ps,
    /// Capture a disk-welded RO-erofs golden snapshot before mounting the user overlay.
    SaveGolden {
        /// Refuse to auto-start `glyph-appbox serve` when no daemon is running.
        #[arg(long)]
        no_autostart: bool,
    },
    /// Stop the running Linux VM (or shut down the daemon with `--daemon`).
    Stop {
        /// Shut down the `glyph-appbox` daemon itself after stopping the VM.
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

/// Print a spike report as pretty JSON, then return `Ok(())` on pass or `Err(fail_msg)` otherwise.
fn print_spike_report<T: serde::Serialize>(
    rep: &T,
    label: &str,
    pass: bool,
    fail_msg: &str,
) -> Result<(), String> {
    let out =
        serde_json::to_string_pretty(rep).map_err(|e| format!("format {label} report: {e}"))?;
    println!("{out}");
    if pass {
        Ok(())
    } else {
        Err(fail_msg.to_owned())
    }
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

    match run_command(cfg, cli.config.as_deref(), cli.command, cli.json) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn run_command(
    cfg: AppBoxConfig,
    config_path: Option<&Path>,
    cmd: AppBoxCommand,
    as_json: bool,
) -> Result<(), String> {
    match cmd {
        AppBoxCommand::Serve {
            exit_when_idle,
            idle_grace_secs,
            startup_grace_secs,
        } => {
            install_signal_handlers();
            let opts = ServeOptions {
                exit_when_idle,
                idle_grace: Duration::from_secs(idle_grace_secs),
                startup_grace: Duration::from_secs(startup_grace_secs),
            };
            run_daemon_with_options(cfg, opts)
        }
        AppBoxCommand::Run {
            cwd,
            envs,
            no_autostart,
            argv,
        } => {
            let mut env_pairs = Vec::with_capacity(envs.len());
            for raw in envs {
                let (k, v) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --env `{raw}` (expected KEY=VALUE)"))?;
                env_pairs.push((k.to_owned(), v.to_owned()));
            }
            let resp = send_or_autostart_request(
                &cfg,
                config_path,
                &DaemonRequest::Run {
                    argv,
                    cwd,
                    env: env_pairs,
                },
                no_autostart,
            )?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::Status => {
            match try_send_daemon_request(&cfg.stage_group, &DaemonRequest::Status) {
                Ok(resp) => print_daemon_resp(&resp, as_json),
                Err(DaemonClientError::NotRunning(_)) => {
                    let stopped = DaemonResponse::ok(serde_json::json!({
                        "running": false,
                        "group": cfg.stage_group,
                    }));
                    print_daemon_resp(&stopped, as_json)
                }
                Err(DaemonClientError::Other(e)) => Err(e),
            }
        }
        AppBoxCommand::Ps => {
            let resp = send_daemon_request(&cfg.stage_group, &DaemonRequest::Ps)?;
            print_daemon_resp(&resp, as_json)
        }
        AppBoxCommand::SaveGolden { no_autostart } => {
            let resp = send_or_autostart_request(
                &cfg,
                config_path,
                &DaemonRequest::SaveGolden,
                no_autostart,
            )?;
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
                    print_spike_report(&rep, "spike1", rep.pass, "M0 Spike 1 failed")
                }
                SpikeCommand::Spike3 => {
                    let rep = run_spike3(&spike_dir)?;
                    print_spike_report(&rep, "spike3", rep.pass, "M0 Spike 3 failed")
                }
                SpikeCommand::Spike4 => {
                    let rep = run_spike4(&spike_dir)?;
                    print_spike_report(&rep, "spike4", rep.pass, "M0 Spike 4 failed")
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
                    print_spike_report(&rep, "all-spikes", all_pass, "one or more M0 spikes failed")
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

/// Send `req` to the running daemon, or auto-start `glyph-appbox serve --exit-when-idle` when no
/// daemon is listening (`NotRunning`) and `!no_autostart`.
///
/// Waits for idempotent `Ping` readiness (failing fast if the spawned process exits early) before
/// delivering `req` exactly once so non-idempotent requests (`Run`, `SaveGolden`) never duplicate.
fn send_or_autostart_request(
    cfg: &AppBoxConfig,
    config_path: Option<&Path>,
    req: &DaemonRequest,
    no_autostart: bool,
) -> Result<DaemonResponse, String> {
    match try_send_daemon_request(&cfg.stage_group, req) {
        Ok(resp) => return Ok(resp),
        Err(DaemonClientError::Other(e)) => return Err(e),
        Err(DaemonClientError::NotRunning(e)) if no_autostart => return Err(e),
        Err(DaemonClientError::NotRunning(_)) => {}
    }

    let raw_exe = std::env::current_exe()
        .map_err(|e| format!("failed resolving glyph-appbox executable path: {e}"))?;
    let exe = std::fs::canonicalize(&raw_exe).unwrap_or(raw_exe);

    let open_daemon_stderr = || -> Stdio {
        cfg.resolved_data_dir()
            .ok()
            .and_then(|dir| {
                std::fs::create_dir_all(&dir).ok()?;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("daemon.log"))
                    .ok()
            })
            .map_or_else(Stdio::null, Stdio::from)
    };

    let spawn_serve = || -> Result<std::process::Child, String> {
        let mut cmd = Command::new(&exe);
        if let Some(cfg_path) = config_path {
            cmd.arg("--config").arg(cfg_path);
        }
        cmd.arg("--group")
            .arg(&cfg.stage_group)
            .args(["serve", "--exit-when-idle"])
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(open_daemon_stderr());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put the auto-started supervisor in its own process group so caller Ctrl-C or
            // shell/launcher job teardown never kills a running VM mid-session.
            cmd.process_group(0);
        }
        cmd.spawn()
            .map_err(|e| format!("failed auto-starting {} serve: {e}", exe.display()))
    };

    let mut child = Some(spawn_serve()?);
    let mut last_exit: Option<std::process::ExitStatus> = None;
    let mut next_respawn = Instant::now() + Duration::from_millis(150);
    let deadline = Instant::now() + AUTOSTART_TIMEOUT;

    loop {
        if let Some(ref mut ch) = child {
            if let Ok(Some(status)) = ch.try_wait() {
                last_exit = Some(status);
                child = None;
                next_respawn = Instant::now() + Duration::from_millis(150);
            }
        }
        match try_send_daemon_request(&cfg.stage_group, &DaemonRequest::Ping) {
            Ok(resp) if resp.ok => break,
            Ok(_) | Err(DaemonClientError::NotRunning(_)) => {
                let now = Instant::now();
                if now >= deadline {
                    if let Some(status) = last_exit {
                        return Err(format!(
                            "auto-started `glyph-appbox serve` exited with {status} (see daemon.log)"
                        ));
                    }
                    return Err(format!(
                        "timed out after {}s waiting for auto-started `glyph-appbox serve`                          (child will self-exit after startup grace)",
                        AUTOSTART_TIMEOUT.as_secs()
                    ));
                }
                if child.is_none() && now >= next_respawn {
                    child = Some(spawn_serve()?);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(DaemonClientError::Other(e)) => return Err(e),
        }
    }

    send_daemon_request(&cfg.stage_group, req)
}

fn print_daemon_resp(resp: &DaemonResponse, as_json: bool) -> Result<(), String> {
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
