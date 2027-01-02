//! wl_seat: pointer and keyboard focus and event delivery.
use super::*;
use crate::xkb::{Layout, Tracker};
use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};

#[derive(Clone, Copy, Debug)]
pub(crate) struct PointerConstraint {
    pub client: ClientId,
    pub obj_id: u32,
    pub surface: u32,
    /// `true` = `zwp_locked_pointer_v1`, `false` = `zwp_confined_pointer_v1`.
    pub locked: bool,
    pub lifetime: u32,
    pub active: bool,
    pub spent: bool,
}

pub(crate) struct InputState {
    tracker: Tracker,
    keymap: std::fs::File,
    keymap_size: u32,
    pointers: HashMap<ClientId, Vec<u32>>,
    rel_pointers: HashMap<ClientId, Vec<u32>>,
    pub(crate) constraints: Vec<PointerConstraint>,
    keyboards: HashMap<ClientId, Vec<u32>>,
    pub pointer_focus: Option<SurfKey>,
    pub kb_focus: Option<SurfKey>,
    /// Latest pointer button press `(client, serial)` for validating `xdg_toplevel.{move,resize}`.
    pub last_button_press: Option<(ClientId, u32)>,
}

impl InputState {
    pub fn new(layout: &'static Layout) -> std::io::Result<Self> {
        let bytes = crate::xkb::text::keymap_bytes(layout);
        // SAFETY: a NUL-terminated name literal and valid flags; the result is checked below.
        let fd = unsafe {
            crate::linux::sys::memfd_create(c"xkb-keymap".as_ptr(), crate::linux::sys::MFD_CLOEXEC)
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: memfd_create returned a fresh fd (checked non-negative) that nothing else owns.
        let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        file.write_all(&bytes)?;
        Ok(Self {
            tracker: Tracker::new(layout),
            keymap: file,
            keymap_size: bytes.len() as u32,
            pointers: HashMap::new(),
            rel_pointers: HashMap::new(),
            constraints: Vec::new(),
            keyboards: HashMap::new(),
            pointer_focus: None,
            kb_focus: None,
            last_button_press: None,
        })
    }
    pub fn client_gone(&mut self, c: ClientId) {
        self.pointers.remove(&c);
        self.rel_pointers.remove(&c);
        self.constraints.retain(|pc| pc.client != c);
        self.keyboards.remove(&c);
        if self.pointer_focus.is_some_and(|k| k.0 == c) {
            self.pointer_focus = None;
        }
        if self.last_button_press.is_some_and(|(bc, _)| bc == c) {
            self.last_button_press = None;
        }
        if self.kb_focus.is_some_and(|k| k.0 == c) {
            self.kb_focus = None;
        }
    }
    pub fn surface_gone(&mut self, k: SurfKey) -> bool {
        let had_active_constraint = self
            .constraints
            .iter()
            .any(|pc| pc.client == k.0 && pc.surface == k.1 && pc.active);
        self.constraints
            .retain(|pc| !(pc.client == k.0 && pc.surface == k.1));
        if self.pointer_focus == Some(k) {
            self.pointer_focus = None;
            self.last_button_press = None;
        }
        if self.kb_focus == Some(k) {
            self.kb_focus = None;
        }
        had_active_constraint
    }
    pub fn pointer_gone(&mut self, c: ClientId, id: u32) {
        if let Some(v) = self.pointers.get_mut(&c) {
            v.retain(|&p| p != id);
        }
    }
    pub fn rel_pointer_add(&mut self, c: ClientId, id: u32) {
        self.rel_pointers.entry(c).or_default().push(id);
    }
    pub fn rel_pointer_gone(&mut self, c: ClientId, id: u32) {
        if let Some(v) = self.rel_pointers.get_mut(&c) {
            v.retain(|&p| p != id);
        }
    }
    pub fn has_constraint(&self, k: SurfKey) -> bool {
        self.constraints
            .iter()
            .any(|pc| pc.client == k.0 && pc.surface == k.1)
    }
    pub fn constraint_gone(&mut self, c: ClientId, id: u32) -> Option<SurfKey> {
        let idx = self
            .constraints
            .iter()
            .position(|pc| pc.client == c && pc.obj_id == id)?;
        let removed = self.constraints.swap_remove(idx);
        removed.active.then_some((c, removed.surface))
    }
    pub fn keyboard_gone(&mut self, c: ClientId, id: u32) {
        if let Some(v) = self.keyboards.get_mut(&c) {
            v.retain(|&p| p != id);
        }
    }
}

impl Compositor {
    pub(crate) fn seat_request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &[Value],
    ) {
        match op {
            wl_seat::REQ_GET_POINTER => {
                let id = a[0].as_uint();
                self.objs.insert((c, id), Obj::Pointer);
                self.input.pointers.entry(c).or_default().push(id);
                if let Some(k) = self.input.pointer_focus {
                    if k.0 == c && self.surface_is_live(core, k) {
                        let serial = core.next_serial();
                        let _ = core.send(
                            c,
                            id,
                            wl_pointer::EVT_ENTER,
                            vec![
                                Value::Uint(serial),
                                Value::Object(k.1),
                                Value::fixed(0.0),
                                Value::fixed(0.0),
                            ],
                        );
                        let _ = core.send(c, id, wl_pointer::EVT_FRAME, vec![]);
                    }
                }
            }
            wl_seat::REQ_GET_KEYBOARD => {
                let id = a[0].as_uint();
                self.objs.insert((c, id), Obj::Keyboard);
                self.input.keyboards.entry(c).or_default().push(id);
                if let Ok(fd) = self.input.keymap.try_clone() {
                    let _ = core.send(
                        c,
                        id,
                        wl_keyboard::EVT_KEYMAP,
                        vec![
                            Value::Uint(1),
                            Value::Fd(fd.into()),
                            Value::Uint(self.input.keymap_size),
                        ],
                    );
                }
                let _ = core.send(
                    c,
                    id,
                    wl_keyboard::EVT_REPEAT_INFO,
                    vec![Value::Int(25), Value::Int(600)],
                );
                if let Some(k) = self.input.kb_focus {
                    if k.0 == c && self.surface_is_live(core, k) {
                        let serial = core.next_serial();
                        let keys: Vec<u8> = self
                            .input
                            .tracker
                            .pressed()
                            .iter()
                            .flat_map(|&code| (code as u32).to_ne_bytes())
                            .collect();
                        let _ = core.send(
                            c,
                            id,
                            wl_keyboard::EVT_ENTER,
                            vec![Value::Uint(serial), Value::Object(k.1), Value::Array(keys)],
                        );
                        let m = self.input.tracker.state();
                        let mod_serial = core.next_serial();
                        let _ = core.send(
                            c,
                            id,
                            wl_keyboard::EVT_MODIFIERS,
                            vec![
                                Value::Uint(mod_serial),
                                Value::Uint(m.depressed),
                                Value::Uint(m.latched),
                                Value::Uint(m.locked),
                                Value::Uint(m.group),
                            ],
                        );
                    }
                }
            }
            _ => {
                let _ = o;
            }
        }
    }

    fn pointers_of(&self, c: ClientId) -> Vec<u32> {
        self.input.pointers.get(&c).cloned().unwrap_or_default()
    }
    fn rel_pointers_of(&self, c: ClientId) -> Vec<u32> {
        self.input.rel_pointers.get(&c).cloned().unwrap_or_default()
    }
    fn keyboards_of(&self, c: ClientId) -> Vec<u32> {
        self.input.keyboards.get(&c).cloned().unwrap_or_default()
    }

    /// Activate any unspent pointer constraint waiting on `k` (called on `pointer_enter` and on
    /// `lock_pointer`/`confine_pointer` when `k` already holds pointer focus).
    pub(crate) fn activate_pointer_constraint(&mut self, core: &mut Core, k: SurfKey) {
        let mut activated: Option<(ClientId, u32, bool)> = None;
        for pc in &mut self.input.constraints {
            if pc.client == k.0 && pc.surface == k.1 && !pc.active && !pc.spent {
                pc.active = true;
                activated = Some((pc.client, pc.obj_id, pc.locked));
                break;
            }
        }
        if let Some((c, obj_id, locked)) = activated {
            let ev = if locked {
                zwp_locked_pointer_v1::EVT_LOCKED
            } else {
                zwp_confined_pointer_v1::EVT_CONFINED
            };
            let _ = core.send(c, obj_id, ev, vec![]);
            self.events.push(UiEvent::PointerConstraint {
                surface: k,
                locked: true,
            });
        }
    }

    /// Deactivate any active pointer constraint on `k` (called on `pointer_leave`).
    pub(crate) fn deactivate_pointer_constraint(&mut self, core: &mut Core, k: SurfKey) {
        let mut deactivated: Option<(ClientId, u32, bool)> = None;
        for pc in &mut self.input.constraints {
            if pc.client == k.0 && pc.surface == k.1 && pc.active {
                pc.active = false;
                if pc.lifetime == zwp_pointer_constraints_v1::LIFETIME_ONESHOT {
                    pc.spent = true;
                }
                deactivated = Some((pc.client, pc.obj_id, pc.locked));
                break;
            }
        }
        if let Some((c, obj_id, locked)) = deactivated {
            let ev = if locked {
                zwp_locked_pointer_v1::EVT_UNLOCKED
            } else {
                zwp_confined_pointer_v1::EVT_UNCONFINED
            };
            let _ = core.send(c, obj_id, ev, vec![]);
            self.events.push(UiEvent::PointerConstraint {
                surface: k,
                locked: false,
            });
        }
    }

    /// True iff `k` is currently a live `wl_surface` object owned by client `k.0`.
    pub(crate) fn surface_is_live(&self, core: &Core, k: SurfKey) -> bool {
        matches!(self.objs.get(&k), Some(Obj::Surface(_)))
            && core
                .obj(k.0, k.1)
                .is_some_and(|o| o.iface.name == "wl_surface")
    }

    /// True iff `k` is a live `wl_surface` with an `xdg_toplevel` or `xdg_popup` role.
    pub(crate) fn has_live_xdg(&self, core: &Core, k: SurfKey) -> bool {
        if !self.surface_is_live(core, k) {
            return false;
        }
        let Some(Obj::Surface(s)) = self.objs.get(&k) else {
            return false;
        };
        s.xdg.is_some_and(|xid| {
            matches!(
                self.objs.get(&(k.0, xid)),
                Some(Obj::XdgSurface(x)) if !matches!(x.role, xdg::Role::None)
            )
        })
    }

    /// Pointer enters `k` at surface-local (x, y), leaving the previous surface.
    pub fn pointer_enter(&mut self, core: &mut Core, k: SurfKey, x: f64, y: f64) {
        if !self.surface_is_live(core, k) {
            return;
        }
        if self.input.pointer_focus == Some(k) {
            return;
        }
        self.pointer_leave(core);
        let serial = core.next_serial();
        for p in self.pointers_of(k.0) {
            let _ = core.send(
                k.0,
                p,
                wl_pointer::EVT_ENTER,
                vec![
                    Value::Uint(serial),
                    Value::Object(k.1),
                    Value::fixed(x),
                    Value::fixed(y),
                ],
            );
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
        self.input.pointer_focus = Some(k);
        self.activate_pointer_constraint(core, k);
    }
    pub fn pointer_leave(&mut self, core: &mut Core) {
        let Some(k) = self.input.pointer_focus.take() else {
            return;
        };
        self.deactivate_pointer_constraint(core, k);
        if !self.surface_is_live(core, k) {
            return;
        }
        let serial = core.next_serial();
        for p in self.pointers_of(k.0) {
            let _ = core.send(
                k.0,
                p,
                wl_pointer::EVT_LEAVE,
                vec![Value::Uint(serial), Value::Object(k.1)],
            );
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
    }
    pub fn pointer_motion(&mut self, core: &mut Core, time: u32, x: f64, y: f64) {
        let Some(k) = self.input.pointer_focus else {
            return;
        };
        if !self.surface_is_live(core, k) {
            self.input.pointer_focus = None;
            return;
        }
        for p in self.pointers_of(k.0) {
            let _ = core.send(
                k.0,
                p,
                wl_pointer::EVT_MOTION,
                vec![Value::Uint(time), Value::fixed(x), Value::fixed(y)],
            );
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
    }

    /// Deliver a `zwp_relative_pointer_v1.relative_motion` event to the focused client's bound
    /// relative pointer object(s), followed by `wl_pointer.frame`.
    pub fn pointer_relative_motion(
        &mut self,
        core: &mut Core,
        time_us: u64,
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
    ) {
        let Some(k) = self.input.pointer_focus else {
            return;
        };
        if !self.surface_is_live(core, k) {
            self.input.pointer_focus = None;
            return;
        }
        let rels = self.rel_pointers_of(k.0);
        if rels.is_empty() {
            return;
        }
        let hi = (time_us >> 32) as u32;
        let lo = time_us as u32;
        for rp in rels {
            let _ = core.send(
                k.0,
                rp,
                zwp_relative_pointer_v1::EVT_RELATIVE_MOTION,
                vec![
                    Value::Uint(hi),
                    Value::Uint(lo),
                    Value::fixed(dx),
                    Value::fixed(dy),
                    Value::fixed(dx_unaccel),
                    Value::fixed(dy_unaccel),
                ],
            );
        }
        for p in self.pointers_of(k.0) {
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
    }
    /// `button` is an evdev code (BTN_LEFT = 0x110). Returns the serial used.
    pub fn pointer_button(
        &mut self,
        core: &mut Core,
        time: u32,
        button: u32,
        pressed: bool,
    ) -> u32 {
        let serial = core.next_serial();
        let Some(k) = self.input.pointer_focus else {
            return serial;
        };
        if !self.surface_is_live(core, k) {
            self.input.pointer_focus = None;
            self.input.last_button_press = None;
            return serial;
        }
        if pressed {
            self.input.last_button_press = Some((k.0, serial));
        } else if self
            .input
            .last_button_press
            .is_some_and(|(bc, _)| bc == k.0)
        {
            self.input.last_button_press = None;
        }
        for p in self.pointers_of(k.0) {
            let _ = core.send(
                k.0,
                p,
                wl_pointer::EVT_BUTTON,
                vec![
                    Value::Uint(serial),
                    Value::Uint(time),
                    Value::Uint(button),
                    Value::Uint(pressed as u32),
                ],
            );
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
        serial
    }
    /// Smooth scroll on both axes in one pointer frame (`dx` horizontal, `dy` vertical, surface units).
    pub fn pointer_scroll(&mut self, core: &mut Core, time: u32, dx: f64, dy: f64) {
        let Some(k) = self.input.pointer_focus else {
            return;
        };
        if !self.surface_is_live(core, k) {
            self.input.pointer_focus = None;
            return;
        }
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        for p in self.pointers_of(k.0) {
            let ver = core.obj(k.0, p).map_or(1, |o| o.version);
            // axis_source "continuous" (2): a smooth device, no wheel clicks.
            if ver >= 5 {
                let _ = core.send(k.0, p, wl_pointer::EVT_AXIS_SOURCE, vec![Value::Uint(2)]);
            }
            if dy != 0.0 {
                let _ = core.send(
                    k.0,
                    p,
                    wl_pointer::EVT_AXIS,
                    vec![Value::Uint(time), Value::Uint(0), Value::fixed(dy)],
                );
            }
            if dx != 0.0 {
                let _ = core.send(
                    k.0,
                    p,
                    wl_pointer::EVT_AXIS,
                    vec![Value::Uint(time), Value::Uint(1), Value::fixed(dx)],
                );
            }
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
    }

    /// Discrete wheel scroll in one pointer frame (`dx_steps`/`dy_steps`, positive down/right).
    pub fn pointer_wheel(&mut self, core: &mut Core, time: u32, dx_steps: f64, dy_steps: f64) {
        let Some(k) = self.input.pointer_focus else {
            return;
        };
        if !self.surface_is_live(core, k) {
            self.input.pointer_focus = None;
            return;
        }
        if dx_steps == 0.0 && dy_steps == 0.0 {
            return;
        }
        const PX_PER_STEP: f64 = 10.0;
        for p in self.pointers_of(k.0) {
            let ver = core.obj(k.0, p).map_or(1, |o| o.version);
            // axis_source "wheel" (0): discrete wheel detents.
            if ver >= 5 {
                let _ = core.send(k.0, p, wl_pointer::EVT_AXIS_SOURCE, vec![Value::Uint(0)]);
            }
            for (axis, steps) in [(0u32, dy_steps), (1u32, dx_steps)] {
                if steps == 0.0 {
                    continue;
                }
                if ver >= 8 {
                    let v120 = (steps * 120.0).round() as i32;
                    if v120 != 0 {
                        let _ = core.send(
                            k.0,
                            p,
                            wl_pointer::EVT_AXIS_VALUE120,
                            vec![Value::Uint(axis), Value::Int(v120)],
                        );
                    }
                } else if ver >= 5 {
                    let disc = steps.round() as i32;
                    if disc != 0 {
                        let _ = core.send(
                            k.0,
                            p,
                            wl_pointer::EVT_AXIS_DISCRETE,
                            vec![Value::Uint(axis), Value::Int(disc)],
                        );
                    }
                }
                let _ = core.send(
                    k.0,
                    p,
                    wl_pointer::EVT_AXIS,
                    vec![
                        Value::Uint(time),
                        Value::Uint(axis),
                        Value::fixed(steps * PX_PER_STEP),
                    ],
                );
            }
            let _ = core.send(k.0, p, wl_pointer::EVT_FRAME, vec![]);
        }
    }

    fn send_modifiers(&mut self, core: &mut Core, k: SurfKey) {
        let m = self.input.tracker.state();
        let serial = core.next_serial();
        for kb in self.keyboards_of(k.0) {
            let _ = core.send(
                k.0,
                kb,
                wl_keyboard::EVT_MODIFIERS,
                vec![
                    Value::Uint(serial),
                    Value::Uint(m.depressed),
                    Value::Uint(m.latched),
                    Value::Uint(m.locked),
                    Value::Uint(m.group),
                ],
            );
        }
    }
    pub fn keyboard_focus(&mut self, core: &mut Core, k: Option<SurfKey>) {
        if let Some(target) = k {
            if !self.surface_is_live(core, target) {
                return;
            }
        }
        if self.input.kb_focus == k {
            return;
        }
        if let Some(old) = self.input.kb_focus.take() {
            if self.surface_is_live(core, old) {
                let serial = core.next_serial();
                for kb in self.keyboards_of(old.0) {
                    let _ = core.send(
                        old.0,
                        kb,
                        wl_keyboard::EVT_LEAVE,
                        vec![Value::Uint(serial), Value::Object(old.1)],
                    );
                }
            }
        }
        let Some(k) = k else { return };
        // the selections come right before the keyboard (wl_data_device.selection)
        self.send_selection(core, k.0);
        let serial = core.next_serial();
        let keys: Vec<u8> = self
            .input
            .tracker
            .pressed()
            .iter()
            .flat_map(|&c| (c as u32).to_ne_bytes())
            .collect();
        for kb in self.keyboards_of(k.0) {
            let _ = core.send(
                k.0,
                kb,
                wl_keyboard::EVT_ENTER,
                vec![
                    Value::Uint(serial),
                    Value::Object(k.1),
                    Value::Array(keys.clone()),
                ],
            );
        }
        self.send_modifiers(core, k);
        self.input.kb_focus = Some(k);
    }

    /// Releases every currently depressed key in the seat XKB tracker so modifiers/keys
    /// never latch across host chords or focus transitions.
    pub fn release_all_keys(&mut self, core: &mut Core, time: u32) {
        let held: Vec<u16> = self.input.tracker.pressed().to_vec();
        for evdev in held {
            self.key(core, time, evdev, false);
        }
    }
    /// Feeds a raw key (evdev code) to the tracker and the focused client.
    pub fn key(&mut self, core: &mut Core, time: u32, evdev: u16, pressed: bool) {
        let changed = self.input.tracker.key(evdev, pressed);
        let Some(k) = self.input.kb_focus else { return };
        let serial = core.next_serial();
        for kb in self.keyboards_of(k.0) {
            let _ = core.send(
                k.0,
                kb,
                wl_keyboard::EVT_KEY,
                vec![
                    Value::Uint(serial),
                    Value::Uint(time),
                    Value::Uint(evdev as u32),
                    Value::Uint(pressed as u32),
                ],
            );
        }
        if changed {
            self.send_modifiers(core, k);
        }
    }
}
