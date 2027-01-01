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
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_port::remote::{read_packet, write_packet, RemotePacket};
use glyph_wayland::{
    SurfaceKey, ToplevelAction, WaylandCommand, WaylandConfig, WaylandEvent, WaylandHost,
};

use crate::input::Seat;
use crate::pane::Pane;
use crate::transport::{announce, bind_listener, dial, StreamSource, STREAM_WRITE_TIMEOUT};

/// Everything the daemon needs, from flags (standalone) or the VM's fixed layout.
#[derive(Clone, Debug)]
pub struct Config {
    /// Directory of the Wayland socket (exported to apps as `XDG_RUNTIME_DIR`).
    pub runtime_dir: PathBuf,
    /// Wayland socket name (`WAYLAND_DISPLAY`).
    pub socket_name: String,
    pub source: StreamSource,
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
}

enum Msg {
    Wayland,
    Accepted(UnixStream),
    Packet(u64, RemotePacket),
    Ended(u64, String),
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
    /// Panes waiting for a connection on the listening socket, oldest first.
    waiting: VecDeque<u64>,
    /// Accepted connections with no pane waiting yet.
    spare: VecDeque<UnixStream>,
    next_id: u64,
    rotate: usize,
    output_scale_fp8: u16,
    start: Instant,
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
    let (prog, args) = argv.split_first().ok_or("empty app argv")?;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .envs(app_env(&cfg.runtime_dir, &cfg.socket_name));
    if let Some((uid, gid)) = cfg.spawn_as {
        use std::os::unix::process::CommandExt;
        cmd.uid(uid).gid(gid);
    }
    cmd.spawn().map_err(|e| format!("spawn {prog}: {e}"))
}

/// Run the daemon until the compositor stops. `on_ready` runs once everything is bound.
///
/// # Errors
/// When the compositor or the listening socket cannot start.
pub fn run(cfg: Config, on_ready: impl FnOnce(&Ready)) -> Result<(), String> {
    let (tx, rx) = channel();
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
                            Err(e) => eprintln!("glyph-guest-linuxd: accept: {e}"),
                        }
                    }
                })
                .map_err(|e| format!("accept thread: {e}"))?;
            Some(path.clone())
        }
        _ => None,
    };
    let ready = Ready {
        wayland_socket: host.socket_path().clone(),
        listen,
    };
    let mut d = Daemon {
        seat: Seat::new(cfg.remap_super_to_ctrl),
        cfg,
        host,
        tx,
        slots: BTreeMap::new(),
        by_key: HashMap::new(),
        waiting: VecDeque::new(),
        spare: VecDeque::new(),
        next_id: 1,
        rotate: 0,
        output_scale_fp8: 256,
        start: Instant::now(),
    };
    if !d.cfg.spawn.is_empty() {
        let child = spawn_app(&d.cfg, &d.cfg.spawn)?;
        if d.cfg.spawn_as.is_none() {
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
    d.run_loop(&rx);
    Ok(())
}

impl Daemon {
    fn run_loop(&mut self, rx: &Receiver<Msg>) {
        let mut timeout: Option<Duration> = None;
        loop {
            let first = match timeout {
                Some(t) => match rx.recv_timeout(t) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return,
                },
            };
            let now = Instant::now();
            for m in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            {
                self.message(m, now);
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
            WaylandEvent::CommitShm { surface, frame } => match self.pane_mut(surface) {
                Some(s) => s.pane.on_frame(frame, now),
                // Popups and subsurfaces are not streamed yet: never stall their clients.
                None => self.frame_done(surface, now),
            },
            WaylandEvent::CommitDmabuf { surface, frame } => {
                // Not advertised; answer anything that arrives anyway.
                self.host.send(WaylandCommand::BufferDone {
                    surface,
                    buffer_id: frame.buffer_id,
                    commit_id: frame.commit_id,
                });
            }
            WaylandEvent::FrameRequested { surface } => match self.pane_mut(surface) {
                Some(s) => s.pane.on_frame_requested(),
                None => self.frame_done(surface, now),
            },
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
            // Clipboard out, cursors, popups and subsurface trees travel in later milestones.
            WaylandEvent::ToplevelLimits { .. }
            | WaylandEvent::SurfaceState { .. }
            | WaylandEvent::PopupNew { .. }
            | WaylandEvent::PopupMoved { .. }
            | WaylandEvent::PopupClosed { .. }
            | WaylandEvent::SubsurfaceTree { .. }
            | WaylandEvent::CursorShape { .. }
            | WaylandEvent::CursorSurface { .. }
            | WaylandEvent::WindowGeometry { .. }
            | WaylandEvent::Mapped { .. }
            | WaylandEvent::Unmapped { .. }
            | WaylandEvent::ClientConnected { .. }
            | WaylandEvent::ClientDisconnected { .. }
            | WaylandEvent::SelectionChanged { .. } => {}
        }
    }

    fn frame_done(&self, surface: SurfaceKey, now: Instant) {
        self.host.send(WaylandCommand::FrameDone {
            surface,
            time_ms: self.time_ms(now),
        });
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
                Err(e) => eprintln!("glyph-guest-linuxd: stream for {title:?}: {e}"),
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
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        slot.stream = Some((sid, stream));
        slot.pane.attach(now);
        let hello = slot.pane.hello();
        self.write(id, &hello);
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
        let key = slot.pane.key;
        // Stage may dial again (after a restart, say); the pane keeps its place.
        if matches!(self.cfg.source, StreamSource::Listen(_)) && !self.waiting.contains(&id) {
            self.waiting.push_back(id);
        }
        // Keys held through a lost stream must not latch.
        let cmds = self.seat.focus(key, false, self.time_ms(Instant::now()));
        self.send_all(cmds);
    }

    fn close_pane(&mut self, key: SurfaceKey) {
        let Some(id) = self.by_key.remove(&key) else {
            return;
        };
        self.waiting.retain(|w| *w != id);
        self.seat.surface_gone(key);
        if let Some(mut slot) = self.slots.remove(&id) {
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
            // xdg `activated` follows the seat's keyboard focus.
            let focused = self.seat.focused();
            let cmds: Vec<WaylandCommand> = self
                .slots
                .values_mut()
                .filter_map(|s| s.pane.set_activated(focused == Some(s.pane.key)))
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
                let cmds = self.seat.focus(key, focused, t);
                self.send_all(cmds);
            }
            RemotePacket::Input { event } => {
                let cmds = self.seat.input(key, event, t);
                self.send_all(cmds);
            }
            RemotePacket::BatchAck { .. }
            | RemotePacket::Visibility { .. }
            | RemotePacket::SetPace { .. }
            | RemotePacket::RequestFull { .. } => slot.pane.on_control(&p, now),
            RemotePacket::Ping { nonce } => self.write(id, &RemotePacket::Pong { nonce }),
            RemotePacket::Close => self
                .host
                .send(WaylandCommand::CloseToplevel { surface: key }),
            RemotePacket::Hello { .. } | RemotePacket::TileBatch(_) | RemotePacket::Pong { .. } => {
            }
        }
    }

    /// Emit at most one batch per pane (rotating the starting pane), answer due frame
    /// callbacks, and return how long until a paced pane can emit.
    fn pump(&mut self, now: Instant) -> Option<Duration> {
        let ids: Vec<u64> = self.slots.keys().copied().collect();
        if ids.is_empty() {
            return None;
        }
        self.rotate = self.rotate.wrapping_add(1);
        let start = self.rotate % ids.len();
        let mut wait: Option<Duration> = None;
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
            let Some(slot) = self.slots.get_mut(&id) else {
                continue;
            };
            if slot.pane.take_frame_done() {
                let key = slot.pane.key;
                self.frame_done(key, now);
            }
            if let Some(hz) = self.slots.get(&id).and_then(|s| s.pane.paced()) {
                let d = Duration::from_millis((1000 / u64::from(hz)).max(1));
                wait = Some(wait.map_or(d, |w| w.min(d)));
            }
        }
        wait
    }
}
