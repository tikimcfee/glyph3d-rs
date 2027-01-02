//! `g3d-desk`: Zero-idle-VRAM fleet desktop KVM & snapshot host daemon over `rmuxai` `data.sock`.
//!
//! Architecture:
//! - `g3d-desk serve`: lightweight supervisor holding **0 CUDA/Vulkan/PipeWire/portal handles**
//!   while idle (`0 MiB` VRAM). Watches `<bus_dir>/data.sock` via event-driven `fs_watch` and
//!   registers `stage.desk.screen/v1`, `stage.desk.virtual/v1`, `stage.desk.rt/v1`, and
//!   `stage.desk.snapshot/v1`.
//! - On each viewer connect, spawns an ephemeral `g3d-desk worker` child process and passes the
//!   accepted `(ctrl_fd, data_fd)` over an anonymous kernel `UnixStream::pair()`.
//! - On viewer disconnect (`0 s` grace, zero timers), the worker releases all held remote keys,
//!   tears down capture/NVENC/portal, and exits — OS process exit guarantees exact `0 MiB` VRAM
//!   reclamation on NVIDIA Linux.

mod app_ctl;
mod data_sock;
mod display;
mod idle_policy;
#[cfg(target_os = "linux")]
mod linux;
mod rt_session;
mod session;
mod snapshot_cmd;
mod supervisor;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use glyph_media::CodecId;
use serde::Serialize;

use crate::data_sock::resolve_data_socket;
use crate::idle_policy::{
    IdleInhibitGrace, DEFAULT_HIDDEN_INHIBIT_GRACE_SECS, DEFAULT_VISIBLE_IDLE_GRACE_SECS,
};
use crate::supervisor::ServeOpts;

#[derive(Parser, Debug)]
#[command(
    name = "g3d-desk",
    about = "Zero-idle-VRAM fleet desktop KVM and snapshot host daemon over rmuxai data.sock",
    disable_version_flag = true
)]
struct Cli {
    /// Print build version and git revision (combine with `--json` for machine-readable output).
    #[arg(short = 'V', long = "version", global = true)]
    version: bool,
    /// Format `--version` output as JSON (consumed by `fleet-deploy`).
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum CodecArg {
    H264,
    Hevc,
    Raw,
}

impl CodecArg {
    pub(crate) const fn to_codec_id(self) -> CodecId {
        match self {
            Self::H264 => CodecId::H264AnnexB,
            Self::Hevc => CodecId::HevcAnnexB,
            Self::Raw => CodecId::Raw,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Raw => "raw",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub(crate) enum WorkerMode {
    Screen,
    Virtual,
    Rt,
    Snapshot,
    App,
}

impl WorkerMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Virtual => "virtual",
            Self::Rt => "rt",
            Self::Snapshot => "snapshot",
            Self::App => "app",
        }
    }
}

#[derive(Subcommand, Debug)]
enum AppCmd {
    /// Launch a GPU-accelerated single Linux app on a remote fleet host and open it in Stage.
    Run {
        /// Fleet host name (e.g. `workstation`).
        host: String,
        /// Wrap the command in `gamescope --backend wayland` (for X11/Steam/LWJGL/Proton games).
        #[arg(long)]
        gamescope: bool,
        /// Initial window width in pixels.
        #[arg(long, default_value_t = 1280)]
        width: u16,
        /// Initial window height in pixels.
        #[arg(long, default_value_t = 720)]
        height: u16,
        /// Target frame rate in Hz.
        #[arg(long, default_value_t = 60)]
        fps: u16,
        /// Target video bitrate in kbps.
        #[arg(long, default_value_t = 20_000)]
        bitrate_kbps: u32,
        /// Disable isolated per-app audio streaming (`stage.app.<id>.rt/v1`).
        #[arg(long)]
        no_audio: bool,
        /// Optional pane title override.
        #[arg(long)]
        title: Option<String>,
        /// Optional working directory on the remote host.
        #[arg(long)]
        cwd: Option<String>,
        /// Extra environment variables (`KEY=VALUE`, repeatable).
        #[arg(long = "env", value_parser = app_ctl::parse_env_pair)]
        env: Vec<(String, String)>,
        /// Remap Command/Super keys to Linux Control inside the remote app.
        #[arg(long)]
        remap_super_to_ctrl: bool,
        /// Launch on the remote host without automatically calling `stagectl spawn stream`.
        #[arg(long)]
        no_open: bool,
        /// Explicit `<bus_dir>/data.sock` path.
        #[arg(long)]
        data_sock: Option<PathBuf>,
        /// Command and arguments to run on the remote host (after `--`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
    /// List active remote single-app sessions on a fleet host.
    List {
        /// Fleet host name.
        host: String,
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
    /// Stop one active remote single-app session on a fleet host.
    Stop {
        /// Fleet host name.
        host: String,
        /// Session ID reported by `g3d-desk app list`.
        id: String,
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the zero-idle supervisor listening on `<bus_dir>/data.sock` and spawning ephemeral
    /// per-session worker processes (`0 MiB` VRAM idle).
    Serve {
        /// Explicit `<bus_dir>/data.sock` path (defaults to `~/.local/bin/.rmuxai/bus/data.sock`).
        #[arg(long)]
        data_sock: Option<PathBuf>,
        /// Video codec (`hevc`, `h264`, or `raw`).
        #[arg(long, value_enum, default_value_t = CodecArg::Hevc)]
        codec: CodecArg,
        /// Target capture/encode FPS.
        #[arg(long, default_value_t = 60)]
        fps: u16,
        /// Initial video bitrate in kbps (dynamically adapted via QUIC `PATH_TELEMETRY`).
        #[arg(long, default_value_t = 16_000)]
        bitrate_kbps: u32,
        /// Minimum adaptive bitrate floor in kbps.
        #[arg(long, default_value_t = 2_000)]
        min_bitrate_kbps: u32,
        /// Maximum adaptive bitrate ceiling in kbps.
        #[arg(long, default_value_t = 35_000)]
        max_bitrate_kbps: u32,
        /// Serve a synthetic 60 FPS moving gradient instead of OS desktop capture (for headless
        /// end-to-end NVENC -> VideoToolbox verification without a portal dialog).
        #[arg(long)]
        test_pattern: bool,
        /// Serve a synthetic 440 Hz + 500 ms click audio test tone on `stage.desk.rt/v1` instead
        /// of capturing live OS desktop audio.
        #[arg(long)]
        audio_test_tone: bool,
        /// Seconds to keep desktop idle/DPMS inhibition held after all panes become hidden
        /// (`Visibility(false)`) before releasing (`0` releases immediately when hidden).
        #[arg(long, default_value_t = DEFAULT_HIDDEN_INHIBIT_GRACE_SECS)]
        inhibit_hidden_grace_secs: u64,
        /// Seconds to keep desktop idle/DPMS inhibition held while visible with zero remote user
        /// input (`0` holds inhibition indefinitely while visible).
        #[arg(long, default_value_t = DEFAULT_VISIBLE_IDLE_GRACE_SECS)]
        inhibit_idle_grace_secs: u64,
        /// Custom capability name override (when testing side-by-side without colliding).
        #[arg(long)]
        capability: Option<String>,
    },
    /// Internal ephemeral worker spawned by `serve` (exits immediately on viewer disconnect).
    #[command(hide = true)]
    Worker {
        #[arg(long, value_enum)]
        mode: WorkerMode,
        #[arg(long)]
        ipc_fd: i32,
        #[arg(long)]
        data_sock: PathBuf,
        #[arg(long)]
        caller: String,
        #[arg(long, value_enum, default_value_t = CodecArg::Hevc)]
        codec: CodecArg,
        #[arg(long, default_value_t = 60)]
        fps: u16,
        #[arg(long, default_value_t = 16_000)]
        bitrate_kbps: u32,
        #[arg(long, default_value_t = 2_000)]
        min_bitrate_kbps: u32,
        #[arg(long, default_value_t = 35_000)]
        max_bitrate_kbps: u32,
        #[arg(long)]
        test_pattern: bool,
        #[arg(long)]
        audio_test_tone: bool,
        #[arg(long, default_value_t = DEFAULT_HIDDEN_INHIBIT_GRACE_SECS)]
        inhibit_hidden_grace_secs: u64,
        #[arg(long, default_value_t = DEFAULT_VISIBLE_IDLE_GRACE_SECS)]
        inhibit_idle_grace_secs: u64,
    },
    /// Probe hardware video codecs, portal support, and `data.sock` reachability (`0 MiB` VRAM).
    Probe {
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
    /// Clear saved OS portal restore tokens so the next stream re-prompts for monitor selection.
    ResetTokens,
    /// Measure real 2.5 ms Opus audio latency, jitter, packet loss, and PLC over `stage.desk.rt/v1`.
    AudioTest {
        /// Fleet host name (e.g. `workstation`, `laptop-2`).
        host: String,
        /// Measurement duration in seconds.
        #[arg(long, default_value_t = 5)]
        seconds: u16,
        /// Play received audio out the local speakers while measuring.
        #[arg(long)]
        play: bool,
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
    /// Capture a one-shot desktop or camera snapshot from a fleet host over `stage.desk.snapshot/v1`.
    Shot {
        /// Fleet host name (e.g. `workstation`, `laptop-2`).
        host: String,
        /// Output image file path (`.png` or `.jpg`).
        #[arg(short, long)]
        out: PathBuf,
        /// Maximum output image width (`0` = native resolution).
        #[arg(long, default_value_t = 0)]
        max_width: u16,
        /// Output encoding (`png` or `jpeg`).
        #[arg(long, default_value = "png")]
        format: String,
        /// JPEG quality (`1..=100`).
        #[arg(long, default_value_t = 85)]
        quality: u8,
        /// Optional source selector (`screen` or `virtual`).
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
    /// Launch, list, or stop GPU-accelerated single-app streams on a remote fleet host.
    App {
        #[command(subcommand)]
        cmd: AppCmd,
    },
}

#[derive(Debug, Serialize)]
struct VersionInfo {
    binary: &'static str,
    version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_revision: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    short_revision: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_changes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_time: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code_fingerprint: Option<&'static str>,
    platform: String,
}

fn non_empty_env(raw: &'static str) -> Option<&'static str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn build_version_info() -> VersionInfo {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let local_changes = match env!("G3D_DESK_LOCAL_CHANGES") {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    VersionInfo {
        binary: "g3d-desk",
        version: env!("CARGO_PKG_VERSION"),
        build_revision: non_empty_env(env!("G3D_DESK_BUILD_REV")),
        short_revision: non_empty_env(env!("G3D_DESK_SHORT_REV")),
        local_changes,
        commit_time: non_empty_env(env!("G3D_DESK_COMMIT_TIME")),
        code_fingerprint: non_empty_env(env!("G3D_DESK_CODE_HASH")),
        platform: format!("{}/{arch}", std::env::consts::OS),
    }
}

fn format_version(json: bool) -> String {
    let info = build_version_info();
    if json {
        serde_json::to_string(&info).expect("serialize VersionInfo")
    } else {
        let mut parts = vec![format!("{} {}", info.binary, info.version)];
        if let Some(short) = info.short_revision {
            if info.local_changes == Some(true) {
                parts.push(format!("{short}-dirty"));
            } else {
                parts.push(short.to_owned());
            }
        }
        if let Some(ts) = info.commit_time {
            parts.push(ts.to_owned());
        }
        parts.push(info.platform);
        parts.join(" ")
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", format_version(cli.json));
        return ExitCode::SUCCESS;
    }

    let Some(cmd) = cli.cmd else {
        let _ = <Cli as clap::CommandFactory>::command().print_help();
        println!();
        return ExitCode::from(2);
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let res = match cmd {
        Cmd::Serve {
            data_sock,
            codec,
            fps,
            bitrate_kbps,
            min_bitrate_kbps,
            max_bitrate_kbps,
            test_pattern,
            audio_test_tone,
            inhibit_hidden_grace_secs,
            inhibit_idle_grace_secs,
            capability,
        } => resolve_data_socket(data_sock.as_deref()).and_then(|sock_path| {
            supervisor::run_serve(
                ServeOpts {
                    data_sock: sock_path,
                    codec,
                    fps,
                    bitrate_kbps,
                    min_bitrate_kbps,
                    max_bitrate_kbps,
                    test_pattern,
                    audio_test_tone,
                    inhibit_grace: IdleInhibitGrace::from_secs(
                        inhibit_hidden_grace_secs,
                        inhibit_idle_grace_secs,
                    ),
                },
                capability.as_deref(),
            )
        }),
        Cmd::Worker {
            mode,
            ipc_fd,
            data_sock,
            caller,
            codec,
            fps,
            bitrate_kbps,
            min_bitrate_kbps,
            max_bitrate_kbps,
            test_pattern,
            audio_test_tone,
            inhibit_hidden_grace_secs,
            inhibit_idle_grace_secs,
        } => supervisor::run_worker(
            mode,
            ipc_fd,
            &caller,
            ServeOpts {
                data_sock,
                codec,
                fps,
                bitrate_kbps,
                min_bitrate_kbps,
                max_bitrate_kbps,
                test_pattern,
                audio_test_tone,
                inhibit_grace: IdleInhibitGrace::from_secs(
                    inhibit_hidden_grace_secs,
                    inhibit_idle_grace_secs,
                ),
            },
        ),
        Cmd::Probe { data_sock } => run_probe(data_sock.as_deref()),
        Cmd::ResetTokens => run_reset_tokens(),
        Cmd::AudioTest {
            host,
            seconds,
            play,
            data_sock,
        } => resolve_data_socket(data_sock.as_deref())
            .and_then(|sock| rt_session::run_audio_test_client(&sock, &host, seconds, play)),
        Cmd::Shot {
            host,
            out,
            max_width,
            format,
            quality,
            source,
            data_sock,
        } => snapshot_cmd::run_shot(
            &host,
            &out,
            max_width,
            &format,
            quality,
            source,
            data_sock.as_deref(),
        ),
        Cmd::App { cmd } => match cmd {
            AppCmd::Run {
                host,
                gamescope,
                width,
                height,
                fps,
                bitrate_kbps,
                no_audio,
                title,
                cwd,
                env,
                remap_super_to_ctrl,
                no_open,
                data_sock,
                argv,
            } => resolve_data_socket(data_sock.as_deref()).and_then(|sock| {
                app_ctl::run_app_launch_cli(
                    &sock,
                    &host,
                    app_ctl::AppLaunchSpec {
                        argv,
                        gamescope,
                        width,
                        height,
                        fps,
                        bitrate_kbps,
                        audio: !no_audio,
                        title,
                        cwd,
                        env,
                        remap_super_to_ctrl,
                    },
                    no_open,
                    cli.json,
                )
            }),
            AppCmd::List { host, data_sock } => resolve_data_socket(data_sock.as_deref())
                .and_then(|sock| app_ctl::run_app_list_cli(&sock, &host, cli.json)),
            AppCmd::Stop {
                host,
                id,
                data_sock,
            } => resolve_data_socket(data_sock.as_deref())
                .and_then(|sock| app_ctl::run_app_stop_cli(&sock, &host, &id, cli.json)),
        },
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("g3d-desk: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_probe(data_sock: Option<&Path>) -> Result<(), String> {
    let sock_path = resolve_data_socket(data_sock)?;
    println!(
        "data_sock: {} (exists={})",
        sock_path.display(),
        sock_path.exists()
    );
    #[cfg(target_os = "linux")]
    {
        let caps = glyph_media::linux_hw::probe_linux_hw_video();
        println!(
            "linux_hw: backend={:?} nvenc={} nvcuvid={} cuda_primary={} vk_enc_h264={} vk_enc_h265={}",
            caps.preferred_backend(),
            caps.nvenc_lib_present,
            caps.nvcuvid_lib_present,
            caps.cuda_primary_ctx_present,
            caps.vk_video_encode_h264,
            caps.vk_video_encode_h265,
        );
        linux::probe_portal_summary();
    }
    #[cfg(target_os = "macos")]
    {
        println!(
            "macos_vt: H264AnnexB=true HevcAnnexB=true (ScreenCaptureKit backend lands in Phase 3)"
        );
    }
    Ok(())
}

fn run_reset_tokens() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let removed = linux::reset_saved_tokens()?;
        if removed.is_empty() {
            println!("no saved portal restore tokens found");
        } else {
            for p in removed {
                println!("removed {}", p.display());
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        println!("portal restore tokens are Linux-only");
        Ok(())
    }
}

pub(crate) fn hostname_short() -> String {
    local_sock::local_machine_hostname()
        .and_then(|s| s.split('.').next())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "desk".to_owned(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_json_exposes_fleet_deploy_schema() {
        let raw = format_version(true);
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["binary"], "g3d-desk");
        assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
        assert!(parsed["platform"].as_str().is_some_and(|s| s.contains('/')));
        if let Some(rev) = parsed.get("build_revision").and_then(|v| v.as_str()) {
            assert!(
                (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()),
                "build_revision must be clean hex without -dirty: {rev:?}"
            );
            assert!(
                parsed.get("local_changes").is_some_and(|v| v.is_boolean()),
                "local_changes bool required alongside build_revision"
            );
        }
        let plain = format_version(false);
        assert!(plain.starts_with("g3d-desk "));
    }

    #[test]
    fn version_json_exposes_deterministic_sha256_code_fingerprint_without_local_paths() {
        let info = build_version_info();
        let fp = info
            .code_fingerprint
            .expect("G3D_DESK_CODE_HASH must populate code_fingerprint");
        assert_eq!(fp.len(), 64, "expected 64-char SHA-256 hex, got {fp:?}");
        assert!(
            fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "code_fingerprint must be lowercase hex, got {fp:?}"
        );

        let raw = format_version(true);
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid version json");
        assert_eq!(parsed["code_fingerprint"], fp);
        assert!(
            !raw.contains(env!("CARGO_MANIFEST_DIR")),
            "version JSON must never leak local checkout path: {raw}"
        );
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() && home != "/" {
                assert!(
                    !raw.contains(&home),
                    "version JSON must never leak HOME path: {raw}"
                );
            }
        }
    }

    #[test]
    fn serve_and_worker_default_to_hevc_codec() {
        let cli = Cli::try_parse_from(["g3d-desk", "serve"]).expect("parse serve");
        match cli.cmd {
            Some(Cmd::Serve { codec, .. }) => {
                assert_eq!(codec.to_codec_id(), CodecId::HevcAnnexB);
                assert_eq!(codec.as_str(), "hevc");
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        let cli_w = Cli::try_parse_from([
            "g3d-desk",
            "worker",
            "--mode",
            "screen",
            "--ipc-fd",
            "3",
            "--data-sock",
            "/tmp/d.sock",
            "--caller",
            "viewer",
        ])
        .expect("parse worker");
        match cli_w.cmd {
            Some(Cmd::Worker { codec, .. }) => {
                assert_eq!(codec.to_codec_id(), CodecId::HevcAnnexB);
            }
            other => panic!("unexpected cmd: {other:?}"),
        }
    }
}
