//! Synthetic input for scripts and control verbs (`app.*`): pointer, keys and
//! the `GLYPH_WALL_*` scripted runs.

use wall_core::geom::Point;
use wall_core::input::KeyEvent;
#[cfg(feature = "egui-ui")]
use wall_core::input::Platform;
use wall_core::pointer::Buttons;
use wall_core::wall::screen_lookup;
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta};
use winit::keyboard::ModifiersState;

#[cfg(feature = "egui-ui")]
use super::keyboard::chord_bypasses_panel_input;
#[cfg(feature = "egui-ui")]
use super::pointer::pointer_target;
#[cfg(feature = "egui-ui")]
use super::pointer::PointerTarget;
use super::{panel_pad, pointer::button_of, App, Terminals};

impl App {
    /// What a counted run does on its own, so a script can see the wall act:
    /// `GLYPH_WALL_RUN` is verb lines (separated by `;`) run at frame 10,
    /// `GLYPH_WALL_PASTE` is pasted and `GLYPH_WALL_TYPE` pressed a key at a
    /// time (a newline as Enter) at frame 30, through the same path a
    /// keyboard takes after winit.
    pub(super) fn scripted(&mut self) {
        if self.exit_after.is_none() {
            return;
        }
        let Some(wall) = &mut self.wall else { return };
        if self.frames == 10 {
            let n = std::env::var("GLYPH_WALL_SPAWN")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            for _ in 0..n {
                wall.run("wall.spawn");
            }
            if let Ok(lines) = std::env::var("GLYPH_WALL_RUN") {
                for line in lines.split(';').map(str::trim).filter(|l| !l.is_empty()) {
                    let reply = wall.run(line);
                    println!("wall> {line}\n{}", reply.text);
                }
            }
        }
        if self.frames == 30 {
            if let Ok(text) = std::env::var("GLYPH_WALL_PASTE") {
                wall.paste(&text);
            }
            if let Ok(text) = std::env::var("GLYPH_WALL_TYPE") {
                let terms = self.terms.as_ref();
                let lookup = screen_lookup(|id| terms.and_then(|t| t.screen(id)));
                for ch in text.chars() {
                    let (key, typed) = if ch == '\n' {
                        ("Enter".to_string(), None)
                    } else {
                        (ch.to_string(), Some(ch.to_string()))
                    };
                    wall.key(
                        &KeyEvent {
                            code: String::new(),
                            key,
                            text: typed,
                            pressed: true,
                            ..KeyEvent::default()
                        },
                        &lookup,
                    );
                }
            }
        }
        self.apply_effects();
    }

    #[cfg(feature = "egui-ui")]
    fn script_pointer_goes_to_ui(&self) -> bool {
        if self.buttons != 0 {
            return false;
        }
        self.gfx
            .as_ref()
            .and_then(|g| g.ui.as_ref())
            .is_some_and(|ui| {
                pointer_target(ui.is_active(), ui.context(), self.cursor, self.buttons)
                    == PointerTarget::Ui
            })
    }

    fn script_move(&mut self, x: f64, y: f64, run_ui_pass: bool) {
        self.cursor = Point::new(x, y);
        #[cfg(feature = "egui-ui")]
        let ui_pointer = self.script_pointer_goes_to_ui();
        #[cfg(not(feature = "egui-ui"))]
        let ui_pointer = false;
        #[cfg(feature = "egui-ui")]
        if let Some(g) = &mut self.gfx {
            g.ensure_ui(&self.ctx.device)
                .push_script_pointer_moved(egui::pos2(x as f32, y as f32));
        }
        if !ui_pointer {
            self.move_cursor(x, y);
        }
        if run_ui_pass {
            self.draw(false);
        }
    }

    fn script_down(&mut self, button: MouseButton, mods: Option<ModifiersState>) {
        let prev = self.modifiers;
        if let Some(m) = mods {
            self.modifiers = m;
        }
        #[cfg(feature = "egui-ui")]
        let ui_pointer = self.script_pointer_goes_to_ui();
        #[cfg(not(feature = "egui-ui"))]
        let ui_pointer = false;
        #[cfg(feature = "egui-ui")]
        if ui_pointer {
            if let (Some(g), Some(eb)) = (&mut self.gfx, wall_ui::ui::winit_button_to_egui(button))
            {
                let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                let pos = egui::pos2(self.cursor.x as f32, self.cursor.y as f32);
                let ui = g.ensure_ui(&self.ctx.device);
                ui.push_script_pointer_moved(pos);
                ui.push_script_pointer_button(pos, eb, true, emods);
            }
        }
        if !ui_pointer {
            self.mouse(ElementState::Pressed, button);
        }
        self.draw(false);
        if mods.is_some() {
            self.modifiers = prev;
            #[cfg(feature = "egui-ui")]
            if let Some(ui) = self.gfx.as_mut().and_then(|g| g.ui.as_mut()) {
                ui.set_script_modifiers(wall_ui::ui::winit_mods_to_egui(prev));
            }
        }
    }

    fn script_up(&mut self, button: MouseButton, mods: Option<ModifiersState>) {
        let prev = self.modifiers;
        if let Some(m) = mods {
            self.modifiers = m;
        }
        #[cfg(feature = "egui-ui")]
        if let (Some(g), Some(eb)) = (&mut self.gfx, wall_ui::ui::winit_button_to_egui(button)) {
            let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
            let pos = egui::pos2(self.cursor.x as f32, self.cursor.y as f32);
            g.ensure_ui(&self.ctx.device)
                .push_script_pointer_button(pos, eb, false, emods);
        }
        if button_of(button).is_some_and(|b| (self.buttons & Buttons::from_button(b).0) != 0) {
            self.mouse(ElementState::Released, button);
        }
        self.draw(false);
        if mods.is_some() {
            self.modifiers = prev;
            #[cfg(feature = "egui-ui")]
            if let Some(ui) = self.gfx.as_mut().and_then(|g| g.ui.as_mut()) {
                ui.set_script_modifiers(wall_ui::ui::winit_mods_to_egui(prev));
            }
        }
    }

    fn script_key(&mut self, k: &crate::script::ScriptKey) -> &'static str {
        use crate::script::{modifier_bit_of_physical, ScriptKeyPhase};
        #[cfg(feature = "egui-ui")]
        let panels_want_keys = {
            let eff_mods = self.modifiers | k.mods;
            let mapped = crate::keys::key_from_parts(
                k.physical,
                &k.logical,
                k.text.as_deref(),
                ElementState::Pressed,
                false,
                eff_mods,
            );
            let menu_open = self.wall.as_ref().is_some_and(|w| w.menu().is_some());
            let wall_chord_bypass =
                !menu_open && chord_bypasses_panel_input(Platform::host(), &mapped);
            !wall_chord_bypass
                && (self
                    .wall
                    .as_ref()
                    .is_some_and(|w| self.panels.wants_keyboard(w))
                    || self
                        .agents
                        .as_ref()
                        .is_some_and(|_| self.agent_panel_state.wants_keyboard)
                    || self
                        .gfx
                        .as_ref()
                        .and_then(|g| g.ui.as_ref())
                        .is_some_and(|ui| {
                            ui.is_active() && ui.context().egui_wants_keyboard_input()
                        }))
        };
        #[cfg(not(feature = "egui-ui"))]
        let panels_want_keys = false;

        if panels_want_keys {
            let prev = self.modifiers;
            match k.phase {
                ScriptKeyPhase::Tap => {
                    self.modifiers |= k.mods;
                    #[cfg(feature = "egui-ui")]
                    if let Some(g) = &mut self.gfx {
                        let ekey = wall_ui::ui::winit_key_to_egui(k.physical, &k.logical);
                        let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                        g.ensure_ui(&self.ctx.device).push_script_key(
                            ekey,
                            true,
                            emods,
                            k.text.as_deref(),
                        );
                    }
                    self.draw(false);
                    #[cfg(feature = "egui-ui")]
                    if let Some(g) = &mut self.gfx {
                        let ekey = wall_ui::ui::winit_key_to_egui(k.physical, &k.logical);
                        let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                        g.ensure_ui(&self.ctx.device)
                            .push_script_key(ekey, false, emods, None);
                    }
                    self.draw(false);
                    self.modifiers = prev;
                    "OK: key"
                }
                ScriptKeyPhase::Repeat => {
                    self.modifiers |= k.mods;
                    #[cfg(feature = "egui-ui")]
                    if let Some(g) = &mut self.gfx {
                        let ekey = wall_ui::ui::winit_key_to_egui(k.physical, &k.logical);
                        let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                        g.ensure_ui(&self.ctx.device).push_script_key(
                            ekey,
                            true,
                            emods,
                            k.text.as_deref(),
                        );
                    }
                    self.draw(false);
                    self.modifiers = prev;
                    "OK: key repeat"
                }
                ScriptKeyPhase::Down => {
                    if let Some(bit) = modifier_bit_of_physical(k.physical) {
                        self.modifiers |= bit;
                    }
                    #[cfg(feature = "egui-ui")]
                    if let Some(g) = &mut self.gfx {
                        let eff = self.modifiers | k.mods;
                        let ekey = wall_ui::ui::winit_key_to_egui(k.physical, &k.logical);
                        let emods = wall_ui::ui::winit_mods_to_egui(eff);
                        g.ensure_ui(&self.ctx.device).push_script_key(
                            ekey,
                            true,
                            emods,
                            k.text.as_deref(),
                        );
                    }
                    self.draw(false);
                    if modifier_bit_of_physical(k.physical).is_none() {
                        self.modifiers = prev | k.mods;
                    }
                    "OK: key down"
                }
                ScriptKeyPhase::Up => {
                    if let Some(bit) = modifier_bit_of_physical(k.physical) {
                        self.modifiers.remove(bit);
                    }
                    #[cfg(feature = "egui-ui")]
                    if let Some(g) = &mut self.gfx {
                        let ekey = wall_ui::ui::winit_key_to_egui(k.physical, &k.logical);
                        let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                        g.ensure_ui(&self.ctx.device)
                            .push_script_key(ekey, false, emods, None);
                    }
                    self.draw(false);
                    "OK: key up"
                }
            }
        } else {
            match k.phase {
                ScriptKeyPhase::Tap => {
                    let prev = self.modifiers;
                    self.modifiers |= k.mods;
                    let down = crate::keys::key_from_parts(
                        k.physical,
                        &k.logical,
                        k.text.as_deref(),
                        ElementState::Pressed,
                        false,
                        self.modifiers,
                    );
                    let up = crate::keys::key_from_parts(
                        k.physical,
                        &k.logical,
                        None,
                        ElementState::Released,
                        false,
                        self.modifiers,
                    );
                    self.key_input(down);
                    self.key_input(up);
                    self.modifiers = prev;
                    "OK: key"
                }
                ScriptKeyPhase::Repeat => {
                    let prev = self.modifiers;
                    self.modifiers |= k.mods;
                    let rep = crate::keys::key_from_parts(
                        k.physical,
                        &k.logical,
                        k.text.as_deref(),
                        ElementState::Pressed,
                        true,
                        self.modifiers,
                    );
                    self.key_input(rep);
                    self.modifiers = prev;
                    "OK: key repeat"
                }
                ScriptKeyPhase::Down => {
                    if let Some(bit) = modifier_bit_of_physical(k.physical) {
                        self.modifiers |= bit;
                    }
                    let eff = self.modifiers | k.mods;
                    let prev = self.modifiers;
                    self.modifiers = eff;
                    let down = crate::keys::key_from_parts(
                        k.physical,
                        &k.logical,
                        k.text.as_deref(),
                        ElementState::Pressed,
                        false,
                        self.modifiers,
                    );
                    self.key_input(down);
                    if modifier_bit_of_physical(k.physical).is_none() {
                        self.modifiers = prev | k.mods;
                    }
                    "OK: key down"
                }
                ScriptKeyPhase::Up => {
                    if let Some(bit) = modifier_bit_of_physical(k.physical) {
                        self.modifiers.remove(bit);
                    }
                    let up = crate::keys::key_from_parts(
                        k.physical,
                        &k.logical,
                        None,
                        ElementState::Released,
                        false,
                        self.modifiers,
                    );
                    self.key_input(up);
                    "OK: key up"
                }
            }
        }
    }

    pub(super) fn run_script(&mut self, cmd: crate::script::ScriptCommand) -> String {
        use crate::script::{button_label, keys_for_typed_text, ScriptCommand};
        match cmd {
            ScriptCommand::Latency { reset } => {
                let out = format!(
                    "{} present_mode={:?} occluded={}\n{}",
                    self.latency.report(),
                    self.gfx.as_ref().map(|g| g.config.present_mode),
                    self.occluded,
                    self.latency.phases_report()
                );
                if reset {
                    self.latency.reset();
                }
                out
            }
            ScriptCommand::Where => {
                self.draw(false);
                let window_line = self.window_where_line();
                match &mut self.wall {
                    Some(wall) => {
                        let described = wall.frame();
                        let mut out = wall_render::locate::format_where(
                            &described,
                            self.cursor,
                            wall.platform(),
                        );
                        out.push_str(&format!(
                            "\npaper grid_show={} grid_minor={}",
                            described.paper.grid_show, described.paper.grid.grid_minor
                        ));
                        let active_extra = match &self.terms {
                            Some(Terminals::Live(sessions)) => sessions.extra_namespaces(),
                            _ => self.runtime_config.extra_namespaces.clone(),
                        };
                        let extra_str = if active_extra.is_empty() {
                            "none".to_owned()
                        } else {
                            active_extra.join(",")
                        };
                        let border_hex = wall_core::live_config::rgba_f32_to_hex(
                            self.gfx
                                .as_ref()
                                .map_or(self.runtime_config.style.border_focused_color, |g| {
                                    g.renderer.style().border_focused_color
                                }),
                        );
                        out.push_str(&format!(
                            "\nconfig extra_ns={extra_str} agent_hosts={} border_focused={border_hex}",
                            self.runtime_config
                                .agent_hosts
                                .as_deref()
                                .unwrap_or("all"),
                        ));
                        // The daemon as the Status window has it: its state, which way a
                        // namespace that left on purpose went, and the window's own words
                        // (to the end of the line).
                        // The `agent` binary an attach terminal runs (the wall's own feed's),
                        // or `unresolved` when the terminal is left to look one up.
                        out.push_str(&format!(
                            "\nagent_cli {}",
                            wall.agent_program().unwrap_or("unresolved")
                        ));
                        // A terminal's text inset in world units (`terminalInset`): a cell's
                        // screen rect is its terminal's rect less this times zoom on each side.
                        out.push_str(&format!(
                            "\ninset world={:.4}",
                            panel_pad(wall.config().terminal_inset)
                        ));
                        if let Some(fp) = &self.focus_publisher {
                            out.push('\n');
                            out.push_str(&fp.where_line(wall));
                        }
                        out.push('\n');
                        out.push_str(&window_line);
                        out.push_str(&format!(
                            "\ntermd state={} left={} says={}",
                            wall.termd().state().as_str(),
                            wall.termd()
                                .left()
                                .map_or("none", wall_core::status::ExitReason::as_str),
                            wall_core::status::empty_daemon_message(wall.termd()),
                        ));
                        if let Some(g) = &self.gfx {
                            out.push_str(&format!(
                                "\nrenderer cached_terminals={}",
                                g.renderer.cached_terminal_count()
                            ));
                        }
                        #[cfg(feature = "egui-ui")]
                        {
                            let panel_lines = self.panels.format_where(wall, &described);
                            if !panel_lines.is_empty() {
                                out.push('\n');
                                out.push_str(&panel_lines);
                            }
                        }
                        out
                    }
                    None => "ERR: the wall is not open yet".to_string(),
                }
            }
            ScriptCommand::Move { x, y } => {
                self.script_move(x, y, true);
                format!("OK: moved to ({x:.2}, {y:.2})")
            }
            ScriptCommand::Down { button, mods } => {
                self.script_down(button, mods);
                format!(
                    "OK: down {} at ({:.2}, {:.2})",
                    button_label(button),
                    self.cursor.x,
                    self.cursor.y
                )
            }
            ScriptCommand::Up { button, mods } => {
                self.script_up(button, mods);
                format!(
                    "OK: up {} at ({:.2}, {:.2})",
                    button_label(button),
                    self.cursor.x,
                    self.cursor.y
                )
            }
            ScriptCommand::Click { x, y, button, mods } => {
                self.last_release = None;
                self.script_move(x, y, true);
                self.script_down(button, Some(mods));
                self.script_up(button, Some(mods));
                format!("OK: clicked {} at ({x:.2}, {y:.2})", button_label(button))
            }
            ScriptCommand::DblClick { x, y } => {
                self.last_release = None;
                self.script_move(x, y, true);
                self.script_down(MouseButton::Left, None);
                self.script_up(MouseButton::Left, None);
                self.script_down(MouseButton::Left, None);
                self.script_up(MouseButton::Left, None);
                format!("OK: dblclick at ({x:.2}, {y:.2})")
            }
            ScriptCommand::TplClick { x, y } => {
                self.last_release = None;
                self.move_cursor(x, y);
                for _ in 0..3 {
                    self.mouse(ElementState::Pressed, MouseButton::Left);
                    self.mouse(ElementState::Released, MouseButton::Left);
                }
                self.last_release = None;
                format!("OK: tplclick at ({x:.2}, {y:.2})")
            }
            ScriptCommand::Drag {
                x0,
                y0,
                x1,
                y1,
                steps,
                button,
                mods,
            } => {
                let prev = self.modifiers;
                self.modifiers = mods;
                self.last_release = None;
                self.script_move(x0, y0, true);
                self.script_down(button, Some(mods));
                self.modifiers = mods;
                let wall_gesture = self.buttons != 0;
                for i in 1..=steps {
                    let t = i as f64 / steps as f64;
                    self.script_move(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t, !wall_gesture);
                }
                self.script_up(button, Some(mods));
                self.modifiers = prev;
                format!(
                    "OK: dragged {} ({x0:.2}, {y0:.2}) -> ({x1:.2}, {y1:.2}) in {steps} steps",
                    button_label(button)
                )
            }
            ScriptCommand::Wheel {
                x,
                y,
                dx,
                dy,
                unit,
                phase,
                dt_ms,
                mods,
            } => {
                use crate::script::ScriptScrollUnit;
                if let Some(dt) = dt_ms {
                    self.clock_offset_ms += dt;
                }
                let prev = self.modifiers;
                self.modifiers = mods;
                self.script_move(x, y, true);
                #[cfg(feature = "egui-ui")]
                let ui_pointer = self.script_pointer_goes_to_ui();
                #[cfg(not(feature = "egui-ui"))]
                let ui_pointer = false;
                // As a real wheel: egui hears it only over the UI (`window_event`).
                #[cfg(feature = "egui-ui")]
                if let Some(g) = self.gfx.as_mut().filter(|_| ui_pointer) {
                    let emods = wall_ui::ui::winit_mods_to_egui(self.modifiers);
                    g.ensure_ui(&self.ctx.device).push_script_wheel(
                        egui::pos2(x as f32, y as f32),
                        egui::vec2(dx as f32, dy as f32),
                        emods,
                    );
                }
                if !ui_pointer {
                    let delta = match unit {
                        ScriptScrollUnit::Pixel => {
                            let sf = self.scale_factor();
                            MouseScrollDelta::PixelDelta(PhysicalPosition::new(dx * sf, dy * sf))
                        }
                        ScriptScrollUnit::Line => MouseScrollDelta::LineDelta(dx as f32, dy as f32),
                    };
                    self.wheel(delta, phase);
                }
                self.draw(false);
                self.modifiers = prev;
                #[cfg(feature = "egui-ui")]
                if let Some(ui) = self.gfx.as_mut().and_then(|g| g.ui.as_mut()) {
                    ui.set_script_modifiers(wall_ui::ui::winit_mods_to_egui(prev));
                }
                format!("OK: wheel ({dx:.2}, {dy:.2}) at ({x:.2}, {y:.2})")
            }
            ScriptCommand::WheelSeq { x, y, mods, steps } => {
                use crate::script::ScriptScrollUnit;
                let prev = self.modifiers;
                self.modifiers = mods;
                self.script_move(x, y, true);
                #[cfg(feature = "egui-ui")]
                let ui_pointer = self.script_pointer_goes_to_ui();
                #[cfg(not(feature = "egui-ui"))]
                let ui_pointer = false;
                let sf = self.scale_factor();
                let mut t_ms = self.now_ms();
                let n = steps.len();
                for step in steps {
                    if ui_pointer {
                        break;
                    }
                    t_ms += step.dt_ms;
                    let delta = match step.unit {
                        ScriptScrollUnit::Pixel => MouseScrollDelta::PixelDelta(
                            PhysicalPosition::new(step.dx * sf, step.dy * sf),
                        ),
                        ScriptScrollUnit::Line => {
                            MouseScrollDelta::LineDelta(step.dx as f32, step.dy as f32)
                        }
                    };
                    self.wheel_at(delta, step.phase, t_ms);
                }
                let live_now = self.start.elapsed().as_secs_f64() * 1000.0;
                if t_ms > live_now + self.clock_offset_ms {
                    self.clock_offset_ms = t_ms - live_now;
                }
                self.modifiers = prev;
                format!("OK: wheel_seq {n} step(s) at ({x:.2}, {y:.2})")
            }
            ScriptCommand::Pinch {
                x,
                y,
                amount,
                phase,
            } => {
                use crate::script::ScriptPinchAmount;
                self.script_move(x, y, true);
                #[cfg(feature = "egui-ui")]
                let ui_pointer = self.script_pointer_goes_to_ui();
                #[cfg(not(feature = "egui-ui"))]
                let ui_pointer = false;
                let delta = match amount {
                    ScriptPinchAmount::Factor(factor) => factor.ln(),
                    ScriptPinchAmount::Delta(d) => d,
                };
                if !ui_pointer {
                    self.pinch(delta, phase);
                }
                format!("OK: pinch delta={delta:.4} at ({x:.2}, {y:.2})")
            }
            ScriptCommand::DoubleTap { at } => {
                if let Some((x, y)) = at {
                    self.move_cursor(x, y);
                }
                self.smart_zoom();
                format!(
                    "OK: doubletap at ({:.2}, {:.2})",
                    self.cursor.x, self.cursor.y
                )
            }
            ScriptCommand::Drop { at, paths } => {
                if let Some((x, y)) = at {
                    self.move_cursor(x, y);
                }
                self.hovered_files.clear();
                self.pending_dropped_files.clear();
                let count = paths.len();
                self.drop_files(&paths);
                format!("OK: dropped {count} file(s)")
            }
            ScriptCommand::HoverFile(paths) => {
                let count = paths.len();
                self.hovered_files = paths;
                self.redraw();
                format!("OK: hovering {count} file(s)")
            }
            ScriptCommand::CancelFile => {
                self.hovered_files.clear();
                self.redraw();
                "OK: hover file cancelled".to_string()
            }
            ScriptCommand::Key(k) => self.script_key(&k).to_string(),
            ScriptCommand::Type(text) => {
                let seq = keys_for_typed_text(&text);
                let count = seq.len();
                for k in &seq {
                    self.script_key(k);
                }
                format!("OK: typed {count} key(s)")
            }
            ScriptCommand::Ime(ime_cmd) => {
                use crate::script::ScriptIme;
                match ime_cmd {
                    ScriptIme::Preedit(text) => {
                        self.script_ime_preedit = (!text.is_empty()).then_some(text);
                        self.redraw();
                        "OK: ime preedit".to_string()
                    }
                    ScriptIme::Commit(text) => {
                        self.script_ime_preedit = None;
                        self.ime_commit(&text);
                        "OK: ime commit".to_string()
                    }
                    ScriptIme::Disable => {
                        self.script_ime_preedit = None;
                        self.redraw();
                        "OK: ime disabled".to_string()
                    }
                }
            }
            ScriptCommand::Focus(on) => {
                self.focused(on);
                format!("OK: focus {}", if on { "on" } else { "off" })
            }
            ScriptCommand::Clipboard(clip_cmd) => {
                use crate::script::ScriptClipboard;
                match clip_cmd {
                    ScriptClipboard::Get => self.last_copied.clone().unwrap_or_default(),
                    ScriptClipboard::Clear => {
                        self.last_copied = None;
                        if self.use_memory_clipboard {
                            self.memory_clipboard = None;
                        }
                        "OK: clipboard cleared".to_string()
                    }
                    ScriptClipboard::Set(text) => {
                        if !self.use_memory_clipboard {
                            "ERR: app.clipboard set requires GLYPH_WALL_CLIPBOARD=memory"
                                .to_string()
                        } else {
                            self.last_copied = Some(text.clone());
                            self.memory_clipboard = Some(text);
                            "OK: clipboard set".to_string()
                        }
                    }
                }
            }
            ScriptCommand::Primary(clip_cmd) => {
                use crate::script::ScriptClipboard;
                match clip_cmd {
                    ScriptClipboard::Get => self.read_primary_selection().unwrap_or_default(),
                    ScriptClipboard::Clear => {
                        if self.use_memory_clipboard {
                            self.memory_primary = None;
                        }
                        self.last_synced_selection_clip.clear();
                        "OK: primary cleared".to_string()
                    }
                    ScriptClipboard::Set(text) => {
                        if !self.use_memory_clipboard {
                            "ERR: app.primary set requires GLYPH_WALL_CLIPBOARD=memory".to_string()
                        } else {
                            self.memory_primary = Some(text);
                            "OK: primary set".to_string()
                        }
                    }
                }
            }
        }
    }
}
