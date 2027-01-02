//! The daemon loop: one `glyph-wayland` compositor, one remote v2 stream per toplevel.
//!
//! One thread owns the compositor handle, the [`Seat`] and every [`Pane`]; everything else only
//! feeds it messages: the compositor's wake callback, an accept thread (for a listening source)
//! and one reader thread per stream. Writes to Stage happen on this thread, bounded by
//! [`STREAM_WRITE_TIMEOUT`]. Each pass emits at most one batch per pane, starting one pane later
//! each pass, so a pane with heavy damage never starves the others on a shared link.
//!
//! The only timed wake is pacing: a pane holding damage with an open window but no pace token is
//! looked at again one pace interval later. Everything else is driven by messages.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_appbox_ctl::{write_message, CtlMessage};
use glyph_port::remote::{read_packet, write_packet, RemotePacket};
use glyph_port::{
    truncate_utf8_bytes, CursorImage, CursorShape, PaneCursor, SurfaceInput,
    MAX_INLINE_CLIPBOARD_BYTES, MAX_WIRE_CURSOR_DIM,
};
use glyph_wayland::{
    ClientId, ShmFormat, SurfaceKey, ToplevelAction, WaylandCommand, WaylandConfig, WaylandEvent,
    WaylandHost,
};

use crate::ctl::{
    apply_epoch_clock_and_entropy, bind_and_spawn_accept, kill_pid, mount_overlay_ext4,
    terminate_and_unmount_overlays, CtlAcceptEvent, CtlSource, CtlStream,
};
use crate::input::Seat;
use crate::pane::Pane;
use crate::transport::{announce, bind_listener, dial, StreamSource, STREAM_WRITE_TIMEOUT};
use crate::vm::lock_spawn_reap;

/// Everything the daemon needs, from flags (standalone) or the VM's fixed layout.
#[derive(Clone, Debug)]
pub struct Config {
    /// Directory of the Wayland socket (exported to apps as `XDG_RUNTIME_DIR`).
    pub runtime_dir: PathBuf,
    /// Wayland socket name (`WAYLAND_DISPLAY`).
    pub socket_name: String,
    pub source: StreamSource,
    /// Optional guest-listens control sideband (`AF_VSOCK :5000` in VM mode, or `--control-unix`).
    pub control: Option<CtlSource>,
    /// Apply privileged VM system operations on control messages (`clock_settime`, `RNDADDENTROPY`,
    /// `mount`/`umount2` ext4 overlay, `rosettad`). True in VM / PID-1 mode, false standalone.
    pub apply_vm_system_ops: bool,
    /// Stage ControlPort socket to announce each toplevel to (`Listen` sources only).
    pub announce: Option<PathBuf>,
    /// Batches in flight per stream (`1` on a local link).
    pub inflight_window: u16,
    pub remap_super_to_ctrl: bool,
    /// Initial `wl_output` logical size.
    pub output: (u32, u32),
    /// An app to start once the compositor is up (empty: none).
    pub spawn: Vec<String>,
    /// `(uid, gid)` to run that app as (the VM's user), else the daemon's own.
    pub spawn_as: Option<(u32, u32)>,
}

/// What the daemon bound, reported once before the loop starts.
#[derive(Clone, Debug)]
pub struct Ready {
    pub wayland_socket: PathBuf,
    pub listen: Option<PathBuf>,
    pub control: Option<PathBuf>,
}

/// Why [`run`] / [`run_with_reaper`] exited cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The Wayland compositor loop disconnected.
    CompositorStopped,
    /// Host sent [`CtlMessage::Shutdown`] over the `:5000` control sideband.
    Shutdown,
}

enum Msg {
    Wayland,
    Accepted(UnixStream),
    Packet(u64, RemotePacket),
    Ended(u64, String),
    Ctl(CtlAcceptEvent),
    ProcExited { pid: u32, code: i32 },
}

struct Slot {
    pane: Pane,
    stream: Option<(u64, UnixStream)>,
}

struct Daemon {
    cfg: Config,
    host: WaylandHost,
    tx: Sender<Msg>,
    seat: Seat,
    slots: BTreeMap<u64, Slot>,
    by_key: HashMap<SurfaceKey, u64>,
    popup_to_pane: HashMap<SurfaceKey, u64>,
    client_cursors: HashMap<ClientId, PaneCursor>,
    last_host_clipboard: Option<String>,
    /// Panes waiting for a connection on the listening socket, oldest first.
    waiting: VecDeque<u64>,
    /// Accepted connections with no pane waiting yet.
    spare: VecDeque<UnixStream>,
    next_id: u64,
    rotate: usize,
    output_scale_fp8: u16,
    start: Instant,
    ctl: Option<(u64, CtlStream)>,
    tracked_procs: HashSet<u32>,
    mounted_overlays: Vec<String>,
    rosettad_pid: Option<u32>,
    redial_after: BTreeMap<u64, Instant>,
    use_pid1_reaper: bool,
    shutdown_requested: bool,
}

/// Environment for apps on the guest compositor.
#[must_use]
pub fn app_env(runtime_dir: &std::path::Path, socket_name: &str) -> Vec<(String, String)> {
    [
        ("WAYLAND_DISPLAY", socket_name),
        ("XDG_RUNTIME_DIR", &runtime_dir.to_string_lossy()),
        ("XDG_SESSION_TYPE", "wayland"),
        ("GDK_BACKEND", "wayland"),
        ("QT_QPA_PLATFORM", "wayland"),
        ("MOZ_ENABLE_WAYLAND", "1"),
        ("ELECTRON_OZONE_PLATFORM_HINT", "wayland"),
        ("SDL_VIDEODRIVER", "wayland"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// Start `argv` on the guest compositor (as `spawn_as` when set).
///
/// # Errors
/// When `argv` is empty or the program cannot start.
pub fn spawn_app(cfg: &Config, argv: &[String]) -> Result<Child, String> {
    spawn_app_with(cfg, argv, None, &[])
}

/// Start `argv` on the guest compositor with optional working directory and extra environment.
///
/// # Errors
/// When `argv` is empty or the program cannot start.
pub fn spawn_app_with(
    cfg: &Config,
    argv: &[String],
    cwd: Option<&str>,
    extra_env: &[(String, String)],
) -> Result<Child, String> {
    let (prog, args) = argv.split_first().ok_or("empty app argv")?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .envs(app_env(&cfg.runtime_dir, &cfg.socket_name));
    if std::env::var_os("PATH").is_none() && !extra_env.iter().any(|(k, _)| k == "PATH") {
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    if cfg.spawn_as.is_some() {
        if std::env::var_os("HOME").is_none() && !extra_env.iter().any(|(k, _)| k == "HOME") {
            let default_home = if std::path::Path::new("/mnt/overlay/home").is_dir() {
                "/mnt/overlay/home"
            } else {
                "/home/user"
            };
            cmd.env("HOME", default_home);
        }
        if std::env::var_os("USER").is_none() && !extra_env.iter().any(|(k, _)| k == "USER") {
            cmd.env("USER", "user");
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if let Some(dir) = cwd {
        if !dir.is_empty() {
            cmd.current_dir(dir);
        }
    }
    if let Some((uid, gid)) = cfg.spawn_as {
        use std::os::unix::process::CommandExt;
        cmd.uid(uid).gid(gid);
    }
    let _reap_guard = lock_spawn_reap();
    cmd.spawn().map_err(|e| format!("spawn {prog}: {e}"))
}

/// Run the daemon until the compositor stops or [`CtlMessage::Shutdown`] arrives. `on_ready`
/// runs once everything is bound.
///
/// # Errors
/// When the compositor or a listening socket cannot start.
pub fn run(cfg: Config, on_ready: impl FnOnce(&Ready)) -> Result<StopReason, String> {
    run_with_reaper(cfg, None, on_ready)
}

/// Same as [`run`], additionally receiving reaped child `(pid, exit_code)` pairs from PID 1's
/// `signalfd` reaper so `Exec`-launched guest processes report [`CtlMessage::ProcExit`].
///
/// # Errors
/// When the compositor or a listening socket cannot start.
pub fn run_with_reaper(
    cfg: Config,
    pid1_reaper: Option<Receiver<(u32, i32)>>,
    on_ready: impl FnOnce(&Ready),
) -> Result<StopReason, String> {
    let (tx, rx) = channel();
    let use_pid1_reaper = pid1_reaper.is_some();
    if let Some(reaper_rx) = pid1_reaper {
        let reap_tx = tx.clone();
        std::thread::Builder::new()
            .name("guest-reap-bridge".into())
            .spawn(move || {
                while let Ok((pid, code)) = reaper_rx.recv() {
                    if reap_tx.send(Msg::ProcExited { pid, code }).is_err() {
                        return;
                    }
                }
            })
            .map_err(|e| format!("reaper bridge thread: {e}"))?;
    }
    let wake_tx = tx.clone();
    let host = WaylandHost::start_in(
        &cfg.runtime_dir,
        WaylandConfig {
            socket_name: Some(cfg.socket_name.clone()),
            output_size: cfg.output,
            ..WaylandConfig::default()
        },
        Arc::new(move || {
            let _ = wake_tx.send(Msg::Wayland);
        }),
    )?;
    if let Some((uid, gid)) = cfg.spawn_as {
        // The compositor may run as root (PID 1); the user's apps must reach its socket.
        crate::vm::chown(host.socket_path(), uid, gid)?;
    }
    let listen = match &cfg.source {
        StreamSource::Listen(path) => {
            let l = bind_listener(path)?;
            let accept_tx = tx.clone();
            std::thread::Builder::new()
                .name("guest-accept".into())
                .spawn(move || {
                    for s in l.incoming() {
                        match s {
                            Ok(s) => {
                                if accept_tx.send(Msg::Accepted(s)).is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                eprintln!("glyph-guest-linuxd: accept: {e}");
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                    }
                })
                .map_err(|e| format!("accept thread: {e}"))?;
            Some(path.clone())
        }
        _ => None,
    };
    let control = match &cfg.control {
        Some(src) => {
            let ctl_tx = tx.clone();
            bind_and_spawn_accept(src, Arc::new(move |ev| ctl_tx.send(Msg::Ctl(ev)).is_ok()))?
        }
        None => None,
    };
    let ready = Ready {
        wayland_socket: host.socket_path().clone(),
        listen,
        control,
    };
    let mut d = Daemon {
        seat: Seat::new(cfg.remap_super_to_ctrl),
        cfg,
        host,
        tx,
        slots: BTreeMap::new(),
        by_key: HashMap::new(),
        popup_to_pane: HashMap::new(),
        client_cursors: HashMap::new(),
        last_host_clipboard: None,
        waiting: VecDeque::new(),
        spare: VecDeque::new(),
        next_id: 1,
        rotate: 0,
        output_scale_fp8: 256,
        start: Instant::now(),
        ctl: None,
        tracked_procs: HashSet::new(),
        mounted_overlays: Vec::new(),
        rosettad_pid: None,
        redial_after: BTreeMap::new(),
        use_pid1_reaper,
        shutdown_requested: false,
    };
    if !d.cfg.spawn.is_empty() {
        let child = spawn_app(&d.cfg, &d.cfg.spawn)?;
        if !d.use_pid1_reaper {
            // Standalone: reap our own child. In the VM, PID 1's reaper does.
            std::thread::spawn(move || {
                let mut child = child;
                if let Ok(status) = child.wait() {
                    eprintln!("glyph-guest-linuxd: app exited: {status}");
                }
            });
        }
    }
    on_ready(&ready);
    Ok(d.run_loop(&rx))
}

impl Daemon {
    fn run_loop(&mut self, rx: &Receiver<Msg>) -> StopReason {
        let mut timeout: Option<Duration> = None;
        loop {
            let first = match timeout {
                Some(t) => match rx.recv_timeout(t) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return StopReason::CompositorStopped,
                },
                None => match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return StopReason::CompositorStopped,
                },
            };
            let now = Instant::now();
            for m in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            {
                self.message(m, now);
                if self.shutdown_requested {
                    return StopReason::Shutdown;
                }
            }
            timeout = self.pump(now);
        }
    }

    fn time_ms(&self, now: Instant) -> u32 {
        // Wayland event times are a wrapping millisecond clock.
        (now.duration_since(self.start).as_millis() & u128::from(u32::MAX)) as u32
    }

    fn message(&mut self, m: Msg, now: Instant) {
        match m {
            Msg::Wayland => {
                for ev in self.host.drain_events() {
                    self.wayland(ev, now);
                }
            }
            Msg::Accepted(s) => match self.waiting.pop_front() {
                Some(id) => self.attach(id, s, now),
                None => self.spare.push_back(s),
            },
            Msg::Packet(sid, p) => {
                if let Some(id) = self.slot_of_stream(sid) {
                    self.packet(id, p, now);
                }
            }
            Msg::Ended(sid, why) => {
                if let Some(id) = self.slot_of_stream(sid) {
                    self.detach(id, &why);
                }
            }
            Msg::Ctl(ev) => self.ctl_event(ev, now),
            Msg::ProcExited { pid, code } => {
                if self.tracked_procs.remove(&pid) {
                    self.ctl_write(&CtlMessage::ProcExit { pid, code });
                }
            }
        }
    }

    fn ctl_event(&mut self, ev: CtlAcceptEvent, now: Instant) {
        match ev {
            CtlAcceptEvent::Connected(epoch, stream) => {
                if let Some((_, old)) = self.ctl.replace((epoch, stream)) {
                    old.shutdown_both();
                }
            }
            CtlAcceptEvent::Message(epoch, msg) => {
                if self.ctl.as_ref().is_none_or(|(e, _)| *e != epoch) {
                    return;
                }
                self.handle_ctl_message(msg, now);
            }
            CtlAcceptEvent::Disconnected(epoch, why) => {
                if self.ctl.as_ref().is_some_and(|(e, _)| *e == epoch) {
                    self.ctl = None;
                    eprintln!("glyph-guest-linuxd: control epoch {epoch} closed: {why}");
                }
            }
        }
    }

    fn ctl_write(&mut self, msg: &CtlMessage) {
        let Some((epoch, stream)) = self.ctl.as_mut() else {
            return;
        };
        let epoch = *epoch;
        if let Err(e) = write_message(stream, msg) {
            eprintln!("glyph-guest-linuxd: control epoch {epoch} write failed: {e}");
            if let Some((_, old)) = self.ctl.take() {
                old.shutdown_both();
            }
        }
    }

    fn guest_ready_msg(&self) -> CtlMessage {
        CtlMessage::GuestReady {
            guest_os: "linux".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            live_surfaces: self.slots.keys().copied().collect(),
        }
    }

    fn handle_ctl_message(&mut self, msg: CtlMessage, now: Instant) {
        match msg {
            CtlMessage::EpochHello {
                unix_ns,
                entropy,
                host_caps: _,
            } => {
                if self.cfg.apply_vm_system_ops {
                    apply_epoch_clock_and_entropy(unix_ns, &entropy);
                }
                // Re-dial detached streams on host-dialed sources (e.g. after VM restore or
                // host reconnect) and trigger a fresh full frame on every attached live pane.
                let live_ids: Vec<u64> = self.slots.keys().copied().collect();
                for id in live_ids {
                    let detached = self.slots.get(&id).is_some_and(|s| s.stream.is_none());
                    if detached
                        && matches!(
                            self.cfg.source,
                            StreamSource::Vsock { .. } | StreamSource::Connect(_)
                        )
                    {
                        match dial(&self.cfg.source) {
                            Ok(s) => self.attach(id, s, now),
                            Err(e) => {
                                eprintln!("glyph-guest-linuxd: re-dial pane {id}: {e}");
                                self.redial_after
                                    .insert(id, now + Duration::from_millis(250));
                            }
                        }
                    } else if let Some(slot) = self.slots.get_mut(&id) {
                        slot.pane.on_control(
                            &RemotePacket::RequestFull {
                                reason: "ctl".to_owned(),
                            },
                            now,
                        );
                    }
                }
                let ready = self.guest_ready_msg();
                self.ctl_write(&ready);
            }
            CtlMessage::MountOverlay { device, mountpoint } => {
                let res = if self.cfg.apply_vm_system_ops {
                    mount_overlay_ext4(&device, &mountpoint, &mut self.rosettad_pid)
                } else if device.is_empty() || mountpoint.is_empty() {
                    Err("mount_overlay requires non-empty device and mountpoint".to_owned())
                } else {
                    Ok(())
                };
                match res {
                    Ok(()) => {
                        if !self.mounted_overlays.iter().any(|m| m == &mountpoint) {
                            self.mounted_overlays.push(mountpoint);
                        }
                        let ready = self.guest_ready_msg();
                        self.ctl_write(&ready);
                    }
                    Err(message) => self.ctl_write(&CtlMessage::Error { message }),
                }
            }
            CtlMessage::Exec { argv, cwd, env } => {
                match spawn_app_with(&self.cfg, &argv, cwd.as_deref(), &env) {
                    Ok(mut child) => {
                        let pid = child.id();
                        self.tracked_procs.insert(pid);
                        if !self.use_pid1_reaper {
                            let tx = self.tx.clone();
                            let _ = std::thread::Builder::new()
                                .name(format!("guest-wait-{pid}"))
                                .spawn(move || {
                                    let code = match child.wait() {
                                        Ok(status) => {
                                            use std::os::unix::process::ExitStatusExt;
                                            status.code().unwrap_or_else(|| {
                                                status.signal().map_or(-1, |sig| 128 + sig)
                                            })
                                        }
                                        Err(_) => -1,
                                    };
                                    let _ = tx.send(Msg::ProcExited { pid, code });
                                });
                        }
                        self.ctl_write(&CtlMessage::ExecReply { pid });
                    }
                    Err(message) => self.ctl_write(&CtlMessage::Error { message }),
                }
            }
            CtlMessage::Kill { pid, signal } => {
                if !self.tracked_procs.contains(&pid) {
                    self.ctl_write(&CtlMessage::Error {
                        message: format!("refusing to signal untracked pid {pid}"),
                    });
                } else if let Err(message) = kill_pid(pid, signal) {
                    self.ctl_write(&CtlMessage::Error { message });
                }
            }
            CtlMessage::RequestFull { surface_id } => {
                if surface_id == 0 {
                    for slot in self.slots.values_mut() {
                        slot.pane.on_control(
                            &RemotePacket::RequestFull {
                                reason: "ctl".to_owned(),
                            },
                            now,
                        );
                    }
                } else if let Some(slot) = self.slots.get_mut(&surface_id) {
                    slot.pane.on_control(
                        &RemotePacket::RequestFull {
                            reason: "ctl".to_owned(),
                        },
                        now,
                    );
                } else {
                    self.ctl_write(&CtlMessage::Error {
                        message: format!("unknown surface_id {surface_id}"),
                    });
                }
            }
            CtlMessage::Ping { nonce } => self.ctl_write(&CtlMessage::Pong { nonce }),
            CtlMessage::Shutdown => {
                for slot in self.slots.values_mut() {
                    if let Some((_, mut s)) = slot.stream.take() {
                        let _ = write_packet(&mut s, &RemotePacket::Close);
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                }
                if self.cfg.apply_vm_system_ops {
                    let mut pids: Vec<u32> = self.tracked_procs.iter().copied().collect();
                    if let Some(rpid) = self.rosettad_pid.take() {
                        pids.push(rpid);
                    }
                    terminate_and_unmount_overlays(&pids, &self.mounted_overlays);
                }
                self.shutdown_requested = true;
            }
            other => self.ctl_write(&CtlMessage::Error {
                message: format!("unexpected host control message: {other:?}"),
            }),
        }
    }

    fn slot_of_stream(&self, sid: u64) -> Option<u64> {
        self.slots
            .iter()
            .find(|(_, s)| s.stream.as_ref().is_some_and(|(i, _)| *i == sid))
            .map(|(id, _)| *id)
    }

    fn wayland(&mut self, ev: WaylandEvent, now: Instant) {
        match ev {
            WaylandEvent::ToplevelNew {
                surface,
                title,
                app_id,
            } => self.new_pane(surface, title, app_id, now),
            WaylandEvent::ToplevelTitle { surface, title } => {
                if let Some(s) = self.pane_mut(surface) {
                    s.pane.title = title;
                }
            }
            WaylandEvent::ToplevelAppId { surface, app_id } => {
                if let Some(s) = self.pane_mut(surface) {
                    s.pane.app_id = app_id;
                }
            }
            WaylandEvent::CommitShm { surface, frame } => {
                if let Some(s) = self.pane_mut(surface) {
                    s.pane.on_frame(frame, now);
                } else if let Some(&pane_id) = self.popup_to_pane.get(&surface) {
                    let resized = self
                        .slots
                        .get_mut(&pane_id)
                        .and_then(|s| s.pane.on_popup_frame(surface, frame, now));
                    if let Some(overlay) = resized {
                        self.write(pane_id, &RemotePacket::UpsertOverlay { overlay });
                    }
                } else {
                    // Subsurfaces are not streamed yet: never stall their clients.
                    self.frame_done(surface, now);
                }
            }
            WaylandEvent::CommitDmabuf { surface, frame } => {
                // Not advertised; answer anything that arrives anyway.
                self.host.send(WaylandCommand::BufferDone {
                    surface,
                    buffer_id: frame.buffer_id,
                    commit_id: frame.commit_id,
                });
            }
            WaylandEvent::FrameRequested { surface } => {
                if let Some(s) = self.pane_mut(surface) {
                    s.pane.on_frame_requested();
                } else if let Some(&pane_id) = self.popup_to_pane.get(&surface) {
                    if let Some(s) = self.slots.get_mut(&pane_id) {
                        s.pane.on_popup_frame_requested(surface);
                    }
                } else {
                    self.frame_done(surface, now);
                }
            }
            WaylandEvent::AckConfigure { surface, .. } => {
                if let Some(s) = self.pane_mut(surface) {
                    s.pane.on_client_ack();
                }
            }
            WaylandEvent::ToplevelRequest { surface, action } => {
                // xdg-shell expects a configure in reply to a state request, even a no-op one.
                if matches!(
                    action,
                    ToplevelAction::Maximize(_)
                        | ToplevelAction::Fullscreen(_)
                        | ToplevelAction::Minimize
                ) {
                    if let Some(cmd) = self.pane_mut(surface).and_then(|s| s.pane.configure_cmd()) {
                        self.host.send(cmd);
                    }
                }
            }
            WaylandEvent::WindowGeometry {
                surface,
                x,
                y,
                width,
                height,
            } => {
                if let Some(pane_id) = self.pane_id_of_surface(surface) {
                    let updated = self
                        .slots
                        .get_mut(&pane_id)
                        .map(|s| s.pane.on_window_geometry(surface, x, y, width, height))
                        .unwrap_or_default();
                    for overlay in updated {
                        self.write(pane_id, &RemotePacket::UpsertOverlay { overlay });
                    }
                }
            }
            WaylandEvent::PopupNew {
                surface,
                parent,
                x,
                y,
                width,
                height,
                grab,
            } => {
                let Some(pane_id) = self.pane_id_of_surface(parent) else {
                    self.host.send(WaylandCommand::DismissPopup { surface });
                    return;
                };
                let placement = self.slots.get_mut(&pane_id).and_then(|s| {
                    s.pane
                        .popup_opened(surface, parent, (x, y, width, height), grab)
                });
                let Some(overlay) = placement else {
                    self.host.send(WaylandCommand::DismissPopup { surface });
                    return;
                };
                self.popup_to_pane.insert(surface, pane_id);
                self.write(pane_id, &RemotePacket::UpsertOverlay { overlay });
                if grab && self.focused_pane_id() == Some(pane_id) {
                    let cmds = self.seat.switch_keyboard_surface(surface);
                    self.send_all(cmds);
                }
            }
            WaylandEvent::PopupMoved {
                surface,
                x,
                y,
                width,
                height,
            } => {
                if let Some(&pane_id) = self.popup_to_pane.get(&surface) {
                    let updated = self
                        .slots
                        .get_mut(&pane_id)
                        .map(|s| s.pane.popup_moved(surface, (x, y, width, height)))
                        .unwrap_or_default();
                    for overlay in updated {
                        self.write(pane_id, &RemotePacket::UpsertOverlay { overlay });
                    }
                }
            }
            WaylandEvent::PopupClosed { surface } => {
                if let Some(pane_id) = self.popup_to_pane.remove(&surface) {
                    let had_focus = self.seat.focused().is_some_and(|f| {
                        f == surface || self.popup_to_pane.get(&f) == Some(&pane_id)
                    });
                    let (removed, fallback_kb) = match self.slots.get_mut(&pane_id) {
                        Some(s) => {
                            let rem = s.pane.popup_closed(surface);
                            let next = s.pane.topmost_grab_popup().unwrap_or(s.pane.key);
                            (rem, Some(next))
                        }
                        None => (Vec::new(), None),
                    };
                    let mut focus_was_closed = false;
                    for (k, ov_id) in removed {
                        self.popup_to_pane.remove(&k);
                        if self.seat.focused() == Some(k) {
                            focus_was_closed = true;
                        }
                        self.seat.surface_gone(k);
                        self.write(pane_id, &RemotePacket::RemoveOverlay { id: ov_id });
                    }
                    if had_focus && focus_was_closed {
                        if let Some(next_kb) = fallback_kb {
                            let cmds = self.seat.switch_keyboard_surface(next_kb);
                            self.send_all(cmds);
                        }
                    }
                }
            }
            WaylandEvent::CursorShape { client, shape } => {
                let cursor = PaneCursor::Shape {
                    shape: CursorShape::from_wayland_shape(shape),
                };
                self.update_client_cursor(client, cursor);
            }
            WaylandEvent::CursorSurface {
                client,
                hotspot,
                frame,
            } => {
                let cursor = match frame.and_then(|f| {
                    CursorImage::from_wayland_shm(
                        f.width,
                        f.height,
                        f.stride,
                        f.format == ShmFormat::Xrgb8888,
                        &f.data,
                        hotspot,
                        f.logical_size,
                        MAX_WIRE_CURSOR_DIM,
                    )
                }) {
                    Some(img) => PaneCursor::Image(img),
                    None => PaneCursor::Hidden,
                };
                self.update_client_cursor(client, cursor);
            }
            WaylandEvent::SelectionChanged { text } => {
                if text.is_empty() {
                    return;
                }
                let clamped = truncate_utf8_bytes(&text, MAX_INLINE_CLIPBOARD_BYTES);
                if clamped.is_empty() {
                    return;
                }
                if self.last_host_clipboard.as_deref() == Some(clamped) {
                    return;
                }
                // Clear the host-echo guard now that a guest client owns the selection: if
                // Stage's clipboard later changes and the user re-copies the same text in the
                // guest, it must still forward back to Stage.
                self.last_host_clipboard = None;
                if let Some(pane_id) = self.focused_pane_id() {
                    self.write(
                        pane_id,
                        &RemotePacket::SetClipboard {
                            text: clamped.to_owned(),
                            primary: false,
                        },
                    );
                }
            }
            WaylandEvent::ClientDisconnected { client } => {
                self.client_cursors.remove(&client);
            }
            WaylandEvent::ToplevelClosed { surface } => self.close_pane(surface),
            WaylandEvent::ClientError {
                client,
                pid,
                reason,
            } => {
                eprintln!(
                    "glyph-guest-linuxd: client {} (pid {pid:?}) dropped: {reason}",
                    client.0
                );
            }
            WaylandEvent::ToplevelLimits { .. }
            | WaylandEvent::SurfaceState { .. }
            | WaylandEvent::SubsurfaceTree { .. }
            | WaylandEvent::Mapped { .. }
            | WaylandEvent::Unmapped { .. }
            | WaylandEvent::ClientConnected { .. }
            | WaylandEvent::PointerConstraint { .. } => {}
        }
    }

    fn frame_done(&self, surface: SurfaceKey, now: Instant) {
        self.host.send(WaylandCommand::FrameDone {
            surface,
            time_ms: self.time_ms(now),
        });
    }

    fn pane_id_of_surface(&self, key: SurfaceKey) -> Option<u64> {
        self.by_key
            .get(&key)
            .copied()
            .or_else(|| self.popup_to_pane.get(&key).copied())
    }

    fn focused_pane_id(&self) -> Option<u64> {
        let focused = self.seat.focused()?;
        self.pane_id_of_surface(focused)
    }

    fn update_client_cursor(&mut self, client: ClientId, cursor: PaneCursor) {
        if self.client_cursors.get(&client) == Some(&cursor) {
            return;
        }
        self.client_cursors.insert(client, cursor.clone());
        let pane_ids: Vec<u64> = self
            .slots
            .iter()
            .filter(|(_, s)| s.pane.key.client == client && s.stream.is_some())
            .map(|(&id, _)| id)
            .collect();
        let pkt = RemotePacket::SetCursor { cursor };
        for id in pane_ids {
            self.write(id, &pkt);
        }
    }

    fn pane_mut(&mut self, key: SurfaceKey) -> Option<&mut Slot> {
        let id = *self.by_key.get(&key)?;
        self.slots.get_mut(&id)
    }

    fn new_pane(&mut self, key: SurfaceKey, title: String, app_id: String, now: Instant) {
        if let Some(s) = self.pane_mut(key) {
            s.pane.title = title;
            s.pane.app_id = app_id;
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let pane = Pane::new(key, title.clone(), app_id, self.cfg.inflight_window);
        self.slots.insert(id, Slot { pane, stream: None });
        self.by_key.insert(key, id);
        match self.cfg.source.clone() {
            StreamSource::Listen(path) => {
                match self.spare.pop_front() {
                    Some(s) => self.attach(id, s, now),
                    None => self.waiting.push_back(id),
                }
                if let Some(control) = self.cfg.announce.clone() {
                    let addr = format!("unix:{}", path.display());
                    std::thread::spawn(move || {
                        if let Err(e) = announce(&control, &addr, &title) {
                            eprintln!("glyph-guest-linuxd: announce {title:?}: {e}");
                        }
                    });
                }
            }
            source => match dial(&source) {
                Ok(s) => self.attach(id, s, now),
                Err(e) => {
                    eprintln!("glyph-guest-linuxd: stream for {title:?}: {e}");
                    self.redial_after
                        .insert(id, now + Duration::from_millis(250));
                }
            },
        }
    }

    fn attach(&mut self, id: u64, stream: UnixStream, now: Instant) {
        let sid = self.next_id;
        self.next_id += 1;
        let reader = match stream.try_clone() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("glyph-guest-linuxd: clone stream: {e}");
                return;
            }
        };
        let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("guest-stream-{sid}"))
            .spawn(move || {
                let mut reader = reader;
                loop {
                    match read_packet(&mut reader) {
                        Ok(p) => {
                            if tx.send(Msg::Packet(sid, p)).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Msg::Ended(sid, e));
                            return;
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("glyph-guest-linuxd: stream thread: {e}");
            return;
        }
        let (hello, client, overlays) = {
            let Some(slot) = self.slots.get_mut(&id) else {
                return;
            };
            self.redial_after.remove(&id);
            slot.stream = Some((sid, stream));
            slot.pane.attach(now);
            (
                slot.pane.hello(),
                slot.pane.key.client,
                slot.pane.overlay_placements(),
            )
        };
        self.write(id, &hello);
        if let Some(cursor) = self.client_cursors.get(&client).cloned() {
            self.write(id, &RemotePacket::SetCursor { cursor });
        }
        for overlay in overlays {
            self.write(id, &RemotePacket::UpsertOverlay { overlay });
        }
    }

    fn write(&mut self, id: u64, p: &RemotePacket) {
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        let Some((_, s)) = slot.stream.as_mut() else {
            return;
        };
        if let Err(e) = write_packet(s, p) {
            self.detach(id, &format!("write: {e}"));
        }
    }

    fn detach(&mut self, id: u64, why: &str) {
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        if let Some((_, s)) = slot.stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
            eprintln!(
                "glyph-guest-linuxd: {:?} stream ended: {why}",
                slot.pane.title
            );
        }
        slot.pane.detach();
        let owned = slot.pane.owned_surfaces();
        let grab_popup = slot.pane.oldest_grab_popup();
        // Stage may dial again (Listen) or we re-dial on a bounded backoff (Vsock/Connect).
        if matches!(self.cfg.source, StreamSource::Listen(_)) {
            if !self.waiting.contains(&id) {
                self.waiting.push_back(id);
            }
        } else {
            self.redial_after
                .insert(id, Instant::now() + Duration::from_millis(250));
        }
        if let Some(popup) = grab_popup {
            self.host
                .send(WaylandCommand::DismissPopup { surface: popup });
        }
        // Keys held through a lost stream must not latch.
        let cmds = self
            .seat
            .blur_if_owned(&owned, self.time_ms(Instant::now()));
        self.send_all(cmds);
    }

    fn close_pane(&mut self, key: SurfaceKey) {
        let Some(id) = self.by_key.remove(&key) else {
            return;
        };
        self.waiting.retain(|w| *w != id);
        self.redial_after.remove(&id);
        self.seat.surface_gone(key);
        if let Some(mut slot) = self.slots.remove(&id) {
            for pk in slot.pane.popup_keys() {
                self.popup_to_pane.remove(&pk);
                self.seat.surface_gone(pk);
            }
            if let Some((_, mut s)) = slot.stream.take() {
                let _ = write_packet(&mut s, &RemotePacket::Close);
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn send_all(&mut self, cmds: Vec<WaylandCommand>) {
        let focus_changed = cmds.iter().any(|c| {
            matches!(
                c,
                WaylandCommand::KeyboardFocus { .. } | WaylandCommand::KeyboardLeave { .. }
            )
        });
        for c in cmds {
            self.host.send(c);
        }
        if focus_changed {
            // xdg `activated` follows the pane whose toplevel (or grabbing popup) holds focus.
            let focused_pane = self.focused_pane_id();
            let cmds: Vec<WaylandCommand> = self
                .slots
                .iter_mut()
                .filter_map(|(&pane_id, s)| s.pane.set_activated(focused_pane == Some(pane_id)))
                .collect();
            for c in cmds {
                self.host.send(c);
            }
        }
    }

    fn packet(&mut self, id: u64, p: RemotePacket, now: Instant) {
        let t = self.time_ms(now);
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        let key = slot.pane.key;
        match p {
            RemotePacket::Configure {
                serial,
                width,
                height,
                scale_fp8,
            } => {
                let cmd = slot
                    .pane
                    .on_stage_configure(serial, width, height, scale_fp8);
                let scale = slot.pane.stage_scale_fp8().unwrap_or(256);
                if scale != self.output_scale_fp8 {
                    // One output scale for the guest: the last pane Stage configured sets it.
                    self.output_scale_fp8 = scale;
                    self.host.send(WaylandCommand::SetOutputScale {
                        scale: f64::from(scale) / 256.0,
                    });
                }
                if let Some(cmd) = cmd {
                    self.host.send(cmd);
                }
            }
            RemotePacket::Focus { focused } => {
                if focused {
                    let target = slot.pane.topmost_grab_popup().unwrap_or(key);
                    let cmds = self.seat.focus(target, true, t);
                    self.send_all(cmds);
                } else {
                    let owned = slot.pane.owned_surfaces();
                    if let Some(popup) = slot.pane.oldest_grab_popup() {
                        self.host
                            .send(WaylandCommand::DismissPopup { surface: popup });
                    }
                    let cmds = self.seat.blur_if_owned(&owned, t);
                    self.send_all(cmds);
                }
            }
            RemotePacket::Input { event } => {
                let owned = slot.pane.owned_surfaces();
                let target = match &event {
                    SurfaceInput::PointerMotion { x, y, .. }
                    | SurfaceInput::PointerButton { x, y, .. }
                    | SurfaceInput::Scroll { x, y, .. } => slot.pane.pointer_target_at(*x, *y),
                    _ => (key, 0.0, 0.0, false),
                };
                let grab_popup = slot.pane.oldest_grab_popup();
                let cmds = self
                    .seat
                    .input_routed(key, &owned, target, grab_popup, event, t);
                self.send_all(cmds);
            }
            RemotePacket::SetClipboard { text, primary } => {
                if !primary && !text.is_empty() {
                    let clamped = truncate_utf8_bytes(&text, MAX_INLINE_CLIPBOARD_BYTES);
                    if !clamped.is_empty() {
                        self.last_host_clipboard = Some(clamped.to_owned());
                        self.host.send(WaylandCommand::SetSelection {
                            text: clamped.to_owned(),
                        });
                    }
                }
            }
            RemotePacket::DismissOverlays => {
                if let Some(popup) = slot.pane.oldest_grab_popup() {
                    self.host
                        .send(WaylandCommand::DismissPopup { surface: popup });
                }
            }
            RemotePacket::Visibility { visible } => {
                if !visible {
                    if let Some(popup) = slot.pane.oldest_grab_popup() {
                        self.host
                            .send(WaylandCommand::DismissPopup { surface: popup });
                    }
                }
                slot.pane.on_control(&p, now);
            }
            RemotePacket::BatchAck { .. }
            | RemotePacket::SetPace { .. }
            | RemotePacket::RequestFull { .. } => slot.pane.on_control(&p, now),
            RemotePacket::Ping { nonce } => self.write(id, &RemotePacket::Pong { nonce }),
            RemotePacket::Close => self
                .host
                .send(WaylandCommand::CloseToplevel { surface: key }),
            RemotePacket::Hello { .. }
            | RemotePacket::TileBatch(_)
            | RemotePacket::Pong { .. }
            | RemotePacket::SetCursor { .. }
            | RemotePacket::UpsertOverlay { .. }
            | RemotePacket::RemoveOverlay { .. } => {}
        }
    }

    /// Emit at most one batch per pane (rotating the starting pane), answer due frame
    /// callbacks, and return how long until a paced pane can emit.
    fn pump(&mut self, now: Instant) -> Option<Duration> {
        let mut wait: Option<Duration> = None;
        if !self.redial_after.is_empty() {
            let due: Vec<u64> = self
                .redial_after
                .iter()
                .filter_map(|(&id, &at)| (at <= now).then_some(id))
                .collect();
            for id in due {
                self.redial_after.remove(&id);
                if self.slots.get(&id).is_some_and(|s| s.stream.is_none()) {
                    match dial(&self.cfg.source) {
                        Ok(s) => self.attach(id, s, now),
                        Err(_) => {
                            self.redial_after
                                .insert(id, now + Duration::from_millis(500));
                        }
                    }
                }
            }
            for &at in self.redial_after.values() {
                let d = at
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1));
                wait = Some(wait.map_or(d, |w| w.min(d)));
            }
        }
        let ids: Vec<u64> = self.slots.keys().copied().collect();
        if ids.is_empty() {
            return wait;
        }
        self.rotate = self.rotate.wrapping_add(1);
        let start = self.rotate % ids.len();
        for &id in ids[start..].iter().chain(&ids[..start]) {
            let Some(slot) = self.slots.get_mut(&id) else {
                continue;
            };
            if slot.stream.is_none() {
                continue;
            }
            match slot.pane.try_emit(now) {
                Ok(Some(batch)) => self.write(id, &RemotePacket::TileBatch(batch)),
                Ok(None) => {}
                Err(e) => eprintln!("glyph-guest-linuxd: {:?}: {e}", slot.pane.title),
            }
            let done_surfaces = self
                .slots
                .get_mut(&id)
                .map(|s| s.pane.take_frame_done_surfaces())
                .unwrap_or_default();
            for surf in done_surfaces {
                self.frame_done(surf, now);
            }
            if let Some(hz) = self.slots.get(&id).and_then(|s| s.pane.paced()) {
                let d = Duration::from_millis((1000 / u64::from(hz)).max(1));
                wait = Some(wait.map_or(d, |w| w.min(d)));
            }
        }
        wait
    }
}
