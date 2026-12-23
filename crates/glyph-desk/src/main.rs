//! `g3d-desk`: Zero-idle-VRAM fleet desktop KVM & snapshot host daemon over `rmuxai` `data.sock`.
//!
//! Architecture:
//! - `g3d-desk serve`: lightweight supervisor holding **0 CUDA/Vulkan/PipeWire/portal handles**
//!   while idle (`0 MiB` VRAM). Registers `stage.desk.screen/v1`, `stage.desk.virtual/v1`, and
//!   `stage.desk.snapshot/v1` on `<bus_dir>/data.sock`.
//! - On each viewer connect, spawns an ephemeral `g3d-desk worker` child process and passes the
//!   accepted `(ctrl_fd, data_fd)` over a private `0600` Unix IPC socket.
//! - On viewer disconnect (`0 s` grace, zero timers), the worker releases all held remote keys,
//!   tears down capture/NVENC/portal, and exits — OS process exit guarantees exact `0 MiB` VRAM
//!   reclamation on NVIDIA Linux.

mod data_sock;
#[cfg(target_os = "linux")]
mod linux;
mod rt_session;
mod session;

use std::fs;
use std::io::Write as _;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
#[cfg(target_os = "linux")]
use glyph_media::CAP_DESK_VIRTUAL;
use glyph_media::{
    create_media_encoder, read_snapshot_reply, write_snapshot_request, CodecId, SnapshotFormat,
    SnapshotRequest, CAP_DESK_RT, CAP_DESK_SCREEN, CAP_DESK_SNAPSHOT,
};
use local_sock::{recv_with_fds, send_with_fds};

use crate::data_sock::{open_reliable_stream, resolve_data_socket, AcceptError, DataSockListener};
use crate::session::{
    run_desk_session, spawn_test_pattern_producer, DeskSessionConfig, FrameMailbox, NullInputSink,
};

#[derive(Parser, Debug)]
#[command(
    name = "g3d-desk",
    about = "Zero-idle-VRAM fleet desktop KVM and snapshot host daemon over rmuxai data.sock"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CodecArg {
    H264,
    Hevc,
    Raw,
}

impl CodecArg {
    const fn to_codec_id(self) -> CodecId {
        match self {
            Self::H264 => CodecId::H264AnnexB,
            Self::Hevc => CodecId::HevcAnnexB,
            Self::Raw => CodecId::Raw,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Raw => "raw",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum WorkerMode {
    Screen,
    Virtual,
    Rt,
    Snapshot,
}

impl WorkerMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Virtual => "virtual",
            Self::Rt => "rt",
            Self::Snapshot => "snapshot",
        }
    }
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the zero-idle supervisor listening on `<bus_dir>/data.sock` and spawning ephemeral
    /// per-session worker processes (`0 MiB` VRAM idle).
    Serve {
        /// Explicit `<bus_dir>/data.sock` path (defaults to `~/.local/bin/.rmuxai/bus/data.sock`).
        #[arg(long)]
        data_sock: Option<PathBuf>,
        /// Video codec (`h264`, `hevc`, or `raw`).
        #[arg(long, value_enum, default_value_t = CodecArg::H264)]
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
        #[arg(long, value_enum, default_value_t = CodecArg::H264)]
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
    },
    /// Probe hardware video codecs, portal support, and `data.sock` reachability (`0 MiB` VRAM).
    Probe {
        #[arg(long)]
        data_sock: Option<PathBuf>,
    },
    /// Clear saved OS portal restore tokens so the next stream re-prompts for monitor selection.
    ResetTokens,
    /// Measure real 5 ms Opus audio latency, jitter, packet loss, and PLC over `stage.desk.rt/v1`.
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
}

#[derive(Clone)]
struct ServeOpts {
    data_sock: PathBuf,
    codec: CodecArg,
    fps: u16,
    bitrate_kbps: u32,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    test_pattern: bool,
    audio_test_tone: bool,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Serve {
            data_sock,
            codec,
            fps,
            bitrate_kbps,
            min_bitrate_kbps,
            max_bitrate_kbps,
            test_pattern,
            audio_test_tone,
            capability,
        } => {
            let resolved = resolve_data_socket(data_sock.as_deref());
            resolved.and_then(|sock_path| {
                run_serve(
                    ServeOpts {
                        data_sock: sock_path,
                        codec,
                        fps,
                        bitrate_kbps,
                        min_bitrate_kbps,
                        max_bitrate_kbps,
                        test_pattern,
                        audio_test_tone,
                    },
                    capability.as_deref(),
                )
            })
        }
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
        } => run_worker(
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
            },
        ),
        Cmd::Probe { data_sock } => run_probe(data_sock.as_deref()),
        Cmd::ResetTokens => run_reset_tokens(),
        Cmd::AudioTest {
            host,
            seconds,
            play,
            data_sock,
        } => {
            let resolved = resolve_data_socket(data_sock.as_deref());
            resolved.and_then(|sock| rt_session::run_audio_test_client(&sock, &host, seconds, play))
        }
        Cmd::Shot {
            host,
            out,
            max_width,
            format,
            quality,
            source,
            data_sock,
        } => run_shot(
            &host,
            &out,
            max_width,
            &format,
            quality,
            source,
            data_sock.as_deref(),
        ),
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

fn run_serve(opts: ServeOpts, custom_capability: Option<&str>) -> Result<(), String> {
    let sock_path = opts.data_sock.clone();
    let mut handles = Vec::new();

    if let Some(cap) = custom_capability {
        let listener = DataSockListener::register(&sock_path, cap, &["latest_wins"], true, 4)?;
        log::info!("g3d-desk serve: listening on {cap} (0 MiB VRAM idle)");
        handles.push(spawn_accept_thread(
            listener,
            &["latest_wins"],
            true,
            4,
            WorkerMode::Screen,
            opts,
        ));
    } else {
        let screen =
            DataSockListener::register(&sock_path, CAP_DESK_SCREEN, &["latest_wins"], true, 4)?;
        log::info!("g3d-desk serve: listening on {CAP_DESK_SCREEN} (0 MiB VRAM idle)");
        handles.push(spawn_accept_thread(
            screen,
            &["latest_wins"],
            true,
            4,
            WorkerMode::Screen,
            opts.clone(),
        ));

        #[cfg(target_os = "linux")]
        {
            let virt = DataSockListener::register(
                &sock_path,
                CAP_DESK_VIRTUAL,
                &["latest_wins"],
                true,
                4,
            )?;
            log::info!("g3d-desk serve: listening on {CAP_DESK_VIRTUAL} (0 MiB VRAM idle)");
            handles.push(spawn_accept_thread(
                virt,
                &["latest_wins"],
                true,
                4,
                WorkerMode::Virtual,
                opts.clone(),
            ));
        }

        let rt = DataSockListener::register(&sock_path, CAP_DESK_RT, &["datagram"], true, 4)?;
        log::info!(
            "g3d-desk serve: listening on {CAP_DESK_RT} (2.5 ms Opus datagrams, 0 MiB VRAM)"
        );
        handles.push(spawn_accept_thread(
            rt,
            &["datagram"],
            true,
            4,
            WorkerMode::Rt,
            opts.clone(),
        ));

        let snap = DataSockListener::register(
            &sock_path,
            CAP_DESK_SNAPSHOT,
            &["reliable_stream"],
            false,
            4,
        )?;
        log::info!("g3d-desk serve: listening on {CAP_DESK_SNAPSHOT}");
        handles.push(spawn_accept_thread(
            snap,
            &["reliable_stream"],
            false,
            4,
            WorkerMode::Snapshot,
            opts,
        ));
    }

    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

fn spawn_accept_thread(
    mut listener: DataSockListener,
    modes: &'static [&'static str],
    paired_control: bool,
    max_channels: usize,
    mode: WorkerMode,
    opts: ServeOpts,
) -> thread::JoinHandle<()> {
    let cap_name = listener.capability().to_owned();
    thread::Builder::new()
        .name(format!("g3d-desk-accept-{}", mode.as_str()))
        .spawn(move || loop {
            match listener.accept() {
                Ok((notice, fds)) => {
                    log::info!(
                        "g3d-desk: accepted {cap_name} from caller={} (mode={}, channel={})",
                        notice.caller,
                        notice.mode,
                        notice.channel_id
                    );
                    let opts_c = opts.clone();
                    let caller = notice.caller;
                    let _ = thread::Builder::new()
                        .name(format!("g3d-desk-reap-{}", mode.as_str()))
                        .spawn(move || {
                            if let Err(err) = spawn_ephemeral_worker(mode, &caller, fds, &opts_c) {
                                log::warn!("g3d-desk: worker ({}) failed: {err}", mode.as_str());
                            }
                        });
                }
                Err(AcceptError::BadDelivery(err)) => {
                    // Single malformed delivery must NEVER kill the capability listener (D7).
                    log::warn!("g3d-desk: ignoring malformed delivery on {cap_name}: {err}");
                }
                Err(AcceptError::BusClosed(err)) => {
                    // Bus restarted — wait cleanly and re-register automatically when `data.sock`
                    // comes back up (D7).
                    log::warn!(
                        "g3d-desk: listener {cap_name} lost bus ({err}); waiting to re-register"
                    );
                    let mut delay = Duration::from_millis(250);
                    loop {
                        thread::sleep(delay);
                        match DataSockListener::register(
                            &opts.data_sock,
                            &cap_name,
                            modes,
                            paired_control,
                            max_channels,
                        ) {
                            Ok(fresh) => {
                                log::info!("g3d-desk: re-registered {cap_name} on data.sock");
                                listener = fresh;
                                break;
                            }
                            Err(_) => {
                                delay = (delay * 2).min(Duration::from_secs(2));
                            }
                        }
                    }
                }
            }
        })
        .expect("spawn accept thread")
}

/// Resolve the supervisor executable safely even after an in-place binary replacement (D8).
fn resolve_self_exe() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        let proc_exe = PathBuf::from("/proc/self/exe");
        if proc_exe.exists() {
            return Ok(proc_exe);
        }
    }
    std::env::current_exe().map_err(|e| format!("current_exe: {e}"))
}

/// RAII child reaper guaranteeing zero zombie workers on any IPC/spawn error path (D12).
struct ChildReaper(Option<Child>);
impl ChildReaper {
    fn wait_clean(mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.take().expect("child present").wait()
    }
}
impl Drop for ChildReaper {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Spawn `g3d-desk worker` as a separate child process, hand over the accepted `data.sock` FDs
/// over an anonymous kernel `UnixStream::pair()` (zero `/tmp` paths, zero chmod race, zero
/// zombies — D12), and wait for it to exit so its GPU VRAM drops to `0 MiB`.
fn spawn_ephemeral_worker(
    mode: WorkerMode,
    caller: &str,
    fds: Vec<OwnedFd>,
    opts: &ServeOpts,
) -> Result<(), String> {
    let exe = resolve_self_exe()?;
    let (parent_ipc, child_ipc) =
        UnixStream::pair().map_err(|e| format!("create worker socketpair: {e}"))?;
    let child_raw_fd = child_ipc.as_raw_fd();

    let mut cmd = Command::new(&exe);
    cmd.arg("worker")
        .arg("--mode")
        .arg(mode.as_str())
        .arg("--ipc-fd")
        .arg(child_raw_fd.to_string())
        .arg("--data-sock")
        .arg(&opts.data_sock)
        .arg("--caller")
        .arg(caller)
        .arg("--codec")
        .arg(opts.codec.as_str())
        .arg("--fps")
        .arg(opts.fps.to_string())
        .arg("--bitrate-kbps")
        .arg(opts.bitrate_kbps.to_string())
        .arg("--min-bitrate-kbps")
        .arg(opts.min_bitrate_kbps.to_string())
        .arg("--max-bitrate-kbps")
        .arg(opts.max_bitrate_kbps.to_string());
    if opts.test_pattern {
        cmd.arg("--test-pattern");
    }
    if opts.audio_test_tone {
        cmd.arg("--audio-test-tone");
    }

    // SAFETY: clears `FD_CLOEXEC` exclusively on `child_raw_fd` inside the forked child prior to
    // `exec` using async-signal-safe `fcntl(2)`.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(child_raw_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(child_raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = ChildReaper(Some(
        cmd.spawn()
            .map_err(|e| format!("spawn worker {}: {e}", exe.display()))?,
    ));
    drop(child_ipc);

    let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
    send_with_fds(&parent_ipc, b"G3DW", &borrowed)
        .map_err(|e| format!("pass {} FDs to worker: {e}", borrowed.len()))?;
    drop(fds);
    drop(parent_ipc);

    let status = child
        .wait_clean()
        .map_err(|e| format!("wait worker: {e}"))?;
    log::info!(
        "g3d-desk: worker ({}, caller={caller}) exited with {status} (VRAM reclaimed)",
        mode.as_str()
    );
    Ok(())
}

fn run_worker(mode: WorkerMode, ipc_fd: i32, caller: &str, opts: ServeOpts) -> Result<(), String> {
    if ipc_fd < 3 {
        return Err(format!("invalid inherited worker ipc_fd {ipc_fd}"));
    }
    // SAFETY: `ipc_fd` is the anonymous `UnixStream::pair()` descriptor explicitly inherited from
    // `spawn_ephemeral_worker` for this one-shot FD handoff.
    let ipc = unsafe { UnixStream::from_raw_fd(ipc_fd) };
    let mut magic = [0u8; 16];
    let (n, fds) =
        recv_with_fds(&ipc, &mut magic, 4).map_err(|e| format!("worker recv FDs: {e}"))?;
    if n == 0 || &magic[..n] != b"G3DW" {
        return Err("worker received invalid IPC handshake".to_owned());
    }
    drop(ipc);

    match mode {
        WorkerMode::Snapshot => {
            let mut it = fds.into_iter();
            let stream_fd = it
                .next()
                .ok_or_else(|| "snapshot worker missing stream_fd".to_owned())?;
            let stream = UnixStream::from(stream_fd);
            run_snapshot_worker(stream, opts.test_pattern)
        }
        WorkerMode::Rt => {
            let mut it = fds.into_iter();
            let ctrl_fd = it
                .next()
                .ok_or_else(|| "rt worker missing ctrl_fd".to_owned())?;
            let data_fd = it
                .next()
                .ok_or_else(|| "rt worker missing data_fd".to_owned())?;
            rt_session::run_rt_audio_worker(
                UnixStream::from(ctrl_fd),
                UnixStream::from(data_fd),
                caller,
                opts.audio_test_tone,
            )
        }
        WorkerMode::Screen | WorkerMode::Virtual => {
            let mut it = fds.into_iter();
            let ctrl_fd = it
                .next()
                .ok_or_else(|| "worker missing ctrl_fd".to_owned())?;
            let data_fd = it
                .next()
                .ok_or_else(|| "worker missing data_fd".to_owned())?;
            let ctrl_stream = UnixStream::from(ctrl_fd);
            let data_stream = UnixStream::from(data_fd);
            if opts.test_pattern {
                run_test_pattern_worker(mode, caller, ctrl_stream, data_stream, &opts)
            } else {
                #[cfg(target_os = "linux")]
                {
                    linux::run_linux_desk_worker(
                        mode == WorkerMode::Virtual,
                        caller,
                        &opts.data_sock,
                        ctrl_stream,
                        data_stream,
                        opts.codec.to_codec_id(),
                        opts.fps,
                        opts.bitrate_kbps,
                        opts.min_bitrate_kbps,
                        opts.max_bitrate_kbps,
                    )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (caller, ctrl_stream, data_stream);
                    Err(
                        "OS desktop capture for this platform lands in Phase 3; use --test-pattern to verify VideoToolbox end-to-end".to_owned(),
                    )
                }
            }
        }
    }
}

fn run_test_pattern_worker(
    mode: WorkerMode,
    caller: &str,
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    opts: &ServeOpts,
) -> Result<(), String> {
    let codec_id = opts.codec.to_codec_id();
    let encoder = create_media_encoder(codec_id)?;
    let mailbox = Arc::new(FrameMailbox::new());
    let producer = spawn_test_pattern_producer(Arc::clone(&mailbox), 1280, 720, opts.fps);
    let host = hostname_short();
    let title = format!("{host} test-pattern ({}, {caller})", mode.as_str());
    let res = run_desk_session(
        ctrl_stream,
        data_stream,
        DeskSessionConfig {
            title,
            codec_id,
            initial_width: 1280,
            initial_height: 720,
            target_fps: opts.fps,
            initial_bitrate_kbps: opts.bitrate_kbps,
            max_bitrate_kbps: opts.max_bitrate_kbps,
            min_bitrate_kbps: opts.min_bitrate_kbps,
            virtual_output: mode == WorkerMode::Virtual,
            max_virtual_dim: 4096,
            sibling_monitors: Vec::new(),
        },
        encoder,
        Arc::clone(&mailbox),
        Box::new(NullInputSink),
        None,
    );
    mailbox.close();
    let _ = producer.join();
    res
}

fn run_snapshot_worker(mut stream: UnixStream, test_pattern: bool) -> Result<(), String> {
    let req = glyph_media::read_snapshot_request(&mut stream)
        .map_err(|e| format!("read snapshot req: {e}"))?;

    let frame = if test_pattern {
        let w = 1280u32;
        let h = 720u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                rgba[idx] = ((x * 255) / w) as u8;
                rgba[idx + 1] = ((y * 255) / h) as u8;
                rgba[idx + 2] = 0x80;
                rgba[idx + 3] = 0xff;
            }
        }
        Ok((w, h, rgba))
    } else {
        #[cfg(target_os = "linux")]
        {
            linux::capture_single_rgba_frame(req.source.as_deref() == Some("virtual"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("snapshot capture for this OS lands in Phase 3 (use --test-pattern)".to_owned())
        }
    };

    match frame {
        Ok((w, h, rgba)) => {
            let (out_w, out_h, encoded) =
                encode_snapshot_rgba(w, h, rgba, req.max_width, req.format, req.quality)?;
            let reply = glyph_media::SnapshotReply {
                ok: true,
                width: out_w,
                height: out_h,
                format: req.format,
                bytes: encoded.len() as u32,
                error: None,
            };
            glyph_media::write_snapshot_reply(&mut stream, &reply, &encoded)
                .map_err(|e| format!("write snapshot reply: {e}"))
        }
        Err(err) => {
            let reply = glyph_media::SnapshotReply {
                ok: false,
                width: 0,
                height: 0,
                format: req.format,
                bytes: 0,
                error: Some(err),
            };
            let _ = glyph_media::write_snapshot_reply(&mut stream, &reply, &[]);
            Ok(())
        }
    }
}

fn encode_snapshot_rgba(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    max_width: u16,
    format: SnapshotFormat,
    quality: u8,
) -> Result<(u32, u32, Vec<u8>), String> {
    let mut img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| format!("invalid RGBA buffer for {w}x{h}"))?;
    if max_width > 0 && w > u32::from(max_width) {
        let new_w = u32::from(max_width);
        let new_h = ((u64::from(h) * u64::from(new_w)) / u64::from(w)).max(1) as u32;
        img = image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Triangle);
    }
    let out_w = img.width();
    let out_h = img.height();
    let mut out = Vec::new();
    match format {
        SnapshotFormat::Png => {
            let dyn_img = image::DynamicImage::ImageRgba8(img);
            let mut cursor = std::io::Cursor::new(&mut out);
            dyn_img
                .write_to(&mut cursor, image::ImageFormat::Png)
                .map_err(|e| format!("encode PNG: {e}"))?;
        }
        SnapshotFormat::Jpeg => {
            let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
            let q = quality.clamp(10, 100);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q);
            enc.encode_image(&rgb)
                .map_err(|e| format!("encode JPEG: {e}"))?;
        }
    }
    Ok((out_w, out_h, out))
}

fn run_shot(
    host: &str,
    out: &Path,
    max_width: u16,
    format_str: &str,
    quality: u8,
    source: Option<String>,
    data_sock: Option<&Path>,
) -> Result<(), String> {
    let sock_path = resolve_data_socket(data_sock)?;
    let format = match format_str.to_ascii_lowercase().as_str() {
        "png" => SnapshotFormat::Png,
        "jpg" | "jpeg" => SnapshotFormat::Jpeg,
        other => {
            return Err(format!(
                "unsupported snapshot format {other:?} (use png or jpeg)"
            ))
        }
    };
    let mut stream = open_reliable_stream(&sock_path, host, CAP_DESK_SNAPSHOT)?;
    let req = SnapshotRequest {
        max_width,
        format,
        quality,
        source,
        ..SnapshotRequest::default()
    };
    write_snapshot_request(&mut stream, &req).map_err(|e| format!("send snapshot req: {e}"))?;
    let (reply, bytes) =
        read_snapshot_reply(&mut stream).map_err(|e| format!("read snapshot reply: {e}"))?;
    if !reply.ok {
        return Err(format!(
            "remote snapshot failed: {}",
            reply.error.unwrap_or_else(|| "unknown error".to_owned())
        ));
    }
    let mut f = fs::File::create(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    f.write_all(&bytes)
        .map_err(|e| format!("write {}: {e}", out.display()))?;
    println!(
        "saved {}x{} {:?} ({} bytes) -> {}",
        reply.width,
        reply.height,
        reply.format,
        bytes.len(),
        out.display()
    );
    Ok(())
}

pub(crate) fn hostname_short() -> String {
    let mut buf = [0u8; 128];
    // SAFETY: `gethostname` writes at most `buf.len()` bytes into `buf`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..end]) {
            if !s.is_empty() {
                return s.split('.').next().unwrap_or(s).to_owned();
            }
        }
    }
    "desk".to_owned()
}
