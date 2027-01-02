//! Multi-monitor pure-Rust `reis` 0.7 EIS (`libei`) input hub over `RemoteDesktop.ConnectToEIS`.
//!
//! One EIS connection serves every monitor stream in a portal session: each monitor pane gets its
//! own [`EisMonitorSink`] tagged with `monitor_idx`, mapping pointer coordinates directly into
//! that monitor's matched EIS [`Region`] (`mapping_id` or desktop position) while sharing one
//! held-key set that releases cleanly on `ReleaseKeys` and shutdown (0 stuck keys).

use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_media::keymap::{mouse_button_to_evdev, w3c_to_evdev};
use glyph_port::SurfaceInput;
use local_sock::SelfPipe;
use reis::ei;
use reis::event::{Device, DeviceCapability, EiEvent, EiEventConverter, Region};
use reis::handshake::ei_handshake_blocking;

use crate::session::InputSink;

/// Maximum bounded non-motion entries retained in [`EisCommandQueue`] before droppable presses
/// back-pressure. Consecutive `PointerMotion` events coalesce in-place and do not grow the queue.
const MAX_QUEUED_EVENTS: usize = 512;

/// Target metadata for matching one monitor pane to its EIS `Region`.
#[derive(Clone, Debug)]
pub struct EisMonitorTarget {
    pub desktop_w: u16,
    pub desktop_h: u16,
    pub mapping_id: Option<String>,
    pub position: Option<(i32, i32)>,
}

#[derive(Clone, Copy, Debug)]
struct RegionRect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Debug, PartialEq)]
enum EisCmd {
    SetDesktopSize {
        monitor_idx: usize,
        width: u16,
        height: u16,
    },
    Input {
        monitor_idx: usize,
        event: SurfaceInput,
    },
    /// A button or wheel event where the pointer is, whatever coordinates it carries.
    InPlace(SurfaceInput),
    /// Move the pointer by this much.
    MoveBy {
        dx: f32,
        dy: f32,
    },
    ReleaseAll,
    Shutdown,
}

#[derive(Default)]
struct EisQueueState {
    queue: VecDeque<EisCmd>,
    closed: bool,
}

/// Coalescing command queue pairing a `VecDeque` with a [`SelfPipe`] wakeup.
///
/// - Consecutive [`SurfaceInput::PointerMotion`] events collapse in-place into the latest
///   `(monitor_idx, x, y, mods)` slot so high-rate hover bursts never build a FIFO backlog.
/// - Consecutive `MoveBy` add up in place: dropping one would turn a game's camera less.
/// - Non-motion events (`PointerButton`, `Scroll`, `Key`, `ReleaseAll`, `SetDesktopSize`,
///   `Shutdown`) append after any pending motion slot, preserving strict ordering around clicks,
///   scrolls, and keystrokes.
/// - Key/button releases (`pressed: false`), `SetDesktopSize`, `ReleaseAll`, and `Shutdown` are
///   never dropped.
struct EisCommandQueue {
    state: Mutex<EisQueueState>,
    wake: SelfPipe,
}

impl EisCommandQueue {
    fn new() -> Result<Self, String> {
        let wake = SelfPipe::new().map_err(|e| format!("EIS wake pipe: {e}"))?;
        Ok(Self {
            state: Mutex::new(EisQueueState::default()),
            wake,
        })
    }

    fn wake_read_fd(&self) -> i32 {
        self.wake.read_fd()
    }

    fn drain_wake(&self) {
        self.wake.drain();
    }

    fn push(&self, cmd: EisCmd, non_droppable: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.closed {
            return;
        }
        match cmd {
            EisCmd::Input {
                monitor_idx,
                event: SurfaceInput::PointerMotion { x, y, mods },
            } => {
                if let Some(EisCmd::Input {
                    monitor_idx: prev_mon,
                    event:
                        SurfaceInput::PointerMotion {
                            x: prev_x,
                            y: prev_y,
                            mods: prev_mods,
                        },
                }) = s.queue.back_mut()
                {
                    *prev_mon = monitor_idx;
                    *prev_x = x;
                    *prev_y = y;
                    *prev_mods = mods;
                } else if s.queue.len() < MAX_QUEUED_EVENTS {
                    s.queue.push_back(EisCmd::Input {
                        monitor_idx,
                        event: SurfaceInput::PointerMotion { x, y, mods },
                    });
                }
            }
            EisCmd::MoveBy { dx, dy } => {
                if let Some(EisCmd::MoveBy {
                    dx: sum_x,
                    dy: sum_y,
                }) = s.queue.back_mut()
                {
                    *sum_x += dx;
                    *sum_y += dy;
                } else {
                    // Never more than one between two other commands, whose number is bounded.
                    s.queue.push_back(EisCmd::MoveBy { dx, dy });
                }
            }
            EisCmd::SetDesktopSize {
                monitor_idx,
                width,
                height,
            } => {
                if let Some(EisCmd::SetDesktopSize {
                    monitor_idx: prev_mon,
                    width: prev_w,
                    height: prev_h,
                }) = s.queue.back_mut()
                {
                    if *prev_mon == monitor_idx {
                        *prev_w = width;
                        *prev_h = height;
                        drop(s);
                        self.wake.signal();
                        return;
                    }
                }
                s.queue.push_back(EisCmd::SetDesktopSize {
                    monitor_idx,
                    width,
                    height,
                });
            }
            other => {
                if non_droppable || s.queue.len() < MAX_QUEUED_EVENTS {
                    s.queue.push_back(other);
                }
            }
        }
        drop(s);
        self.wake.signal();
    }

    fn close_and_shutdown(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.closed {
            s.closed = true;
            s.queue.push_back(EisCmd::Shutdown);
        }
        drop(s);
        self.wake.signal();
    }

    fn pop_front(&self) -> Option<EisCmd> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.queue.pop_front()
    }
}

struct DeviceSlot<D, I> {
    dev: D,
    iface: I,
    paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadOutcome {
    DataReady,
    RetryLater,
    Fatal,
}

/// Pure device lifecycle & fatal-error tracker for EIS input devices.
///
/// - `DevicePaused` marks matching slots `paused = true` **without dropping handles**, preventing
///   transient KDE portal pauses from permanently black-holing input.
/// - `DeviceResumed` binds or unpauses matching slots cleanly.
/// - `DeviceRemoved` drops matching slots and marks fatal if a batch leaves zero input devices
///   after devices had been bound.
/// - `Disconnected` or fatal socket read errors (`UnexpectedEof`, `ConnectionReset`, `BrokenPipe`,
///   etc. — never `WouldBlock`/`Interrupted`) record an explicit fatal error.
struct EisDeviceTracker<D, K, P, B, S, R> {
    keyboard: Option<DeviceSlot<D, K>>,
    pointer_abs: Option<DeviceSlot<D, P>>,
    pointer_rel: Option<DeviceSlot<D, R>>,
    button: Option<DeviceSlot<D, B>>,
    scroll: Option<DeviceSlot<D, S>>,
    had_any_device: bool,
    fatal_error: Option<String>,
}

impl<D, K, P, B, S, R> Default for EisDeviceTracker<D, K, P, B, S, R> {
    fn default() -> Self {
        Self {
            keyboard: None,
            pointer_abs: None,
            pointer_rel: None,
            button: None,
            scroll: None,
            had_any_device: false,
            fatal_error: None,
        }
    }
}

impl<D: Clone + PartialEq, K, P, B, S, R> EisDeviceTracker<D, K, P, B, S, R> {
    fn on_device_added(
        &mut self,
        dev: D,
        kb: Option<K>,
        pa: Option<P>,
        btn: Option<B>,
        scr: Option<S>,
        rel: Option<R>,
    ) {
        if let Some(iface) = kb {
            self.keyboard = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: true,
            });
            self.had_any_device = true;
        }
        if let Some(iface) = pa {
            self.pointer_abs = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: true,
            });
            self.had_any_device = true;
        }
        if let Some(iface) = btn {
            self.button = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: true,
            });
            self.had_any_device = true;
        }
        if let Some(iface) = scr {
            self.scroll = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: true,
            });
            self.had_any_device = true;
        }
        if let Some(iface) = rel {
            self.pointer_rel = Some(DeviceSlot {
                dev,
                iface,
                paused: true,
            });
            self.had_any_device = true;
        }
    }

    fn on_device_resumed(
        &mut self,
        dev: D,
        kb: Option<K>,
        pa: Option<P>,
        btn: Option<B>,
        scr: Option<S>,
        rel: Option<R>,
    ) {
        if let Some(iface) = kb {
            self.keyboard = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: false,
            });
            self.had_any_device = true;
        } else if let Some(slot) = self.keyboard.as_mut() {
            if slot.dev == dev {
                slot.paused = false;
            }
        }
        if let Some(iface) = pa {
            self.pointer_abs = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: false,
            });
            self.had_any_device = true;
        } else if let Some(slot) = self.pointer_abs.as_mut() {
            if slot.dev == dev {
                slot.paused = false;
            }
        }
        if let Some(iface) = btn {
            self.button = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: false,
            });
            self.had_any_device = true;
        } else if let Some(slot) = self.button.as_mut() {
            if slot.dev == dev {
                slot.paused = false;
            }
        }
        if let Some(iface) = scr {
            self.scroll = Some(DeviceSlot {
                dev: dev.clone(),
                iface,
                paused: false,
            });
            self.had_any_device = true;
        } else if let Some(slot) = self.scroll.as_mut() {
            if slot.dev == dev {
                slot.paused = false;
            }
        }
        if let Some(iface) = rel {
            self.pointer_rel = Some(DeviceSlot {
                dev,
                iface,
                paused: false,
            });
            self.had_any_device = true;
        } else if let Some(slot) = self.pointer_rel.as_mut() {
            if slot.dev == dev {
                slot.paused = false;
            }
        }
    }

    fn on_device_paused(&mut self, dev: &D) {
        if let Some(slot) = self.keyboard.as_mut() {
            if slot.dev == *dev {
                slot.paused = true;
            }
        }
        if let Some(slot) = self.pointer_abs.as_mut() {
            if slot.dev == *dev {
                slot.paused = true;
            }
        }
        if let Some(slot) = self.pointer_rel.as_mut() {
            if slot.dev == *dev {
                slot.paused = true;
            }
        }
        if let Some(slot) = self.button.as_mut() {
            if slot.dev == *dev {
                slot.paused = true;
            }
        }
        if let Some(slot) = self.scroll.as_mut() {
            if slot.dev == *dev {
                slot.paused = true;
            }
        }
    }

    fn on_device_removed(&mut self, dev: &D) {
        if self.keyboard.as_ref().is_some_and(|s| s.dev == *dev) {
            self.keyboard = None;
        }
        if self.pointer_abs.as_ref().is_some_and(|s| s.dev == *dev) {
            self.pointer_abs = None;
        }
        if self.pointer_rel.as_ref().is_some_and(|s| s.dev == *dev) {
            self.pointer_rel = None;
        }
        if self.button.as_ref().is_some_and(|s| s.dev == *dev) {
            self.button = None;
        }
        if self.scroll.as_ref().is_some_and(|s| s.dev == *dev) {
            self.scroll = None;
        }
    }

    fn finish_event_batch(&mut self, saw_device_removed: bool) {
        if saw_device_removed
            && self.had_any_device
            && !self.has_any_device()
            && self.fatal_error.is_none()
        {
            self.fatal_error = Some("EIS removed all input devices".to_owned());
        }
    }

    fn record_fatal(&mut self, err: String) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err);
        }
    }

    fn classify_read_result(&mut self, res: io::Result<usize>) -> ReadOutcome {
        match res {
            // `reis::ei::Context::read()` returns `Ok(total_count)` on `WOULDBLOCK` (`Ok(0)` when
            // woken with no bytes ready) and `Err(UnexpectedEof)` on actual socket EOF.
            Ok(0) => ReadOutcome::RetryLater,
            Ok(_) => ReadOutcome::DataReady,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                ReadOutcome::RetryLater
            }
            Err(err) => {
                self.record_fatal(format!("EIS socket read failed: {err}"));
                ReadOutcome::Fatal
            }
        }
    }

    fn has_any_device(&self) -> bool {
        self.keyboard.is_some()
            || self.pointer_abs.is_some()
            || self.pointer_rel.is_some()
            || self.button.is_some()
            || self.scroll.is_some()
    }

    fn has_keyboard(&self) -> bool {
        self.keyboard.is_some()
    }

    fn has_pointer_abs(&self) -> bool {
        self.pointer_abs.is_some()
    }

    fn has_button(&self) -> bool {
        self.button.is_some()
    }

    fn has_scroll(&self) -> bool {
        self.scroll.is_some()
    }

    fn active_keyboard(&self) -> Option<(&D, &K)> {
        self.keyboard
            .as_ref()
            .filter(|s| !s.paused)
            .map(|s| (&s.dev, &s.iface))
    }

    fn active_pointer_abs(&self) -> Option<(&D, &P)> {
        self.pointer_abs
            .as_ref()
            .filter(|s| !s.paused)
            .map(|s| (&s.dev, &s.iface))
    }

    fn active_pointer_rel(&self) -> Option<(&D, &R)> {
        self.pointer_rel
            .as_ref()
            .filter(|s| !s.paused)
            .map(|s| (&s.dev, &s.iface))
    }

    fn active_button(&self) -> Option<(&D, &B)> {
        self.button
            .as_ref()
            .filter(|s| !s.paused)
            .map(|s| (&s.dev, &s.iface))
    }

    fn active_scroll(&self) -> Option<(&D, &S)> {
        self.scroll
            .as_ref()
            .filter(|s| !s.paused)
            .map(|s| (&s.dev, &s.iface))
    }

    fn fatal_error(&self) -> Option<&str> {
        self.fatal_error.as_deref()
    }
}

/// Skip emitting a redundant `motion_absolute` frame when the mapped EIS coordinates already match
/// the last injected position (e.g. button press or scroll at the exact hovered coordinate).
#[must_use]
fn should_emit_abs_motion(last_sent: Option<(f32, f32)>, rx: f32, ry: f32) -> bool {
    match last_sent {
        Some((lx, ly)) => (lx - rx).abs() >= 1e-3 || (ly - ry).abs() >= 1e-3,
        None => true,
    }
}

/// Callback invoked once when the EIS worker terminates due to a fatal disconnect or device loss.
pub type EisFatalCallback = Box<dyn FnOnce(String) + Send>;

struct EisHubInner {
    queue: Arc<EisCommandQueue>,
    fatal_error: Arc<Mutex<Option<String>>>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for EisHubInner {
    fn drop(&mut self) {
        self.queue.close_and_shutdown();
        if let Ok(mut g) = self.join.lock() {
            if let Some(j) = g.take() {
                let _ = j.join();
            }
        }
    }
}

/// Cloneable shared handle to one active EIS injector thread serving `1..N` monitors.
#[derive(Clone)]
pub struct EisHub(Arc<EisHubInner>);

impl EisHub {
    /// Complete the EI sender handshake on `eis_fd` and bind devices for `targets`.
    ///
    /// If `on_fatal` is provided, it is invoked immediately if the EIS socket disconnects,
    /// hits a fatal read/flush error, or removes all input devices.
    ///
    /// # Errors
    /// Returns an error if the EI handshake fails.
    pub fn connect(
        eis_fd: OwnedFd,
        targets: Vec<EisMonitorTarget>,
        on_fatal: Option<EisFatalCallback>,
    ) -> Result<Self, String> {
        Self::connect_with_ready_timeout(eis_fd, targets, on_fatal, Duration::from_secs(1))
    }

    fn connect_with_ready_timeout(
        eis_fd: OwnedFd,
        targets: Vec<EisMonitorTarget>,
        on_fatal: Option<EisFatalCallback>,
        ready_timeout: Duration,
    ) -> Result<Self, String> {
        let queue = Arc::new(EisCommandQueue::new()?);
        let fatal_error = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        // Keep a cloned UnixStream handle so a 3 s handshake timeout can `shutdown(2)` the
        // underlying EIS socket and unblock `ei_handshake_blocking`'s `poll(None)` immediately (D6).
        let stream = UnixStream::from(eis_fd);
        let shutdown_ctl = stream.try_clone().ok();

        let worker_queue = Arc::clone(&queue);
        let worker_fatal = Arc::clone(&fatal_error);
        let join = thread::Builder::new()
            .name("g3d-desk-eis".to_owned())
            .spawn(move || {
                match EisWorker::connect_with_ready_timeout(stream, targets, ready_timeout) {
                    Ok(mut worker) => {
                        let _ = ready_tx.send(Ok(()));
                        worker.run(&worker_queue, &worker_fatal, on_fatal);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| format!("spawn EIS thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self(Arc::new(EisHubInner {
                queue,
                fatal_error,
                join: Mutex::new(Some(join)),
            }))),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                if let Some(ref ctl) = shutdown_ctl {
                    let _ = ctl.shutdown(Shutdown::Both);
                }
                queue.close_and_shutdown();
                let _ = join.join();
                Err("timed out waiting for EIS handshake".to_owned())
            }
        }
    }

    /// Fatal error recorded if the EIS connection died, if any.
    #[must_use]
    pub fn fatal_error(&self) -> Option<String> {
        self.0
            .fatal_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Create a per-monitor [`InputSink`] bound to `monitor_idx`.
    #[must_use]
    pub fn monitor_sink(&self, monitor_idx: usize) -> Box<dyn InputSink> {
        Box::new(EisMonitorSink {
            hub: self.clone(),
            monitor_idx,
            relative: false,
        })
    }
}

struct EisMonitorSink {
    hub: EisHub,
    monitor_idx: usize,
    /// The viewer moves the pointer by amounts: see [`InputSink::set_pointer_relative`].
    relative: bool,
}

/// The command for a viewer's event. While its pointer is `relative`, the event's coordinates
/// say nothing: motion to them is dropped, and a click or the wheel acts where the pointer is.
fn input_command(monitor_idx: usize, relative: bool, event: SurfaceInput) -> Option<EisCmd> {
    match event {
        SurfaceInput::PointerMotion { .. } if relative => None,
        SurfaceInput::PointerButton { .. } | SurfaceInput::Scroll { .. } if relative => {
            Some(EisCmd::InPlace(event))
        }
        _ => Some(EisCmd::Input { monitor_idx, event }),
    }
}

impl InputSink for EisMonitorSink {
    fn set_desktop_size(&mut self, width: u16, height: u16) {
        self.hub.0.queue.push(
            EisCmd::SetDesktopSize {
                monitor_idx: self.monitor_idx,
                width,
                height,
            },
            true,
        );
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        // Key-up and button-up releases are NEVER droppable (m1: prevents stuck autorepeating keys).
        let is_release = matches!(
            event,
            SurfaceInput::Key { pressed: false, .. }
                | SurfaceInput::PointerButton { pressed: false, .. }
        );
        if let Some(cmd) = input_command(self.monitor_idx, self.relative, event) {
            self.hub.0.queue.push(cmd, is_release);
        }
    }

    fn set_pointer_relative(&mut self, relative: bool) {
        self.relative = relative;
    }

    fn move_pointer_by(&mut self, dx: f32, dy: f32) {
        if self.relative && dx.is_finite() && dy.is_finite() {
            self.hub.0.queue.push(EisCmd::MoveBy { dx, dy }, false);
        }
    }

    fn release_all(&mut self) {
        self.hub.0.queue.push(EisCmd::ReleaseAll, true);
    }

    fn fatal_error(&self) -> Option<String> {
        self.hub.fatal_error()
    }
}

struct MonitorSlot {
    desktop_w: f32,
    desktop_h: f32,
    mapping_id: Option<String>,
    position: Option<(i32, i32)>,
    region: Option<RegionRect>,
}

type LiveDeviceTracker = EisDeviceTracker<
    Device,
    ei::Keyboard,
    ei::PointerAbsolute,
    ei::Button,
    ei::Scroll,
    ei::Pointer,
>;

struct EisWorker {
    ctx: ei::Context,
    converter: EiEventConverter,
    devices: LiveDeviceTracker,
    emulating_seq: u32,
    monitors: Vec<MonitorSlot>,
    pressed_keys: HashSet<u32>,
    pressed_buttons: HashSet<u32>,
    last_sent_abs: Option<(f32, f32)>,
    start_instant: Instant,
}

impl EisWorker {
    fn connect_with_ready_timeout(
        stream: UnixStream,
        targets: Vec<EisMonitorTarget>,
        ready_timeout: Duration,
    ) -> Result<Self, String> {
        let ctx = ei::Context::new(stream).map_err(|e| format!("ei::Context::new: {e}"))?;
        let resp = ei_handshake_blocking(&ctx, "g3d-desk", ei::handshake::ContextType::Sender)
            .map_err(|e| format!("EI handshake failed: {e}"))?;
        let converter = EiEventConverter::new(&ctx, resp);

        let monitors = targets
            .into_iter()
            .map(|t| MonitorSlot {
                desktop_w: f32::from(t.desktop_w.max(1)),
                desktop_h: f32::from(t.desktop_h.max(1)),
                mapping_id: t.mapping_id,
                position: t.position,
                region: None,
            })
            .collect();

        let mut worker = Self {
            ctx,
            converter,
            devices: LiveDeviceTracker::default(),
            emulating_seq: 1,
            monitors,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            last_sent_abs: None,
            start_instant: Instant::now(),
        };

        let deadline = Instant::now() + ready_timeout;
        while Instant::now() < deadline
            && worker.devices.fatal_error().is_none()
            && (worker.devices.active_keyboard().is_none()
                || worker.devices.active_pointer_abs().is_none())
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            if !worker.poll_ei_once(rem.min(Duration::from_millis(25)))
                && (worker.devices.active_keyboard().is_some()
                    || worker.devices.active_pointer_abs().is_some())
            {
                break;
            }
        }
        if let Some(err) = worker.devices.fatal_error() {
            return Err(err.to_owned());
        }

        let matched_regions = worker
            .monitors
            .iter()
            .filter(|m| m.region.is_some())
            .count();
        log::info!(
            "g3d-desk EIS ready: keyboard={} pointer_abs={} button={} scroll={} regions={}/{}",
            worker.devices.has_keyboard(),
            worker.devices.has_pointer_abs(),
            worker.devices.has_button(),
            worker.devices.has_scroll(),
            matched_regions,
            worker.monitors.len(),
        );
        Ok(worker)
    }

    fn run(
        &mut self,
        queue: &EisCommandQueue,
        shared_fatal: &Mutex<Option<String>>,
        mut on_fatal: Option<EisFatalCallback>,
    ) {
        let ei_fd = self.ctx.as_fd().as_raw_fd();
        let wake_fd = queue.wake_read_fd();
        let mut shutdown = false;

        while !shutdown {
            // Drain any EIS events already buffered before blocking.
            self.drain_events_nonblocking();
            if self.check_and_report_fatal(shared_fatal, &mut on_fatal) {
                break;
            }

            // Drain wake pipe BEFORE observing the queue so concurrent pushes never miss a wake.
            queue.drain_wake();
            while let Some(cmd) = queue.pop_front() {
                match cmd {
                    EisCmd::SetDesktopSize {
                        monitor_idx,
                        width,
                        height,
                    } => {
                        if let Some(slot) = self.monitors.get_mut(monitor_idx) {
                            slot.desktop_w = f32::from(width.max(1));
                            slot.desktop_h = f32::from(height.max(1));
                        }
                    }
                    EisCmd::Input { monitor_idx, event } => {
                        self.handle_input(Some(monitor_idx), event);
                    }
                    EisCmd::InPlace(event) => self.handle_input(None, event),
                    EisCmd::MoveBy { dx, dy } => self.move_by(dx, dy),
                    EisCmd::ReleaseAll => self.release_all(),
                    EisCmd::Shutdown => {
                        self.release_all();
                        shutdown = true;
                        break;
                    }
                }
                if self.check_and_report_fatal(shared_fatal, &mut on_fatal) {
                    return;
                }
            }
            if shutdown {
                break;
            }

            // Event-driven wait on BOTH the EIS socket and the command wakeup pipe (zero polling).
            let mut pfds = [
                libc::pollfd {
                    fd: ei_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: valid 2-element stack `pollfd` array with open descriptors.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.devices
                    .record_fatal(format!("EIS poll(2) failed: {err}"));
                let _ = self.check_and_report_fatal(shared_fatal, &mut on_fatal);
                break;
            }
            if pfds[0].revents != 0 {
                self.handle_ei_revents(pfds[0].revents);
                if self.check_and_report_fatal(shared_fatal, &mut on_fatal) {
                    break;
                }
            }
        }
    }

    fn check_and_report_fatal(
        &mut self,
        shared_fatal: &Mutex<Option<String>>,
        on_fatal: &mut Option<EisFatalCallback>,
    ) -> bool {
        let Some(err) = self.devices.fatal_error().map(str::to_owned) else {
            return false;
        };
        log::warn!("g3d-desk EIS fatal error: {err}");
        self.pressed_keys.clear();
        self.pressed_buttons.clear();
        {
            let mut slot = shared_fatal.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(err.clone());
            }
        }
        if let Some(cb) = on_fatal.take() {
            cb(err);
        }
        true
    }

    fn now_us(&self) -> u64 {
        self.start_instant.elapsed().as_micros() as u64
    }

    fn flush_ei(&mut self) {
        if let Err(errno) = self.converter.connection().flush() {
            let err = io::Error::from(errno);
            if !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                self.devices
                    .record_fatal(format!("EIS socket flush failed: {err}"));
            }
        }
    }

    fn drain_events_nonblocking(&mut self) {
        while self.devices.fatal_error().is_none() && self.poll_ei_once(Duration::ZERO) {}
    }

    fn drain_pending(&mut self) -> bool {
        let mut any = false;
        let mut saw_device_removed = false;
        while let Some(res) = self.ctx.pending_event() {
            any = true;
            if let reis::PendingRequestResult::Request(ev) = res {
                let _ = self.converter.handle_event(ev);
            }
        }
        while let Some(ev) = self.converter.next_event() {
            any = true;
            if matches!(ev, EiEvent::DeviceRemoved(_)) {
                saw_device_removed = true;
            }
            self.handle_ei_event(ev);
        }
        self.devices.finish_event_batch(saw_device_removed);
        any
    }

    fn handle_ei_revents(&mut self, revents: libc::c_short) -> bool {
        if (revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            self.devices
                .record_fatal("EIS socket error (POLLERR/POLLNVAL)".to_owned());
            return false;
        }
        if (revents & libc::POLLIN) != 0 {
            match self.devices.classify_read_result(self.ctx.read()) {
                ReadOutcome::DataReady => {
                    self.drain_pending();
                    return true;
                }
                ReadOutcome::RetryLater => return false,
                ReadOutcome::Fatal => return false,
            }
        }
        if (revents & libc::POLLHUP) != 0 {
            self.drain_pending();
            self.devices
                .record_fatal("EIS peer hung up (POLLHUP)".to_owned());
        }
        false
    }

    fn poll_ei_once(&mut self, timeout: Duration) -> bool {
        if self.drain_pending() {
            return true;
        }
        let mut pfd = libc::pollfd {
            fd: self.ctx.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: valid pointer to one stack `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc <= 0 || pfd.revents == 0 {
            return false;
        }
        self.handle_ei_revents(pfd.revents)
    }

    fn handle_ei_event(&mut self, ev: EiEvent) {
        match ev {
            EiEvent::SeatAdded(added) => {
                added.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Touch,
                );
                self.flush_ei();
            }
            EiEvent::DeviceAdded(added) => {
                let dev = added.device;
                let kb = dev.interface::<ei::Keyboard>();
                let pa = dev.interface::<ei::PointerAbsolute>();
                if pa.is_some() {
                    self.bind_regions(dev.regions());
                }
                let btn = dev.interface::<ei::Button>();
                let scr = dev.interface::<ei::Scroll>();
                let rel = dev.interface::<ei::Pointer>();
                self.devices.on_device_added(dev, kb, pa, btn, scr, rel);
            }
            EiEvent::DeviceResumed(resumed) => {
                let dev = resumed.device;
                let serial = self.converter.connection().serial();
                let seq = self.emulating_seq;
                self.emulating_seq = self.emulating_seq.wrapping_add(1).max(1);
                dev.device().start_emulating(serial, seq);

                let kb = dev.interface::<ei::Keyboard>();
                let pa = dev.interface::<ei::PointerAbsolute>();
                if pa.is_some() {
                    self.bind_regions(dev.regions());
                }
                let btn = dev.interface::<ei::Button>();
                let scr = dev.interface::<ei::Scroll>();
                let rel = dev.interface::<ei::Pointer>();
                self.devices.on_device_resumed(dev, kb, pa, btn, scr, rel);
                self.last_sent_abs = None;
                self.flush_ei();
            }
            EiEvent::DevicePaused(paused) => {
                let serial = self.converter.connection().serial();
                paused.device.device().stop_emulating(serial);
                // Keep device handles intact so a transient portal pause never black-holes input.
                self.devices.on_device_paused(&paused.device);
                self.last_sent_abs = None;
                self.flush_ei();
            }
            EiEvent::DeviceRemoved(removed) => {
                self.devices.on_device_removed(&removed.device);
                self.last_sent_abs = None;
            }
            EiEvent::Disconnected(disc) => {
                let detail = disc.explanation.as_deref().unwrap_or("no explanation");
                self.devices
                    .record_fatal(format!("EIS disconnected ({:?}): {detail}", disc.reason));
            }
            _ => {}
        }
    }

    fn bind_regions(&mut self, regions: &[Region]) {
        if regions.is_empty() {
            return;
        }
        let to_rect = |r: &Region| RegionRect {
            x: r.x as f32,
            y: r.y as f32,
            width: r.width as f32,
            height: r.height as f32,
        };
        for (idx, slot) in self.monitors.iter_mut().enumerate() {
            let matched = slot
                .mapping_id
                .as_deref()
                .and_then(|id| regions.iter().find(|r| r.mapping_id.as_deref() == Some(id)))
                .or_else(|| {
                    slot.position.and_then(|(px, py)| {
                        regions
                            .iter()
                            .find(|r| r.x as i32 == px && r.y as i32 == py)
                    })
                })
                .or_else(|| regions.get(idx))
                .or_else(|| regions.first());
            slot.region = matched.map(to_rect);
            log::info!(
                "g3d-desk EIS mon[{idx}] mapping_id={:?} pos={:?} -> region={:?}",
                slot.mapping_id,
                slot.position,
                slot.region
            );
        }
        self.last_sent_abs = None;
    }

    fn move_by(&mut self, dx: f32, dy: f32) {
        let serial = self.converter.connection().serial();
        let ts = self.now_us();
        let Some((dev, pointer)) = self.devices.active_pointer_rel() else {
            return;
        };
        pointer.motion_relative(dx, dy);
        dev.device().frame(serial, ts);
        // The pointer is no longer where the last coordinates put it.
        self.last_sent_abs = None;
        self.flush_ei();
    }

    fn send_abs_motion(&mut self, monitor_idx: Option<usize>, x: f32, y: f32) {
        let Some(slot) = monitor_idx.and_then(|i| self.monitors.get(i)) else {
            return;
        };
        let Some(region) = slot.region else {
            return;
        };
        let norm_x = (x / slot.desktop_w.max(1.0)).clamp(0.0, 1.0);
        let norm_y = (y / slot.desktop_h.max(1.0)).clamp(0.0, 1.0);
        let rx = region.x + norm_x * (region.width - 1.0).max(0.0);
        let ry = region.y + norm_y * (region.height - 1.0).max(0.0);
        if !should_emit_abs_motion(self.last_sent_abs, rx, ry) {
            return;
        }
        let serial = self.converter.connection().serial();
        let ts = self.now_us();
        let Some((dev, pa)) = self.devices.active_pointer_abs() else {
            return;
        };
        pa.motion_absolute(rx, ry);
        dev.device().frame(serial, ts);
        self.last_sent_abs = Some((rx, ry));
        self.flush_ei();
    }

    /// Inject one event, its coordinates on monitor `at` (`None`: where the pointer is).
    fn handle_input(&mut self, at: Option<usize>, event: SurfaceInput) {
        match event {
            SurfaceInput::Key {
                key,
                code,
                pressed,
                repeat,
                ..
            } => {
                if pressed && repeat {
                    return;
                }
                let Some(evdev) = w3c_to_evdev(code.as_deref(), &key) else {
                    return;
                };
                if !pressed && !self.pressed_keys.remove(&evdev) {
                    return;
                }
                let serial = self.converter.connection().serial();
                let ts = self.now_us();
                let Some((dev, kb)) = self.devices.active_keyboard() else {
                    return;
                };
                if pressed && !self.pressed_keys.insert(evdev) {
                    return;
                }
                let state = if pressed {
                    ei::keyboard::KeyState::Press
                } else {
                    ei::keyboard::KeyState::Released
                };
                kb.key(evdev, state);
                dev.device().frame(serial, ts);
                self.flush_ei();
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                self.send_abs_motion(at, x, y);
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                self.send_abs_motion(at, x, y);
                let Some(btn_code) = mouse_button_to_evdev(button) else {
                    return;
                };
                if !pressed {
                    self.pressed_buttons.remove(&btn_code);
                }
                let serial = self.converter.connection().serial();
                let ts = self.now_us();
                let Some((dev, btn)) = self.devices.active_button() else {
                    return;
                };
                if pressed {
                    self.pressed_buttons.insert(btn_code);
                }
                let state = if pressed {
                    ei::button::ButtonState::Press
                } else {
                    ei::button::ButtonState::Released
                };
                btn.button(btn_code, state);
                dev.device().frame(serial, ts);
                self.flush_ei();
            }
            SurfaceInput::Scroll { dx, dy, x, y, .. } => {
                self.send_abs_motion(at, x, y);
                let serial = self.converter.connection().serial();
                let ts = self.now_us();
                if let Some((dev, scr)) = self.devices.active_scroll() {
                    scr.scroll(-dx * 15.0, -dy * 15.0);
                    dev.device().frame(serial, ts);
                    self.flush_ei();
                }
            }
            SurfaceInput::PointerLeave => {
                self.last_sent_abs = None;
            }
            SurfaceInput::Paste(_)
            | SurfaceInput::ImePreedit { .. }
            | SurfaceInput::ImeCommit { .. } => {}
        }
    }

    fn release_all(&mut self) {
        self.drain_events_nonblocking();
        self.last_sent_abs = None;
        if self.devices.fatal_error().is_some() {
            self.pressed_keys.clear();
            self.pressed_buttons.clear();
            return;
        }
        let serial = self.converter.connection().serial();
        let ts = self.now_us();

        if !self.pressed_keys.is_empty() {
            let keys: Vec<u32> = self.pressed_keys.drain().collect();
            if let Some((dev, kb)) = self.devices.active_keyboard() {
                for evdev in keys {
                    kb.key(evdev, ei::keyboard::KeyState::Released);
                }
                dev.device().frame(serial, ts);
            }
        }
        if !self.pressed_buttons.is_empty() {
            let buttons: Vec<u32> = self.pressed_buttons.drain().collect();
            if let Some((dev, btn)) = self.devices.active_button() {
                for code in buttons {
                    btn.button(code, ei::button::ButtonState::Released);
                }
                dev.device().frame(serial, ts);
            }
        }
        self.flush_ei();
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::{Modifiers, MouseButton};

    use super::*;

    #[test]
    fn eis_device_pause_keeps_handles_until_resume_and_disconnect_or_empty_remove_is_fatal() {
        let mut tracker = EisDeviceTracker::<
            u32,
            &'static str,
            &'static str,
            &'static str,
            (),
            &'static str,
        >::default();

        // Bind keyboard (dev 1) and pointer+button (dev 2) on resume.
        tracker.on_device_resumed(1, Some("kb"), None, None, None, None);
        tracker.on_device_resumed(2, None, Some("ptr"), Some("btn"), None, None);
        assert!(tracker.active_keyboard().is_some());
        assert!(tracker.active_pointer_abs().is_some());
        assert!(tracker.active_button().is_some());
        assert!(tracker.fatal_error().is_none());

        // Transient DevicePaused MUST NOT drop handles and MUST NOT trigger a fatal error.
        tracker.on_device_paused(&2);
        assert!(
            tracker.has_pointer_abs() && tracker.has_button(),
            "DevicePaused must retain device handles"
        );
        assert!(
            tracker.active_pointer_abs().is_none() && tracker.active_button().is_none(),
            "paused devices must not emit frames while paused"
        );
        assert!(tracker.active_keyboard().is_some());
        assert!(tracker.fatal_error().is_none());

        // Subsequent DeviceResumed (even without re-supplying interfaces) unpauses the kept handle!
        tracker.on_device_resumed(2, None, None, None, None, None);
        assert_eq!(tracker.active_pointer_abs(), Some((&2, &"ptr")));
        assert_eq!(tracker.active_button(), Some((&2, &"btn")));
        assert!(tracker.fatal_error().is_none());

        // Removing one device while another remains is NOT fatal.
        tracker.on_device_removed(&2);
        tracker.finish_event_batch(true);
        assert!(tracker.fatal_error().is_none());
        assert!(tracker.has_keyboard());

        // Removing the last remaining input device IS fatal.
        tracker.on_device_removed(&1);
        tracker.finish_event_batch(true);
        assert!(
            tracker
                .fatal_error()
                .is_some_and(|e| e.contains("removed all input devices")),
            "removing all input devices must signal fatal error"
        );
    }

    #[test]
    fn a_relative_pointer_device_follows_pause_resume_and_removal() {
        let mut tracker =
            EisDeviceTracker::<u32, (), (), &'static str, (), &'static str>::default();
        tracker.on_device_added(3, None, None, Some("btn"), None, Some("rel"));
        assert!(tracker.active_pointer_rel().is_none(), "added, not resumed");
        tracker.on_device_resumed(3, None, None, None, None, None);
        assert_eq!(tracker.active_pointer_rel(), Some((&3, &"rel")));
        tracker.on_device_paused(&3);
        assert!(tracker.active_pointer_rel().is_none());
        tracker.on_device_removed(&3);
        tracker.finish_event_batch(true);
        assert!(tracker.fatal_error().is_some(), "it was the last device");
    }

    fn click(pressed: bool) -> SurfaceInput {
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed,
            x: 5.0,
            y: 6.0,
            mods: Modifiers::default(),
        }
    }

    #[test]
    fn a_relative_pointer_is_never_sent_to_the_coordinates_an_event_carries() {
        let motion = SurfaceInput::PointerMotion {
            x: 1.0,
            y: 2.0,
            mods: Modifiers::default(),
        };
        let wheel = SurfaceInput::Scroll {
            dx: 0.0,
            dy: 1.0,
            x: 5.0,
            y: 6.0,
            mods: Modifiers::default(),
        };
        let at = |event| {
            Some(EisCmd::Input {
                monitor_idx: 1,
                event,
            })
        };
        assert_eq!(input_command(1, true, motion.clone()), None);
        for event in [click(true), click(false), wheel] {
            assert_eq!(
                input_command(1, true, event.clone()),
                Some(EisCmd::InPlace(event.clone()))
            );
            assert_eq!(input_command(1, false, event.clone()), at(event));
        }
        assert_eq!(input_command(1, false, motion.clone()), at(motion));
    }

    #[test]
    fn queued_movements_add_up_and_do_not_cross_a_click() {
        let queue = EisCommandQueue::new().expect("queue");
        queue.push(EisCmd::MoveBy { dx: 1.0, dy: 2.0 }, false);
        queue.push(EisCmd::MoveBy { dx: 3.0, dy: -5.0 }, false);
        queue.push(EisCmd::InPlace(click(true)), false);
        queue.push(EisCmd::MoveBy { dx: 7.0, dy: 0.0 }, false);
        let got: Vec<EisCmd> = queue.state.lock().unwrap().queue.drain(..).collect();
        assert_eq!(
            got,
            [
                EisCmd::MoveBy { dx: 4.0, dy: -3.0 },
                EisCmd::InPlace(click(true)),
                EisCmd::MoveBy { dx: 7.0, dy: 0.0 },
            ]
        );
    }

    #[test]
    fn eis_read_error_distinguishes_wouldblock_interrupted_from_fatal_eof_and_reset() {
        let mut tracker = EisDeviceTracker::<u32, (), (), (), (), ()>::default();
        assert_eq!(
            tracker.classify_read_result(Err(io::Error::from(io::ErrorKind::WouldBlock))),
            ReadOutcome::RetryLater
        );
        assert_eq!(
            tracker.classify_read_result(Err(io::Error::from(io::ErrorKind::Interrupted))),
            ReadOutcome::RetryLater
        );
        // `reis::ei::Context::read()` returns `Ok(0)` on `WOULDBLOCK`, NOT EOF.
        assert_eq!(tracker.classify_read_result(Ok(0)), ReadOutcome::RetryLater);
        assert!(tracker.fatal_error().is_none());

        assert_eq!(
            tracker.classify_read_result(Err(io::Error::from(io::ErrorKind::UnexpectedEof))),
            ReadOutcome::Fatal
        );
        assert!(tracker.fatal_error().is_some());

        let mut tracker2 = EisDeviceTracker::<u32, (), (), (), (), ()>::default();
        assert_eq!(
            tracker2.classify_read_result(Err(io::Error::from(io::ErrorKind::ConnectionReset))),
            ReadOutcome::Fatal
        );
        assert!(tracker2.fatal_error().is_some());

        let mut tracker3 = EisDeviceTracker::<u32, (), (), (), (), ()>::default();
        assert_eq!(
            tracker3.classify_read_result(Err(io::Error::from(io::ErrorKind::BrokenPipe))),
            ReadOutcome::Fatal
        );
        assert!(tracker3.fatal_error().is_some());
    }

    fn complete_mock_eis_handshake(
        srv_stream: UnixStream,
    ) -> (reis::eis::Context, reis::handshake::EisHandshakeResp) {
        let ctx = reis::eis::Context::new(srv_stream).expect("eis::Context::new");
        let mut handshaker = reis::handshake::EisHandshaker::new(&ctx, 1);
        loop {
            match ctx.read() {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd: ctx.as_fd().as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: valid 1-element stack pollfd.
                    let _ = unsafe { libc::poll(&mut pfd, 1, 50) };
                }
                Err(e) => panic!("mock EIS handshake read failed: {e}"),
            }
            while let Some(res) = ctx.pending_request() {
                if let reis::PendingRequestResult::Request(req) = res {
                    if let Some(resp) = handshaker.handle_request(req).expect("handle_request") {
                        let _ = ctx.flush();
                        return (ctx, resp);
                    }
                }
            }
            let _ = ctx.flush();
        }
    }

    #[test]
    fn eis_hub_peer_socket_drop_triggers_pollhup_on_fatal_and_sink_fatal_error() {
        let (srv_sock, cli_sock) = UnixStream::pair().expect("pair");
        let (drop_tx, drop_rx) = mpsc::sync_channel::<()>(1);
        let srv = thread::spawn(move || {
            let (ctx, resp) = complete_mock_eis_handshake(srv_sock);
            let _ = drop_rx.recv_timeout(Duration::from_secs(3));
            drop(resp);
            drop(ctx);
        });

        let (fatal_tx, fatal_rx) = mpsc::sync_channel::<String>(1);
        let hub = EisHub::connect_with_ready_timeout(
            cli_sock.into(),
            vec![EisMonitorTarget {
                desktop_w: 1920,
                desktop_h: 1080,
                mapping_id: None,
                position: None,
            }],
            Some(Box::new(move |err| {
                let _ = fatal_tx.send(err);
            })),
            Duration::from_millis(10),
        )
        .expect("EisHub::connect");
        let sink = hub.monitor_sink(0);
        assert!(hub.fatal_error().is_none());
        assert!(sink.fatal_error().is_none());

        // Drop the peer EIS socket -> worker MUST wake on POLLHUP/EOF and fire on_fatal.
        let _ = drop_tx.send(());
        let err = fatal_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("on_fatal must fire when EIS peer drops socket");
        assert!(
            hub.fatal_error().is_some(),
            "hub.fatal_error() must be set after peer drop"
        );
        assert_eq!(sink.fatal_error().as_deref(), Some(err.as_str()));
        srv.join().expect("mock server joined");
    }

    #[test]
    fn eis_hub_disconnected_event_triggers_on_fatal_with_explanation() {
        let (srv_sock, cli_sock) = UnixStream::pair().expect("pair");
        let (send_tx, send_rx) = mpsc::sync_channel::<()>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let srv = thread::spawn(move || {
            let (ctx, resp) = complete_mock_eis_handshake(srv_sock);
            let _ = send_rx.recv_timeout(Duration::from_secs(3));
            // Keep socket open while sending an explicit protocol Disconnected event.
            resp.connection.disconnected(
                2,
                reis::eis::connection::DisconnectReason::Error,
                Some("portal revoked"),
            );
            let _ = ctx.flush();
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
            drop(resp);
            drop(ctx);
        });

        let (fatal_tx, fatal_rx) = mpsc::sync_channel::<String>(1);
        let hub = EisHub::connect_with_ready_timeout(
            cli_sock.into(),
            vec![EisMonitorTarget {
                desktop_w: 1920,
                desktop_h: 1080,
                mapping_id: None,
                position: None,
            }],
            Some(Box::new(move |err| {
                let _ = fatal_tx.send(err);
            })),
            Duration::from_millis(10),
        )
        .expect("EisHub::connect");
        let sink = hub.monitor_sink(0);

        let _ = send_tx.send(());
        let err = fatal_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("on_fatal must fire on EiEvent::Disconnected");
        assert!(
            err.contains("portal revoked"),
            "fatal message must preserve Disconnected explanation, got: {err}"
        );
        assert_eq!(sink.fatal_error().as_deref(), Some(err.as_str()));
        let _ = done_tx.send(());
        srv.join().expect("mock server joined");
    }

    #[test]
    fn eis_command_queue_coalesces_motion_bursts_while_preserving_button_scroll_key_order() {
        let q = EisCommandQueue::new().expect("queue");
        let mods = Modifiers::default();

        // Rapid burst of 10 pointer moves before a click -> collapses to the single latest move.
        for i in 1..=10 {
            q.push(
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: (i * 10) as f32,
                        y: (i * 5) as f32,
                        mods,
                    },
                },
                false,
            );
        }
        // Button press at (100, 50).
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 100.0,
                    y: 50.0,
                    mods,
                },
            },
            false,
        );
        // Drag motion burst -> collapses to latest drag coordinate AFTER button press.
        for i in 1..=5 {
            q.push(
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: 100.0 + (i * 20) as f32,
                        y: 50.0,
                        mods,
                    },
                },
                false,
            );
        }
        // Button release at (200, 50) (non-droppable).
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: false,
                    x: 200.0,
                    y: 50.0,
                    mods,
                },
            },
            true,
        );
        // Motion -> Key -> Motion -> Scroll -> Motion: every boundary stays strictly ordered.
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::PointerMotion {
                    x: 210.0,
                    y: 60.0,
                    mods,
                },
            },
            false,
        );
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::PointerMotion {
                    x: 220.0,
                    y: 70.0,
                    mods,
                },
            },
            false,
        );
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::Key {
                    key: "a".to_owned(),
                    code: Some("KeyA".to_owned()),
                    text: Some("a".to_owned()),
                    pressed: true,
                    repeat: false,
                    mods,
                },
            },
            false,
        );
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::PointerMotion {
                    x: 230.0,
                    y: 80.0,
                    mods,
                },
            },
            false,
        );
        q.push(
            EisCmd::Input {
                monitor_idx: 0,
                event: SurfaceInput::Scroll {
                    dx: 0.0,
                    dy: -1.0,
                    x: 230.0,
                    y: 80.0,
                    mods,
                },
            },
            false,
        );

        let mut drained = Vec::new();
        while let Some(cmd) = q.pop_front() {
            drained.push(cmd);
        }
        assert_eq!(
            drained,
            vec![
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: 100.0,
                        y: 50.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerButton {
                        button: MouseButton::Left,
                        pressed: true,
                        x: 100.0,
                        y: 50.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: 200.0,
                        y: 50.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerButton {
                        button: MouseButton::Left,
                        pressed: false,
                        x: 200.0,
                        y: 50.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: 220.0,
                        y: 70.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::Key {
                        key: "a".to_owned(),
                        code: Some("KeyA".to_owned()),
                        text: Some("a".to_owned()),
                        pressed: true,
                        repeat: false,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::PointerMotion {
                        x: 230.0,
                        y: 80.0,
                        mods,
                    },
                },
                EisCmd::Input {
                    monitor_idx: 0,
                    event: SurfaceInput::Scroll {
                        dx: 0.0,
                        dy: -1.0,
                        x: 230.0,
                        y: 80.0,
                        mods,
                    },
                },
            ]
        );
    }

    #[test]
    fn abs_motion_dedup_skips_identical_coordinates_and_emits_on_change() {
        assert!(should_emit_abs_motion(None, 100.0, 200.0));
        assert!(!should_emit_abs_motion(Some((100.0, 200.0)), 100.0, 200.0));
        assert!(should_emit_abs_motion(Some((100.0, 200.0)), 101.0, 200.0));
        assert!(should_emit_abs_motion(Some((100.0, 200.0)), 100.0, 200.5));
    }
}
