//! The server on its own thread, behind the crate's public [`crate::WaylandHost`]. The host (UI)
//! thread sends [`WaylandCommand`]s and drains [`WaylandEvent`]s, so a stalling or flooding client
//! can never block the host's frame loop.
//!
//! This module is the one translation seam between the compositor's internal `UiEvent`s and the
//! public contract: it announces a toplevel only at its first commit (so `ToplevelNew` carries the
//! title and app id the client set before it), forwards frames and map state for announced
//! toplevels only, and turns a client's clipboard into `SelectionChanged`.
use super::compositor::{
    xdg, Board, BufferUpdate, Compositor, Frame, OutputInfo, SurfKey, UiEvent,
};
use super::server::{Server, Waker};
use super::shm;
use crate::{
    ClientId, ShmFormat, ShmFrame, SurfaceKey, WaylandCommand, WaylandConfig, WaylandEvent,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

/// Maximum queued non-frame control events before oldest non-lifecycle events are trimmed.
const MAX_QUEUED_CONTROL_EVENTS: usize = 4096;

enum QueuedEvent {
    Event(WaylandEvent),
    FrameSlot(SurfaceKey),
}

/// Ordered event queue with latest-frame-wins coalescing per surface (bounds memory at O(surfaces)).
#[derive(Default)]
struct EventQueue {
    items: VecDeque<QueuedEvent>,
    frames: HashMap<SurfaceKey, ShmFrame>,
}

impl EventQueue {
    fn push_event(&mut self, ev: WaylandEvent) {
        if let WaylandEvent::CommitShm { surface, frame } = ev {
            let had_pending = self.frames.insert(surface, frame).is_some();
            if had_pending {
                // Move FrameSlot to the back so intervening WindowGeometry/Meta events stay ahead of the newer frame.
                self.items
                    .retain(|item| !matches!(item, QueuedEvent::FrameSlot(s) if *s == surface));
            }
            self.items.push_back(QueuedEvent::FrameSlot(surface));
            return;
        }
        if let WaylandEvent::ToplevelClosed { surface } = &ev {
            self.frames.remove(surface);
        }
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            // Preserve lifecycle events when trimming; drop earliest FrameRequested/Title churn.
            if let Some(pos) = self.items.iter().position(|item| {
                matches!(
                    item,
                    QueuedEvent::Event(
                        WaylandEvent::FrameRequested { .. }
                            | WaylandEvent::ToplevelTitle { .. }
                            | WaylandEvent::WindowGeometry { .. }
                            | WaylandEvent::AckConfigure { .. }
                    )
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedEvent::Event(ev));
    }

    fn drain(&mut self) -> Vec<WaylandEvent> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedEvent::Event(ev) => out.push(ev),
                QueuedEvent::FrameSlot(surface) => {
                    if let Some(frame) = self.frames.remove(&surface) {
                        out.push(WaylandEvent::CommitShm { surface, frame });
                    }
                }
            }
        }
        out
    }
}

/// What reaches the server thread: host commands, selection text read by a helper thread, and
/// the shutdown request from `Drop`.
enum Cmd {
    Host(WaylandCommand),
    SelectionRead {
        board: Board,
        generation: u64,
        text: String,
    },
    Shutdown,
}

/// The running server thread and the channels to it.
pub(crate) struct ServerThread {
    socket_path: PathBuf,
    tx: Sender<Cmd>,
    waker: Waker,
    events: Arc<Mutex<EventQueue>>,
    join: Option<JoinHandle<()>>,
}

fn clamp_i32(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

impl ServerThread {
    /// Binds `<dir>/<name>` on the calling thread (so bind errors come back here), then runs the
    /// server on its own thread. `wake` runs on the server thread after each batch of new events.
    pub(crate) fn spawn(
        dir: &Path,
        name: &str,
        config: &WaylandConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<Self> {
        let mut srv = Server::new()?;
        srv.listen(dir, name)?;
        let socket_path = dir.join(name);
        let output = OutputInfo {
            width: clamp_i32(config.output_size.0.max(1)),
            height: clamp_i32(config.output_size.1.max(1)),
            ..OutputInfo::default()
        };
        let mut comp = Compositor::new(&mut srv.core, output, &crate::xkb::US)?;
        // No client is connected yet: this only sets the advertised scale.
        comp.set_scale(&mut srv.core, f64::from(config.output_scale.max(1)));
        let waker = srv.waker()?;
        let (tx, rx) = channel::<Cmd>();
        // Client selections are read off the server thread; the text comes back as a command.
        let (read_tx, read_waker) = (tx.clone(), srv.waker()?);
        comp.set_selection_reader(Arc::new(move |board, generation, text| {
            if read_tx
                .send(Cmd::SelectionRead {
                    board,
                    generation,
                    text,
                })
                .is_ok()
            {
                read_waker.wake();
            }
        }));
        let events = Arc::new(Mutex::new(EventQueue::default()));
        let events_bg = Arc::clone(&events);
        let join = std::thread::Builder::new()
            .name("glyph-wayland".into())
            .spawn(move || run(srv, comp, &rx, &events_bg, &*wake))?;
        Ok(Self {
            socket_path,
            tx,
            waker,
            events,
            join: Some(join),
        })
    }

    pub(crate) fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    pub(crate) fn send(&self, cmd: WaylandCommand) {
        if self.tx.send(Cmd::Host(cmd)).is_ok() {
            self.waker.wake();
        }
    }

    pub(crate) fn drain(&self) -> Vec<WaylandEvent> {
        let mut q = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        q.drain()
    }
}

impl Drop for ServerThread {
    fn drop(&mut self) {
        if self.tx.send(Cmd::Shutdown).is_ok() {
            self.waker.wake();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// The server loop: every wait is on epoll (client sockets, the listener and the wake eventfd),
/// with no timeout. Dropping `srv` at the end removes the socket file.
fn run(
    mut srv: Server,
    mut comp: Compositor,
    rx: &Receiver<Cmd>,
    events: &Mutex<EventQueue>,
    wake: &(dyn Fn() + Send + Sync),
) {
    let mut tr = Translate::default();
    // An epoll failure ends the thread; the host then sees no further events.
    'run: while let Ok(woken) = srv.run_once(&mut comp, -1) {
        if woken {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Host(c) => apply(&mut srv, &mut comp, c),
                    Cmd::SelectionRead {
                        board,
                        generation,
                        text,
                    } => {
                        comp.selection_read(&mut srv.core, board, generation, text);
                    }
                    Cmd::Shutdown => break 'run,
                }
            }
            srv.settle(&mut comp);
        }
        // A killed client's objects and the client itself are reported through `destroyed` and
        // `client_gone`; the reason text has no public event.
        srv.core.killed.clear();
        let mut out = Vec::new();
        for e in comp.take_events() {
            tr.event(e, &mut out);
        }
        if !out.is_empty() {
            {
                let mut q = events.lock().unwrap_or_else(PoisonError::into_inner);
                for e in out {
                    q.push_event(e);
                }
            }
            wake();
        }
    }
}

fn surf(k: SurfaceKey) -> SurfKey {
    (k.client.0, k.object_id)
}
fn key(k: SurfKey) -> SurfaceKey {
    SurfaceKey {
        client: ClientId(k.0),
        object_id: k.1,
    }
}

/// Applies one host command to the compositor.
fn apply(srv: &mut Server, comp: &mut Compositor, cmd: WaylandCommand) {
    let core = &mut srv.core;
    let focused = |comp: &Compositor, k: SurfKey| comp.input.pointer_focus == Some(k);
    match cmd {
        WaylandCommand::ConfigureToplevel {
            surface,
            width,
            height,
            activated,
            maximized,
            fullscreen,
            resizing,
        } => {
            let states: Vec<u32> = [
                (maximized, xdg::STATE_MAXIMIZED),
                (fullscreen, xdg::STATE_FULLSCREEN),
                (resizing, xdg::STATE_RESIZING),
                (activated, xdg::STATE_ACTIVATED),
            ]
            .into_iter()
            .filter_map(|(on, s)| on.then_some(s))
            .collect();
            comp.configure_toplevel(
                core,
                surf(surface),
                clamp_i32(width),
                clamp_i32(height),
                &states,
            );
        }
        WaylandCommand::CloseToplevel { surface } => comp.close_toplevel(core, surf(surface)),
        WaylandCommand::KeyboardFocus { surface } => match surface.map(surf) {
            Some(k) if comp.has_live_toplevel(core, k) => comp.keyboard_focus(core, Some(k)),
            Some(_) => {}
            None => comp.keyboard_focus(core, None),
        },
        WaylandCommand::KeyboardLeave { surface } => {
            if comp.input.kb_focus == Some(surf(surface)) {
                comp.keyboard_focus(core, None);
            }
        }
        WaylandCommand::ReleaseAllKeys { time_ms } => comp.release_all_keys(core, time_ms),
        WaylandCommand::Key {
            evdev_keycode,
            pressed,
            time_ms,
        } => {
            // evdev codes are below 0x300; anything wider is not a key.
            if let Ok(code) = u16::try_from(evdev_keycode) {
                comp.key(core, time_ms, code, pressed);
            }
        }
        WaylandCommand::PointerEnter { surface, x, y } => {
            let k = surf(surface);
            if comp.has_live_toplevel(core, k) {
                comp.pointer_enter(core, k, x, y);
            }
        }
        WaylandCommand::PointerLeave { surface } => {
            if focused(comp, surf(surface)) {
                comp.pointer_leave(core);
            }
        }
        WaylandCommand::PointerMotion {
            surface,
            x,
            y,
            time_ms,
        } => {
            let k = surf(surface);
            if !comp.has_live_toplevel(core, k) {
                return;
            }
            if focused(comp, k) {
                comp.pointer_motion(core, time_ms, x, y);
            } else {
                // Motion over a surface the pointer is not on yet is an enter at that point.
                comp.pointer_enter(core, k, x, y);
            }
        }
        WaylandCommand::PointerButton {
            surface,
            linux_button,
            pressed,
            time_ms,
        } => {
            let k = surf(surface);
            if focused(comp, k) && comp.has_live_toplevel(core, k) {
                comp.pointer_button(core, time_ms, linux_button, pressed);
            }
        }
        WaylandCommand::PointerAxis {
            surface,
            dx,
            dy,
            time_ms,
        } => {
            let k = surf(surface);
            if focused(comp, k) && comp.has_live_toplevel(core, k) {
                comp.pointer_scroll(core, time_ms, dx, dy);
            }
        }
        WaylandCommand::PointerWheel {
            surface,
            dx_steps,
            dy_steps,
            time_ms,
        } => {
            let k = surf(surface);
            if focused(comp, k) && comp.has_live_toplevel(core, k) {
                comp.pointer_wheel(core, time_ms, dx_steps, dy_steps);
            }
        }
        WaylandCommand::FrameDone { surface, time_ms } => {
            comp.frame_done(core, surf(surface), time_ms)
        }
        WaylandCommand::SetOutputSize {
            width,
            height,
            scale,
        } => {
            comp.set_output_size(core, clamp_i32(width), clamp_i32(height));
            if scale >= 1 {
                comp.set_scale(core, f64::from(scale));
            }
        }
        WaylandCommand::SetSelection { text } => {
            comp.set_host_selection(core, Board::Clipboard, text)
        }
    }
}

/// Converts a committed shm frame to the public form (formats are limited to the two advertised).
fn shm_frame(f: Frame) -> Option<ShmFrame> {
    let format = match f.format {
        shm::ARGB8888 => ShmFormat::Argb8888,
        shm::XRGB8888 => ShmFormat::Xrgb8888,
        _ => return None,
    };
    Some(ShmFrame {
        width: f.width,
        height: f.height,
        stride: f.width * 4,
        format,
        data: f.data,
    })
}

#[derive(Default)]
struct Toplevel {
    announced: bool,
    mapped: bool,
    title: String,
    app_id: String,
    pending_geometry: Option<super::compositor::Rect>,
}

/// Per-toplevel state of the event translation (see the module docs).
#[derive(Default)]
struct Translate {
    tops: HashMap<SurfKey, Toplevel>,
}

impl Translate {
    fn closed(&mut self, k: SurfKey, out: &mut Vec<WaylandEvent>) {
        if let Some(t) = self.tops.remove(&k) {
            if t.announced {
                if t.mapped {
                    out.push(WaylandEvent::Unmapped { surface: key(k) });
                }
                out.push(WaylandEvent::ToplevelClosed { surface: key(k) });
            }
        }
    }

    fn event(&mut self, e: UiEvent, out: &mut Vec<WaylandEvent>) {
        match e {
            UiEvent::ToplevelNew { surface } => {
                self.tops.insert(surface, Toplevel::default());
            }
            UiEvent::ToplevelTitle { surface, title } => {
                if let Some(t) = self.tops.get_mut(&surface) {
                    if t.announced {
                        out.push(WaylandEvent::ToplevelTitle {
                            surface: key(surface),
                            title: title.clone(),
                        });
                    }
                    t.title = title;
                }
            }
            UiEvent::ToplevelAppId { surface, app_id } => {
                if let Some(t) = self.tops.get_mut(&surface) {
                    if t.announced {
                        out.push(WaylandEvent::ToplevelAppId {
                            surface: key(surface),
                            app_id: app_id.clone(),
                        });
                    }
                    t.app_id = app_id;
                }
            }
            UiEvent::WindowGeometry { surface, rect } => {
                if let Some(t) = self.tops.get_mut(&surface) {
                    if rect.w > 0 && rect.h > 0 {
                        if t.announced {
                            out.push(WaylandEvent::WindowGeometry {
                                surface: key(surface),
                                x: rect.x,
                                y: rect.y,
                                width: rect.w as u32,
                                height: rect.h as u32,
                            });
                        } else {
                            t.pending_geometry = Some(rect);
                        }
                    }
                }
            }
            UiEvent::AckConfigure { surface, serial } => {
                if self.tops.get(&surface).is_some_and(|t| t.announced) {
                    out.push(WaylandEvent::AckConfigure {
                        surface: key(surface),
                        serial,
                    });
                }
            }
            UiEvent::Commit {
                surface,
                root_surface,
                buffer,
                has_frame_callbacks,
                ..
            } => {
                let Some(t) = self.tops.get_mut(&surface) else {
                    // Subsurface frame-callback-only commit wakes its parent toplevel.
                    if has_frame_callbacks
                        && self.tops.get(&root_surface).is_some_and(|rt| rt.announced)
                    {
                        out.push(WaylandEvent::FrameRequested {
                            surface: key(root_surface),
                        });
                    }
                    return;
                };
                if !t.announced {
                    t.announced = true;
                    out.push(WaylandEvent::ToplevelNew {
                        surface: key(surface),
                        title: t.title.clone(),
                        app_id: t.app_id.clone(),
                    });
                    if let Some(rect) = t.pending_geometry.take() {
                        out.push(WaylandEvent::WindowGeometry {
                            surface: key(surface),
                            x: rect.x,
                            y: rect.y,
                            width: rect.w as u32,
                            height: rect.h as u32,
                        });
                    }
                }
                match buffer {
                    BufferUpdate::Attach(f) => {
                        if let Some(frame) = shm_frame(f) {
                            out.push(WaylandEvent::CommitShm {
                                surface: key(surface),
                                frame,
                            });
                        }
                    }
                    BufferUpdate::Keep | BufferUpdate::Detach => {
                        if has_frame_callbacks {
                            out.push(WaylandEvent::FrameRequested {
                                surface: key(surface),
                            });
                        }
                    }
                }
            }
            UiEvent::ToplevelLimits { surface, min, max } => {
                if self.tops.get(&surface).is_some_and(|t| t.announced) {
                    let size =
                        |v: (i32, i32)| (v.0.max(0).unsigned_abs(), v.1.max(0).unsigned_abs());
                    out.push(WaylandEvent::ToplevelLimits {
                        surface: key(surface),
                        min_size: size(min),
                        max_size: size(max),
                    });
                }
            }
            UiEvent::Mapped { surface } => {
                if let Some(t) = self.tops.get_mut(&surface) {
                    if t.announced && !t.mapped {
                        t.mapped = true;
                        out.push(WaylandEvent::Mapped {
                            surface: key(surface),
                        });
                    }
                }
            }
            UiEvent::Unmapped { surface } => {
                if let Some(t) = self.tops.get_mut(&surface) {
                    if t.announced && t.mapped {
                        t.mapped = false;
                        out.push(WaylandEvent::Unmapped {
                            surface: key(surface),
                        });
                    }
                }
            }
            UiEvent::ToplevelGone { surface } | UiEvent::SurfaceGone { surface } => {
                self.closed(surface, out)
            }
            UiEvent::ClientGone(c) => {
                let gone: Vec<SurfKey> = self.tops.keys().copied().filter(|k| k.0 == c).collect();
                for k in gone {
                    self.closed(k, out);
                }
                out.push(WaylandEvent::ClientDisconnected {
                    client: ClientId(c),
                });
            }
            UiEvent::Selection {
                board: Board::Clipboard,
                text,
            } => out.push(WaylandEvent::SelectionChanged { text }),
            _ => {}
        }
    }
}
