//! The server on its own thread, behind the crate's public [`crate::WaylandHost`]. The host (UI)
//! thread sends [`WaylandCommand`]s and drains [`WaylandEvent`]s, so a stalling or flooding client
//! can never block the host's frame loop.
//!
//! This module is the one translation seam between the compositor's internal `UiEvent`s and the
//! public contract: it announces a toplevel only at its first commit (so `ToplevelNew` carries the
//! title and app id the client set before it), forwards frames for announced toplevels, mapped
//! popups and the subsurfaces of either (each keyed by its own surface), and turns a client's
//! clipboard into `SelectionChanged`, its cursor shape into `CursorShape` and its custom cursor
//! surface (`wl_pointer.set_cursor`) into `CursorSurface`. Each `wl_shm` frame carries its damage
//! (`super::damage`): narrowed by row hashes here, unioned in [`EventQueue`] when a newer frame
//! replaces an undrained one. Each frame carries
//! the commit's viewport state and input region ([`Meta`]); a buffer-less commit that changes them
//! on a surface whose frames reach the host becomes `SurfaceState`. A held subsurface buffer keeps
//! the meta of its latest commit, and a DMA-BUF commit gated on its fence is held whole (meta
//! included) by `Compositor::take_events`.
//!
//! Every DMA-BUF commit is answered exactly once with `Compositor::buffer_done`: by the host's
//! [`WaylandCommand::BufferDone`], or here when the frame never reaches the host (superseded in
//! the [`EventQueue`] before a drain, its surface closed, or no host-visible surface).
use super::compositor::{
    dmabuf::{DmabufCommit, Gate},
    xdg, Board, BufferUpdate, Compositor, Frame, OutputInfo, Rect, SurfKey, ToplevelRequest,
    UiEvent,
};
use super::damage::{self, RowHashes};
use super::server::{Server, Waker};
use super::shm;
use crate::{
    ClientId, DamageRect, DmabufFrame, InputRegionOp, ShmFormat, ShmFrame, SurfaceKey,
    ToplevelAction, WaylandCommand, WaylandConfig, WaylandEvent,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

/// Maximum queued non-frame control events before oldest non-lifecycle events are trimmed.
const MAX_QUEUED_CONTROL_EVENTS: usize = 4096;

/// Re-check interval for an explicit acquire point when the kernel has no syncobj eventfd
/// (before Linux 6.6) and so nothing to wait on but the clock.
const GATE_RETRY_MS: i32 = 4;

/// Largest role-less `wl_shm` buffer (either side, px) kept as a would-be cursor image.
const MAX_CURSOR_DIM: u32 = 512;

/// `DRM_FORMAT_XRGB8888` (`XR24`) and `DRM_FORMAT_XBGR8888` (`XB24`): alpha is ignored.
const DRM_OPAQUE_FORMATS: [u32; 2] = [u32::from_le_bytes(*b"XR24"), u32::from_le_bytes(*b"XB24")];

enum QueuedEvent {
    Event(WaylandEvent),
    FrameSlot(SurfaceKey),
}

/// The latest undrained frame of one surface.
enum PendingFrame {
    Shm(ShmFrame),
    Dmabuf(DmabufFrame),
}

impl PendingFrame {
    fn dmabuf_id(&self) -> Option<(u32, u64)> {
        match self {
            Self::Dmabuf(f) => Some((f.buffer_id, f.commit_id)),
            Self::Shm(_) => None,
        }
    }
}

/// Ordered event queue with latest-frame-wins coalescing per surface (bounds memory at
/// O(surfaces)). A superseded or orphaned DMA-BUF frame is returned by [`EventQueue::push_event`]
/// for the server thread to release at once: a client with a 2-3 buffer swapchain would otherwise
/// starve waiting for `wl_buffer.release`.
#[derive(Default)]
struct EventQueue {
    items: VecDeque<QueuedEvent>,
    frames: HashMap<SurfaceKey, PendingFrame>,
}

impl EventQueue {
    /// Queues `ev`; returns the DMA-BUF `(surface, buffer_id, commit_id)`s it superseded or orphaned.
    fn push_event(&mut self, ev: WaylandEvent) -> Vec<(SurfaceKey, u32, u64)> {
        let mut released = Vec::new();
        let frame = match ev {
            WaylandEvent::CommitShm { surface, frame } => Some((surface, PendingFrame::Shm(frame))),
            WaylandEvent::CommitDmabuf { surface, frame } => {
                Some((surface, PendingFrame::Dmabuf(frame)))
            }
            ev => {
                self.push_control(ev, &mut released);
                None
            }
        };
        if let Some((surface, mut frame)) = frame {
            match (self.frames.get(&surface), &mut frame) {
                (Some(PendingFrame::Shm(old)), PendingFrame::Shm(new)) => {
                    // The host never sees `old`: what it changed must travel with `new`.
                    new.damage = union_public(old, new);
                }
                (Some(PendingFrame::Dmabuf(old)), PendingFrame::Dmabuf(new)) => {
                    new.damage = union_dmabuf_damage(old, new);
                }
                _ => {}
            }
            if let Some(old) = self.frames.insert(surface, frame) {
                released.extend(old.dmabuf_id().map(|(b, cid)| (surface, b, cid)));
                // Move FrameSlot to the back so intervening WindowGeometry/Meta events stay ahead of the newer frame.
                self.items
                    .retain(|item| !matches!(item, QueuedEvent::FrameSlot(s) if *s == surface));
            }
            self.items.push_back(QueuedEvent::FrameSlot(surface));
        }
        released
    }

    fn push_control(&mut self, ev: WaylandEvent, released: &mut Vec<(SurfaceKey, u32, u64)>) {
        match &ev {
            WaylandEvent::ToplevelClosed { surface } | WaylandEvent::PopupClosed { surface } => {
                if let Some(old) = self.frames.remove(surface) {
                    released.extend(old.dmabuf_id().map(|(b, cid)| (*surface, b, cid)));
                }
            }
            // The client is gone with its buffers: nothing to release.
            WaylandEvent::ClientDisconnected { client } => {
                self.frames.retain(|k, _| k.client != *client);
            }
            // Latest cursor image wins per client.
            WaylandEvent::CursorSurface { client, .. } => {
                let client = *client;
                self.items.retain(|item| {
                    !matches!(item, QueuedEvent::Event(WaylandEvent::CursorSurface { client: c, .. }) if *c == client)
                });
            }
            _ => {}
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
                            | WaylandEvent::CursorShape { .. }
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
                QueuedEvent::FrameSlot(surface) => match self.frames.remove(&surface) {
                    Some(PendingFrame::Shm(frame)) => {
                        out.push(WaylandEvent::CommitShm { surface, frame });
                    }
                    Some(PendingFrame::Dmabuf(frame)) => {
                        out.push(WaylandEvent::CommitDmabuf { surface, frame });
                    }
                    None => {}
                },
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
    dmabuf: bool,
    syncobj: bool,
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
        comp.popup_bounds = Rect::new(0, 0, comp.output.width, comp.output.height);
        // No client is connected yet: this only sets the advertised scale.
        comp.set_scale(&mut srv.core, f64::from(config.output_scale.max(1)));
        if let Some(cfg) = &config.dmabuf {
            comp.enable_dmabuf(&mut srv.core, cfg.clone())?;
        }
        let (dmabuf, syncobj) = (comp.dmabuf_enabled(), comp.syncobj_enabled());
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
            dmabuf,
            syncobj,
        })
    }

    pub(crate) fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Whether `zwp_linux_dmabuf_v1` (and `wp_linux_drm_syncobj_manager_v1`) are advertised.
    pub(crate) fn dmabuf(&self) -> (bool, bool) {
        (self.dmabuf, self.syncobj)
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

/// Arms every held commit's fd in epoll and returns the `epoll_wait` timeout: `-1` (no wait)
/// without held events, else the time to the earliest acquire deadline (bounded by
/// [`GATE_RETRY_MS`] when a held point has nothing to wait on).
fn gate_timeout(srv: &mut Server, gates: &[Gate]) -> i32 {
    let mut timeout: Option<i32> = None;
    let now = Instant::now();
    for g in gates {
        let mut t = i32::try_from(g.deadline.saturating_duration_since(now).as_millis())
            .unwrap_or(i32::MAX)
            .saturating_add(1);
        match g.fd {
            Some(fd) if srv.arm_gate(fd).is_ok() => {}
            _ => t = t.min(GATE_RETRY_MS),
        }
        timeout = Some(timeout.map_or(t, |cur| cur.min(t)));
    }
    timeout.unwrap_or(-1)
}

/// The server loop: every wait is on epoll (client sockets, the listener, the wake eventfd and the
/// fences of held DMA-BUF commits), timed out only by a held commit's acquire deadline.
/// Dropping `srv` at the end removes the socket file.
fn run(
    mut srv: Server,
    mut comp: Compositor,
    rx: &Receiver<Cmd>,
    events: &Mutex<EventQueue>,
    wake: &(dyn Fn() + Send + Sync),
) {
    let mut tr = Translate::default();
    let mut timeout = -1;
    // An epoll failure ends the thread; the host then sees no further events.
    'run: while let Ok(woken) = srv.run_once(&mut comp, timeout) {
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
        // Drain server-side client kills (protocol errors / output overflow) and emit
        // `WaylandEvent::ClientError` right ahead of each client's `ClientDisconnected`.
        let mut killed = std::mem::take(&mut srv.core.killed);
        let mut out = Vec::new();
        for e in comp.take_events() {
            if let UiEvent::ClientGone(c) = e {
                let mut i = 0;
                while i < killed.len() {
                    if killed[i].0 == c {
                        let (kc, pid, reason) = killed.remove(i);
                        out.push(WaylandEvent::ClientError {
                            client: ClientId(kc),
                            pid,
                            reason,
                        });
                    } else {
                        i += 1;
                    }
                }
            }
            tr.event(e, &mut out);
        }
        for (kc, pid, reason) in killed {
            out.push(WaylandEvent::ClientError {
                client: ClientId(kc),
                pid,
                reason,
            });
        }
        srv.set_paused_clients(comp.blocked_clients());
        timeout = gate_timeout(&mut srv, comp.gates());
        let mut release = std::mem::take(&mut tr.release);
        if !out.is_empty() {
            {
                let mut q = events.lock().unwrap_or_else(PoisonError::into_inner);
                for e in out {
                    release.extend(
                        q.push_event(e)
                            .into_iter()
                            .map(|(k, b, cid)| (k.client.0, b, cid)),
                    );
                }
            }
            wake();
        }
        if !release.is_empty() {
            for (c, b, cid) in release {
                comp.buffer_done(&mut srv.core, c, b, cid, None);
            }
            srv.settle(&mut comp);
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

/// Applies one host command to the compositor. Pointer commands reach any live surface
/// (toplevels, popups, subsurfaces); keyboard focus goes to a toplevel or a popup.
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
            Some(k) if comp.has_live_xdg(core, k) => comp.keyboard_focus(core, Some(k)),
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
            if comp.surface_is_live(core, k) {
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
            if !comp.surface_is_live(core, k) {
                return;
            }
            if focused(comp, k) {
                comp.pointer_motion(core, time_ms, x, y);
            } else {
                // Motion over a surface the pointer is not on yet is an enter at that point.
                comp.pointer_enter(core, k, x, y);
            }
        }
        WaylandCommand::PointerRelativeMotion {
            surface,
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            time_us,
        } => {
            let k = surf(surface);
            if !comp.surface_is_live(core, k) {
                return;
            }
            if !focused(comp, k) {
                comp.pointer_enter(core, k, 0.0, 0.0);
            }
            comp.pointer_relative_motion(core, time_us, dx, dy, dx_unaccel, dy_unaccel);
        }
        WaylandCommand::PointerButton {
            surface,
            linux_button,
            pressed,
            time_ms,
        } => {
            let k = surf(surface);
            if focused(comp, k) && comp.surface_is_live(core, k) {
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
            if focused(comp, k) && comp.surface_is_live(core, k) {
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
            if focused(comp, k) && comp.surface_is_live(core, k) {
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
            let (w, h) = (clamp_i32(width), clamp_i32(height));
            comp.set_output_size(core, w, h);
            if w > 0 && h > 0 {
                // Popups are constrained (xdg_positioner) to an output-sized area anchored at
                // their toplevel's window geometry.
                comp.popup_bounds = Rect::new(0, 0, w, h);
            }
            if scale >= 1 {
                comp.set_scale(core, f64::from(scale));
            }
        }
        WaylandCommand::SetOutputScale { scale } => {
            if scale.is_finite() && scale > 0.0 {
                comp.set_scale(core, scale);
            }
        }
        WaylandCommand::SetOutputRefresh { refresh_mhz } => {
            comp.set_output_refresh(core, refresh_mhz);
        }
        WaylandCommand::SetSelection { text } => {
            comp.set_host_selection(core, Board::Clipboard, text)
        }
        WaylandCommand::BufferDone {
            surface,
            buffer_id,
            commit_id,
        } => comp.buffer_done(core, surface.client.0, buffer_id, commit_id, None),
        WaylandCommand::DismissPopup { surface } => comp.dismiss_popup(core, surf(surface)),
    }
}

/// A commit's surface state as the public frames carry it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Meta {
    logical_size: Option<(u32, u32)>,
    src_crop: Option<(f64, f64, f64, f64)>,
    input_region: Option<Vec<InputRegionOp>>,
}

impl Meta {
    /// From a `UiEvent::Commit`'s `size` (logical, `0x0` without a buffer), viewport `src`
    /// (buffer px; kept only when finite with a non-negative origin and a positive size) and
    /// committed input region.
    fn new(
        size: (i32, i32),
        src: Option<(f64, f64, f64, f64)>,
        input_region: Option<Vec<(Rect, bool)>>,
    ) -> Self {
        let logical_size =
            (size.0 > 0 && size.1 > 0).then(|| (size.0.unsigned_abs(), size.1.unsigned_abs()));
        let src_crop = src.filter(|&(x, y, w, h)| {
            [x, y, w, h].iter().all(|v| v.is_finite()) && x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0
        });
        let input_region = input_region.map(|ops| {
            ops.into_iter()
                .map(|(r, add)| InputRegionOp {
                    x: r.x,
                    y: r.y,
                    width: r.w,
                    height: r.h,
                    add,
                })
                .collect()
        });
        Self {
            logical_size,
            src_crop,
            input_region,
        }
    }
}

fn toplevel_action(what: ToplevelRequest) -> ToplevelAction {
    match what {
        ToplevelRequest::Move => ToplevelAction::Move,
        ToplevelRequest::Resize(edges) => ToplevelAction::Resize { edges },
        ToplevelRequest::Maximize(on) => ToplevelAction::Maximize(on),
        ToplevelRequest::Fullscreen(on) => ToplevelAction::Fullscreen(on),
        ToplevelRequest::Minimize => ToplevelAction::Minimize,
        ToplevelRequest::WindowMenu(x, y) => ToplevelAction::WindowMenu { x, y },
    }
}

fn rect_to_public(r: Rect) -> DamageRect {
    DamageRect {
        x: r.x.max(0).unsigned_abs(),
        y: r.y.max(0).unsigned_abs(),
        width: r.w.max(0).unsigned_abs(),
        height: r.h.max(0).unsigned_abs(),
    }
}

fn rect_from_public(r: DamageRect) -> Rect {
    let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    Rect::new(c(r.x), c(r.y), c(r.width), c(r.height))
}

/// `new`'s damage with that of `old`, an undrained frame of the same surface it replaces.
fn union_public(old: &ShmFrame, new: &ShmFrame) -> Vec<DamageRect> {
    let size = |f: &ShmFrame| {
        let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        (c(f.width), c(f.height))
    };
    let old_size = if old.format == new.format {
        size(old)
    } else {
        (-1, -1)
    };
    let old_rects: Vec<Rect> = old.damage.iter().copied().map(rect_from_public).collect();
    let new_rects: Vec<Rect> = new.damage.iter().copied().map(rect_from_public).collect();
    damage::union(&old_rects, old_size, new_rects, size(new))
        .into_iter()
        .map(rect_to_public)
        .collect()
}

/// `new`'s DMA-BUF damage unioned with `old`, an undrained DMA-BUF frame of the same surface.
fn union_dmabuf_damage(old: &DmabufFrame, new: &DmabufFrame) -> Vec<DamageRect> {
    if old.damage.is_empty() || new.damage.is_empty() {
        return Vec::new();
    }
    let size = |f: &DmabufFrame| {
        let c = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        (c(f.width), c(f.height))
    };
    let old_size = if old.drm_format == new.drm_format {
        size(old)
    } else {
        (-1, -1)
    };
    let old_rects: Vec<Rect> = old.damage.iter().copied().map(rect_from_public).collect();
    let new_rects: Vec<Rect> = new.damage.iter().copied().map(rect_from_public).collect();
    damage::union(&old_rects, old_size, new_rects, size(new))
        .into_iter()
        .map(rect_to_public)
        .collect()
}

/// Converts a committed shm frame to the public form (formats are limited to the two advertised).
fn shm_frame(f: Frame, meta: Meta) -> Option<ShmFrame> {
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
        logical_size: meta.logical_size,
        src_crop: meta.src_crop,
        input_region: meta.input_region,
        damage: f.damage.into_iter().map(rect_to_public).collect(),
    })
}

/// The public form of a committed (fence-signalled) DMA-BUF: the host gets its own dup of the
/// plane fd. `None` when the dup fails (the caller releases the buffer).
fn dmabuf_frame(c: &DmabufCommit, meta: Meta) -> Option<DmabufFrame> {
    let fd: OwnedFd = c.data.fd.try_clone().ok()?;
    Some(DmabufFrame {
        buffer_id: c.buffer,
        commit_id: c.commit_id,
        width: c.data.width,
        height: c.data.height,
        drm_format: c.data.fourcc,
        modifier: c.data.modifier,
        stride: c.data.stride,
        offset: c.data.offset,
        fd,
        // The server waited for the writer's fence before handing the frame over.
        acquire_fence: None,
        premultiplied: !DRM_OPAQUE_FORMATS.contains(&c.data.fourcc),
        logical_size: meta.logical_size,
        src_crop: meta.src_crop,
        input_region: meta.input_region,
        damage: c.damage.iter().copied().map(rect_to_public).collect(),
    })
}

fn geometry(surface: SurfKey, rect: Rect) -> WaylandEvent {
    WaylandEvent::WindowGeometry {
        surface: key(surface),
        x: rect.x,
        y: rect.y,
        width: rect.w.unsigned_abs(),
        height: rect.h.unsigned_abs(),
    }
}

#[derive(Default)]
struct Toplevel {
    announced: bool,
    mapped: bool,
    title: String,
    app_id: String,
    pending_geometry: Option<Rect>,
    /// Window-state requests (maximize, fullscreen, minimize) made before the first commit,
    /// sent right after `ToplevelNew`; interactive ones (move, resize, menu) need a mapped
    /// window and are dropped.
    pending_requests: Vec<ToplevelAction>,
}

/// Per-surface state of the event translation (see the module docs).
#[derive(Default)]
struct Translate {
    tops: HashMap<SurfKey, Toplevel>,
    /// Mapped (announced) popups.
    popups: HashSet<SurfKey>,
    /// Subsurface -> direct parent, from every `SubsurfaceTree`.
    children: HashMap<SurfKey, SurfKey>,
    /// Subsurfaces whose tree reached the host (their frames are forwarded).
    forwarded: HashSet<SurfKey>,
    /// The latest buffer (with its latest commit's meta) of a subsurface the host does not know
    /// yet, flushed with its tree.
    held: HashMap<SurfKey, (BufferUpdate, Meta)>,
    /// The meta of each surface's last forwarded frame or `SurfaceState`.
    sent: HashMap<SurfKey, Meta>,
    /// DMA-BUF `(client, buffer, commit_id)`s that never reach the host, to release at once.
    release: Vec<(u32, u32, u64)>,
    /// Row hashes of each surface's last forwarded `wl_shm` frame (damage narrowing).
    rows: HashMap<SurfKey, RowHashes>,
    /// Each client's `wl_pointer.set_cursor` surface (`None` = hidden) and hotspot.
    cursors: HashMap<u32, (Option<SurfKey>, (i32, i32))>,
    /// The latest small `wl_shm` frame of each role-less surface: a cursor image once the client
    /// names the surface in `set_cursor` (often after committing it).
    cursor_frames: HashMap<SurfKey, ShmFrame>,
}

impl Translate {
    fn closed(&mut self, k: SurfKey, out: &mut Vec<WaylandEvent>) {
        self.sent.remove(&k);
        self.rows.remove(&k);
        if let Some(t) = self.tops.remove(&k) {
            if t.announced {
                if t.mapped {
                    out.push(WaylandEvent::Unmapped { surface: key(k) });
                }
                out.push(WaylandEvent::ToplevelClosed { surface: key(k) });
            }
        }
    }

    fn popup_closed(&mut self, k: SurfKey, out: &mut Vec<WaylandEvent>) {
        if self.popups.remove(&k) {
            self.sent.remove(&k);
            self.rows.remove(&k);
            out.push(WaylandEvent::PopupClosed { surface: key(k) });
        }
    }

    /// Whether `k` is a surface the host shows: an announced toplevel or a mapped popup.
    fn shown(&self, k: SurfKey) -> bool {
        self.popups.contains(&k) || self.tops.get(&k).is_some_and(|t| t.announced)
    }

    /// The toplevel or popup at the top of `k`'s subsurface chain.
    fn root_of(&self, mut k: SurfKey) -> SurfKey {
        for _ in 0..64 {
            match self.children.get(&k) {
                Some(&p) => k = p,
                None => break,
            }
        }
        k
    }

    /// Drops a buffer that never reaches the host (a DMA-BUF is released).
    fn discard(&mut self, k: SurfKey, buffer: BufferUpdate) {
        if let BufferUpdate::Dmabuf(c) = buffer {
            self.release.push((k.0, c.buffer, c.commit_id));
        }
    }

    /// Forwards a commit on a host-visible surface: a new buffer as a frame carrying `meta`; a
    /// buffer-less commit as `SurfaceState` when `meta` differs from what the host last got.
    fn forward(
        &mut self,
        k: SurfKey,
        buffer: BufferUpdate,
        meta: Meta,
        out: &mut Vec<WaylandEvent>,
    ) {
        match buffer {
            BufferUpdate::Attach(mut f) => {
                let size = (
                    i32::try_from(f.width).unwrap_or(i32::MAX),
                    i32::try_from(f.height).unwrap_or(i32::MAX),
                );
                let (narrowed, fresh) = RowHashes::narrow(
                    self.rows.get_mut(&k),
                    size,
                    f.format,
                    &f.data,
                    std::mem::take(&mut f.damage),
                );
                f.damage = narrowed;
                if let Some(fresh) = fresh {
                    self.rows.insert(k, fresh);
                }
                if let Some(frame) = shm_frame(f, meta.clone()) {
                    self.sent.insert(k, meta);
                    out.push(WaylandEvent::CommitShm {
                        surface: key(k),
                        frame,
                    });
                }
            }
            BufferUpdate::Dmabuf(c) => match dmabuf_frame(&c, meta.clone()) {
                Some(frame) => {
                    self.rows.remove(&k);
                    self.sent.insert(k, meta);
                    out.push(WaylandEvent::CommitDmabuf {
                        surface: key(k),
                        frame,
                    });
                }
                None => self.release.push((k.0, c.buffer, c.commit_id)),
            },
            BufferUpdate::Keep => {
                if let Some(last) = self.sent.get_mut(&k) {
                    if *last != meta {
                        *last = meta.clone();
                        out.push(WaylandEvent::SurfaceState {
                            surface: key(k),
                            logical_size: meta.logical_size,
                            src_crop: meta.src_crop,
                            input_region: meta.input_region,
                        });
                    }
                }
            }
            BufferUpdate::Detach => {
                self.sent.remove(&k);
                self.rows.remove(&k);
            }
            // A later commit of the surface, in this same batch, carries the frame.
            BufferUpdate::Superseded | BufferUpdate::AttachPending => {}
        }
    }

    /// Holds a subsurface's latest buffer until its tree reaches the host; a buffer-less commit
    /// updates the held buffer's meta.
    fn hold(&mut self, k: SurfKey, buffer: BufferUpdate, meta: Meta) {
        match buffer {
            BufferUpdate::Keep => {
                if let Some((_, m)) = self.held.get_mut(&k) {
                    *m = meta;
                }
            }
            BufferUpdate::Detach => {
                if let Some((old, _)) = self.held.remove(&k) {
                    self.discard(k, old);
                }
            }
            // What is held stays until the commit that replaced this one arrives.
            BufferUpdate::Superseded | BufferUpdate::AttachPending => {}
            b => {
                if let Some((old, _)) = self.held.insert(k, (b, meta)) {
                    self.discard(k, old);
                }
            }
        }
    }

    /// A commit on a surface with no role the host shows: a cursor or drag icon. Small `wl_shm`
    /// frames are kept as cursor images and sent as `CursorSurface` while the surface is its
    /// client's cursor.
    fn roleless_commit(
        &mut self,
        k: SurfKey,
        buffer: BufferUpdate,
        meta: Meta,
        out: &mut Vec<WaylandEvent>,
    ) {
        let is_cursor = self.cursors.get(&k.0).and_then(|c| c.0) == Some(k);
        match buffer {
            BufferUpdate::Attach(mut f)
                if f.width <= MAX_CURSOR_DIM && f.height <= MAX_CURSOR_DIM =>
            {
                let full = Rect::new(
                    0,
                    0,
                    i32::try_from(f.width).unwrap_or(0),
                    i32::try_from(f.height).unwrap_or(0),
                );
                f.damage = vec![full];
                let Some(frame) = shm_frame(f, meta) else {
                    return;
                };
                if is_cursor {
                    let hotspot = self.cursors.get(&k.0).map_or((0, 0), |c| c.1);
                    out.push(WaylandEvent::CursorSurface {
                        client: ClientId(k.0),
                        hotspot,
                        frame: Some(frame.clone()),
                    });
                }
                self.cursor_frames.insert(k, frame);
            }
            BufferUpdate::Detach => {
                if self.cursor_frames.remove(&k).is_some() && is_cursor {
                    let hotspot = self.cursors.get(&k.0).map_or((0, 0), |c| c.1);
                    out.push(WaylandEvent::CursorSurface {
                        client: ClientId(k.0),
                        hotspot,
                        frame: None,
                    });
                }
            }
            other => self.discard(k, other),
        }
    }

    fn set_cursor(
        &mut self,
        client: u32,
        surface: Option<SurfKey>,
        hotspot: (i32, i32),
        out: &mut Vec<WaylandEvent>,
    ) {
        self.cursors.insert(client, (surface, hotspot));
        let frame = match surface {
            None => None,
            // Not committed yet: its first commit sends the image.
            Some(k) => match self.cursor_frames.get(&k) {
                Some(f) => Some(f.clone()),
                None => return,
            },
        };
        out.push(WaylandEvent::CursorSurface {
            client: ClientId(client),
            hotspot,
            frame,
        });
    }

    fn surface_gone(&mut self, k: SurfKey, out: &mut Vec<WaylandEvent>) {
        self.closed(k, out);
        self.popup_closed(k, out);
        self.children.remove(&k);
        self.forwarded.remove(&k);
        self.sent.remove(&k);
        self.rows.remove(&k);
        self.cursor_frames.remove(&k);
        if let Some((cur_surf, hotspot)) = self.cursors.get_mut(&k.0) {
            if *cur_surf == Some(k) {
                *cur_surf = None;
                out.push(WaylandEvent::CursorSurface {
                    client: ClientId(k.0),
                    hotspot: *hotspot,
                    frame: None,
                });
            }
        }
        if let Some((old, _)) = self.held.remove(&k) {
            self.discard(k, old);
        }
    }

    fn commit(
        &mut self,
        surface: SurfKey,
        root_surface: SurfKey,
        buffer: BufferUpdate,
        meta: Meta,
        has_frame_callbacks: bool,
        out: &mut Vec<WaylandEvent>,
    ) {
        if let Some(t) = self.tops.get_mut(&surface) {
            if !t.announced {
                t.announced = true;
                out.push(WaylandEvent::ToplevelNew {
                    surface: key(surface),
                    title: t.title.clone(),
                    app_id: t.app_id.clone(),
                });
                if let Some(rect) = t.pending_geometry.take() {
                    out.push(geometry(surface, rect));
                }
                for action in std::mem::take(&mut t.pending_requests) {
                    out.push(WaylandEvent::ToplevelRequest {
                        surface: key(surface),
                        action,
                    });
                }
            }
        } else if surface != root_surface {
            // A subsurface: its frames go out once the host knows its tree; a frame-callback
            // commit wakes the toplevel or popup it hangs off.
            let root = self.root_of(surface);
            if has_frame_callbacks && self.shown(root_surface) {
                out.push(WaylandEvent::FrameRequested {
                    surface: key(root_surface),
                });
            }
            if self.forwarded.contains(&surface) && self.shown(root) {
                self.forward(surface, buffer, meta, out);
            } else {
                self.hold(surface, buffer, meta);
            }
            return;
        } else if !self.popups.contains(&surface) {
            // No role the host shows (a cursor or drag icon surface).
            self.roleless_commit(surface, buffer, meta, out);
            return;
        }
        let frame_only = matches!(buffer, BufferUpdate::Keep | BufferUpdate::Detach);
        self.forward(surface, buffer, meta, out);
        if frame_only && has_frame_callbacks {
            out.push(WaylandEvent::FrameRequested {
                surface: key(surface),
            });
        }
    }

    /// Drop `root` and every descendant subsurface from `children`, `forwarded`, and `held`
    /// (releasing any held DMA-BUFs immediately).
    fn drop_subsurface_tree(&mut self, root: SurfKey) {
        let mut stack = vec![root];
        while let Some(cur) = stack.pop() {
            self.children.remove(&cur);
            self.forwarded.remove(&cur);
            self.sent.remove(&cur);
            self.rows.remove(&cur);
            if let Some((old, _)) = self.held.remove(&cur) {
                self.discard(cur, old);
            }
            let descendants: Vec<SurfKey> = self
                .children
                .iter()
                .filter(|(_, p)| **p == cur)
                .map(|(k, _)| *k)
                .collect();
            stack.extend(descendants);
        }
    }

    fn tree(
        &mut self,
        parent: SurfKey,
        stack: Vec<Option<(SurfKey, (i32, i32))>>,
        out: &mut Vec<WaylandEvent>,
    ) {
        let kids: Vec<SurfKey> = stack.iter().flatten().map(|(k, _)| *k).collect();
        let dropped: Vec<SurfKey> = self
            .children
            .iter()
            .filter(|(child, p)| **p == parent && !kids.contains(child))
            .map(|(child, _)| *child)
            .collect();
        for old in dropped {
            self.drop_subsurface_tree(old);
        }
        for &kid in &kids {
            self.children.insert(kid, parent);
        }
        if !self.shown(self.root_of(parent)) {
            return;
        }
        out.push(WaylandEvent::SubsurfaceTree {
            parent: key(parent),
            stack: stack
                .into_iter()
                .map(|e| e.map(|(k, pos)| (key(k), pos)))
                .collect(),
        });
        for kid in kids {
            self.forwarded.insert(kid);
            if let Some((b, meta)) = self.held.remove(&kid) {
                self.forward(kid, b, meta, out);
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
                if rect.w <= 0 || rect.h <= 0 {
                    return;
                }
                if let Some(t) = self.tops.get_mut(&surface) {
                    if t.announced {
                        out.push(geometry(surface, rect));
                    } else {
                        t.pending_geometry = Some(rect);
                    }
                } else if self.popups.contains(&surface) {
                    out.push(geometry(surface, rect));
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
                input_region,
                size,
                src,
                ..
            } => self.commit(
                surface,
                root_surface,
                buffer,
                Meta::new(size, src, input_region),
                has_frame_callbacks,
                out,
            ),
            UiEvent::ToplevelRequest { surface, what } => {
                let Some(t) = self.tops.get_mut(&surface) else {
                    return;
                };
                let action = toplevel_action(what);
                if t.announced {
                    out.push(WaylandEvent::ToplevelRequest {
                        surface: key(surface),
                        action,
                    });
                    return;
                }
                let same_kind = |a: &ToplevelAction| {
                    std::mem::discriminant(a) == std::mem::discriminant(&action)
                };
                match action {
                    ToplevelAction::Maximize(_)
                    | ToplevelAction::Fullscreen(_)
                    | ToplevelAction::Minimize => {
                        t.pending_requests.retain(|a| !same_kind(a));
                        t.pending_requests.push(action);
                    }
                    ToplevelAction::Move
                    | ToplevelAction::Resize { .. }
                    | ToplevelAction::WindowMenu { .. } => {}
                }
            }
            UiEvent::SubsurfaceTree { parent, stack } => self.tree(parent, stack, out),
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
                // An unmapped popup is gone for the host; a remap announces it again.
                self.popup_closed(surface, out);
            }
            UiEvent::PopupNew {
                surface,
                parent,
                rect,
                grab,
            } => {
                self.popups.insert(surface);
                out.push(WaylandEvent::PopupNew {
                    surface: key(surface),
                    parent: key(parent),
                    x: rect.x,
                    y: rect.y,
                    width: rect.w.max(0).unsigned_abs(),
                    height: rect.h.max(0).unsigned_abs(),
                    grab,
                });
            }
            UiEvent::PopupMoved { surface, rect } => {
                if self.popups.contains(&surface) {
                    out.push(WaylandEvent::PopupMoved {
                        surface: key(surface),
                        x: rect.x,
                        y: rect.y,
                        width: rect.w.max(0).unsigned_abs(),
                        height: rect.h.max(0).unsigned_abs(),
                    });
                }
            }
            UiEvent::PopupDismissed { surface } => self.popup_closed(surface, out),
            UiEvent::ToplevelGone { surface } => self.closed(surface, out),
            UiEvent::SurfaceGone { surface } => self.surface_gone(surface, out),
            UiEvent::SetCursorShape { client, shape } => out.push(WaylandEvent::CursorShape {
                client: ClientId(client),
                shape,
            }),
            UiEvent::ClientAdded { client, pid } => out.push(WaylandEvent::ClientConnected {
                client: ClientId(client),
                pid,
            }),
            UiEvent::ClientGone(c) => {
                let gone: Vec<SurfKey> = self.tops.keys().copied().filter(|k| k.0 == c).collect();
                for k in gone {
                    self.closed(k, out);
                }
                let popups: Vec<SurfKey> =
                    self.popups.iter().copied().filter(|k| k.0 == c).collect();
                for k in popups {
                    self.popup_closed(k, out);
                }
                // The client's buffers are gone with it: nothing to release.
                self.children.retain(|k, _| k.0 != c);
                self.forwarded.retain(|k| k.0 != c);
                self.held.retain(|k, _| k.0 != c);
                self.sent.retain(|k, _| k.0 != c);
                self.rows.retain(|k, _| k.0 != c);
                self.cursor_frames.retain(|k, _| k.0 != c);
                self.cursors.remove(&c);
                out.push(WaylandEvent::ClientDisconnected {
                    client: ClientId(c),
                });
            }
            UiEvent::Selection {
                board: Board::Clipboard,
                text,
            } => out.push(WaylandEvent::SelectionChanged { text }),
            UiEvent::SetCursor {
                client,
                surface,
                hotspot,
            } => self.set_cursor(client, surface, hotspot, out),
            UiEvent::Selection {
                board: Board::Primary,
                ..
            } => {}
            UiEvent::PointerConstraint { surface, locked } => {
                out.push(WaylandEvent::PointerConstraint {
                    surface: key(surface),
                    locked,
                });
            }
        }
    }
}
