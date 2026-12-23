//! Multi-monitor pure-Rust `reis` 0.7 EIS (`libei`) input hub over `RemoteDesktop.ConnectToEIS`.
//!
//! One EIS connection serves every monitor stream in a portal session: each monitor pane gets its
//! own [`EisMonitorSink`] tagged with `monitor_idx`, mapping pointer coordinates directly into
//! that monitor's matched EIS [`Region`] (`mapping_id` or desktop position) while sharing one
//! held-key set that releases cleanly on `ReleaseKeys` and shutdown (0 stuck keys).

use std::collections::HashSet;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_media::keymap::{mouse_button_to_evdev, w3c_to_evdev};
use glyph_port::SurfaceInput;
use reis::ei;
use reis::event::{Device, DeviceCapability, EiEvent, EiEventConverter, Region};
use reis::handshake::ei_handshake_blocking;

use crate::session::InputSink;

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
    ReleaseAll,
    Shutdown,
}

struct EisHubInner {
    tx: mpsc::SyncSender<EisCmd>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for EisHubInner {
    fn drop(&mut self) {
        let _ = self.tx.send(EisCmd::Shutdown);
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
    /// # Errors
    /// Returns an error if the EI handshake fails.
    pub fn connect(eis_fd: OwnedFd, targets: Vec<EisMonitorTarget>) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<EisCmd>(512);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        // Keep a cloned UnixStream handle so a 3 s handshake timeout can `shutdown(2)` the
        // underlying EIS socket and unblock `ei_handshake_blocking`'s `poll(None)` immediately (D6).
        let stream = UnixStream::from(eis_fd);
        let shutdown_ctl = stream.try_clone().ok();

        let join = thread::Builder::new()
            .name("g3d-desk-eis".to_owned())
            .spawn(move || match EisWorker::connect(stream, targets) {
                Ok(mut worker) => {
                    let _ = ready_tx.send(Ok(()));
                    worker.run(rx);
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                }
            })
            .map_err(|e| format!("spawn EIS thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self(Arc::new(EisHubInner {
                tx,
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
                let _ = tx.try_send(EisCmd::Shutdown);
                let _ = join.join();
                Err("timed out waiting for EIS handshake".to_owned())
            }
        }
    }

    /// Create a per-monitor [`InputSink`] bound to `monitor_idx`.
    #[must_use]
    pub fn monitor_sink(&self, monitor_idx: usize) -> Box<dyn InputSink> {
        Box::new(EisMonitorSink {
            hub: self.clone(),
            monitor_idx,
        })
    }
}

struct EisMonitorSink {
    hub: EisHub,
    monitor_idx: usize,
}

impl InputSink for EisMonitorSink {
    fn set_desktop_size(&mut self, width: u16, height: u16) {
        let _ = self.hub.0.tx.try_send(EisCmd::SetDesktopSize {
            monitor_idx: self.monitor_idx,
            width,
            height,
        });
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        // Key-up and button-up releases are NEVER droppable (m1: prevents stuck autorepeating keys
        // if pointer motion fills the channel).
        let is_release = matches!(
            event,
            SurfaceInput::Key { pressed: false, .. }
                | SurfaceInput::PointerButton { pressed: false, .. }
        );
        let cmd = EisCmd::Input {
            monitor_idx: self.monitor_idx,
            event,
        };
        if is_release {
            let _ = self.hub.0.tx.send(cmd);
        } else {
            let _ = self.hub.0.tx.try_send(cmd);
        }
    }

    fn release_all(&mut self) {
        let _ = self.hub.0.tx.send(EisCmd::ReleaseAll);
    }
}

struct MonitorSlot {
    desktop_w: f32,
    desktop_h: f32,
    mapping_id: Option<String>,
    position: Option<(i32, i32)>,
    region: Option<RegionRect>,
}

struct EisWorker {
    ctx: ei::Context,
    converter: EiEventConverter,
    keyboard_dev: Option<(Device, ei::Keyboard)>,
    pointer_abs_dev: Option<(Device, ei::PointerAbsolute)>,
    button_dev: Option<(Device, ei::Button)>,
    scroll_dev: Option<(Device, ei::Scroll)>,
    emulating_seq: u32,
    monitors: Vec<MonitorSlot>,
    pressed_keys: HashSet<u32>,
    pressed_buttons: HashSet<u32>,
    start_instant: Instant,
}

impl EisWorker {
    fn connect(stream: UnixStream, targets: Vec<EisMonitorTarget>) -> Result<Self, String> {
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
            keyboard_dev: None,
            pointer_abs_dev: None,
            button_dev: None,
            scroll_dev: None,
            emulating_seq: 1,
            monitors,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            start_instant: Instant::now(),
        };

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline
            && (worker.keyboard_dev.is_none() || worker.pointer_abs_dev.is_none())
        {
            if !worker.poll_once(Duration::from_millis(25))
                && (worker.keyboard_dev.is_some() || worker.pointer_abs_dev.is_some())
            {
                break;
            }
        }

        let matched_regions = worker
            .monitors
            .iter()
            .filter(|m| m.region.is_some())
            .count();
        log::info!(
            "g3d-desk EIS ready: keyboard={} pointer_abs={} button={} scroll={} regions={}/{}",
            worker.keyboard_dev.is_some(),
            worker.pointer_abs_dev.is_some(),
            worker.button_dev.is_some(),
            worker.scroll_dev.is_some(),
            matched_regions,
            worker.monitors.len(),
        );
        Ok(worker)
    }

    fn run(&mut self, rx: mpsc::Receiver<EisCmd>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(EisCmd::SetDesktopSize {
                    monitor_idx,
                    width,
                    height,
                }) => {
                    if let Some(slot) = self.monitors.get_mut(monitor_idx) {
                        slot.desktop_w = f32::from(width.max(1));
                        slot.desktop_h = f32::from(height.max(1));
                    }
                }
                Ok(EisCmd::Input { monitor_idx, event }) => self.handle_input(monitor_idx, event),
                Ok(EisCmd::ReleaseAll) => self.release_all(),
                Ok(EisCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.release_all();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.drain_events_nonblocking();
                }
            }
        }
    }

    fn now_us(&self) -> u64 {
        self.start_instant.elapsed().as_micros() as u64
    }

    fn drain_events_nonblocking(&mut self) {
        while self.poll_once(Duration::ZERO) {}
    }

    fn drain_pending(&mut self) -> bool {
        let mut any = false;
        while let Some(res) = self.ctx.pending_event() {
            any = true;
            if let reis::PendingRequestResult::Request(ev) = res {
                let _ = self.converter.handle_event(ev);
            }
        }
        while let Some(ev) = self.converter.next_event() {
            any = true;
            self.handle_ei_event(ev);
        }
        any
    }

    fn poll_once(&mut self, timeout: Duration) -> bool {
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
        if rc <= 0 || (pfd.revents & libc::POLLIN) == 0 {
            return false;
        }
        if self.ctx.read().is_err() {
            return false;
        }
        self.drain_pending();
        true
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
                let _ = self.converter.connection().flush();
            }
            EiEvent::DeviceResumed(resumed) => {
                let dev = resumed.device;
                let serial = self.converter.connection().serial();
                let seq = self.emulating_seq;
                self.emulating_seq = self.emulating_seq.wrapping_add(1).max(1);
                dev.device().start_emulating(serial, seq);

                if let Some(kb) = dev.interface::<ei::Keyboard>() {
                    self.keyboard_dev = Some((dev.clone(), kb));
                }
                if let Some(pa) = dev.interface::<ei::PointerAbsolute>() {
                    self.bind_regions(dev.regions());
                    self.pointer_abs_dev = Some((dev.clone(), pa));
                }
                if let Some(btn) = dev.interface::<ei::Button>() {
                    self.button_dev = Some((dev.clone(), btn));
                }
                if let Some(scr) = dev.interface::<ei::Scroll>() {
                    self.scroll_dev = Some((dev, scr));
                }
                let _ = self.converter.connection().flush();
            }
            EiEvent::DevicePaused(paused) => {
                let serial = self.converter.connection().serial();
                paused.device.device().stop_emulating(serial);
                let _ = self.converter.connection().flush();
                self.drop_device_ref(&paused.device);
            }
            EiEvent::DeviceRemoved(removed) => {
                self.drop_device_ref(&removed.device);
            }
            _ => {}
        }
    }

    fn drop_device_ref(&mut self, dev: &Device) {
        if self.keyboard_dev.as_ref().is_some_and(|(d, _)| d == dev) {
            self.keyboard_dev = None;
        }
        if self.pointer_abs_dev.as_ref().is_some_and(|(d, _)| d == dev) {
            self.pointer_abs_dev = None;
        }
        if self.button_dev.as_ref().is_some_and(|(d, _)| d == dev) {
            self.button_dev = None;
        }
        if self.scroll_dev.as_ref().is_some_and(|(d, _)| d == dev) {
            self.scroll_dev = None;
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
    }

    fn send_abs_motion(&mut self, monitor_idx: usize, x: f32, y: f32) {
        let Some((ref dev, ref pa)) = self.pointer_abs_dev else {
            return;
        };
        let Some(slot) = self.monitors.get(monitor_idx) else {
            return;
        };
        let Some(region) = slot.region else {
            return;
        };
        let norm_x = (x / slot.desktop_w.max(1.0)).clamp(0.0, 1.0);
        let norm_y = (y / slot.desktop_h.max(1.0)).clamp(0.0, 1.0);
        let rx = region.x + norm_x * (region.width - 1.0).max(0.0);
        let ry = region.y + norm_y * (region.height - 1.0).max(0.0);
        let serial = self.converter.connection().serial();
        pa.motion_absolute(rx, ry);
        dev.device().frame(serial, self.now_us());
        let _ = self.converter.connection().flush();
    }

    fn handle_input(&mut self, monitor_idx: usize, event: SurfaceInput) {
        self.drain_events_nonblocking();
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
                if pressed {
                    if !self.pressed_keys.insert(evdev) {
                        return;
                    }
                } else if !self.pressed_keys.remove(&evdev) {
                    return;
                }
                if let Some((ref dev, ref kb)) = self.keyboard_dev {
                    let state = if pressed {
                        ei::keyboard::KeyState::Press
                    } else {
                        ei::keyboard::KeyState::Released
                    };
                    let serial = self.converter.connection().serial();
                    kb.key(evdev, state);
                    dev.device().frame(serial, self.now_us());
                    let _ = self.converter.connection().flush();
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                self.send_abs_motion(monitor_idx, x, y);
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                self.send_abs_motion(monitor_idx, x, y);
                let Some(btn_code) = mouse_button_to_evdev(button) else {
                    return;
                };
                if pressed {
                    self.pressed_buttons.insert(btn_code);
                } else {
                    self.pressed_buttons.remove(&btn_code);
                }
                if let Some((ref dev, ref btn)) = self.button_dev {
                    let state = if pressed {
                        ei::button::ButtonState::Press
                    } else {
                        ei::button::ButtonState::Released
                    };
                    let serial = self.converter.connection().serial();
                    btn.button(btn_code, state);
                    dev.device().frame(serial, self.now_us());
                    let _ = self.converter.connection().flush();
                }
            }
            SurfaceInput::Scroll { dx, dy, x, y, .. } => {
                self.send_abs_motion(monitor_idx, x, y);
                if let Some((ref dev, ref scr)) = self.scroll_dev {
                    let serial = self.converter.connection().serial();
                    scr.scroll(-dx * 15.0, -dy * 15.0);
                    dev.device().frame(serial, self.now_us());
                    let _ = self.converter.connection().flush();
                }
            }
            SurfaceInput::PointerLeave | SurfaceInput::Paste(_) => {}
        }
    }

    fn release_all(&mut self) {
        self.drain_events_nonblocking();
        let serial = self.converter.connection().serial();
        let ts = self.now_us();

        if !self.pressed_keys.is_empty() {
            let keys: Vec<u32> = self.pressed_keys.drain().collect();
            if let Some((ref dev, ref kb)) = self.keyboard_dev {
                for evdev in keys {
                    kb.key(evdev, ei::keyboard::KeyState::Released);
                }
                dev.device().frame(serial, ts);
            }
        }
        if !self.pressed_buttons.is_empty() {
            let buttons: Vec<u32> = self.pressed_buttons.drain().collect();
            if let Some((ref dev, ref btn)) = self.button_dev {
                for code in buttons {
                    btn.button(code, ei::button::ButtonState::Released);
                }
                dev.device().frame(serial, ts);
            }
        }
        let _ = self.converter.connection().flush();
    }
}
