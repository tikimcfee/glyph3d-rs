//! Terminal keyboard/mouse wire mapping, macOS legacy editing chords, presentation latency
//! tracking, and top-level `SurfaceInput` dispatch.

use std::time::{Duration, Instant};

use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use term_cells::MouseTracking;
use term_session::{
    plan_scroll_dispatch, Key, KeyAction, Mouse, MouseAction, MouseButton as WireMouseButton,
    OptionAsAlt, ScrollDispatch, View,
};

use super::selection::PointerCapture;
use super::TerminalProvider;

/// Upper bound on how long an unanswered (not-yet-echoed) key waits for a `CELLS` echo before
/// expiring as a silent / non-echoing key (e.g. `Escape`, `Backspace` on an empty prompt,
/// `ArrowDown` at EOF), so it cannot taint a later real keypress or unrelated background output.
const MAX_UNANSWERED_KEY_AGE: Duration = Duration::from_millis(500);

/// Upper bound on how long an already-echoed key or unpresented `CELLS` commit stays eligible for
/// `key_to_present` / `cells_to_present` latency attribution before expiring as stale (capturing
/// genuine long Stage render stalls once an echo has arrived).
const MAX_PENDING_LATENCY_AGE: Duration = Duration::from_secs(5);

/// Convert `glyph_port::Modifiers` into W3C modifier names expected by `g3d-termd`.
#[must_use]
pub fn wire_mod_names(mods: Modifiers) -> Vec<String> {
    let mut out = Vec::new();
    if mods.shift {
        out.push("Shift".to_owned());
    }
    if mods.ctrl {
        out.push("Control".to_owned());
    }
    if mods.alt {
        out.push("Alt".to_owned());
    }
    if mods.super_key {
        out.push("Meta".to_owned());
    }
    out
}

/// The W3C `code` sent to termd: the physical code, else the logical key (named keys share
/// their names across both, e.g. `"Enter"`).
#[must_use]
pub fn wire_key_code(code: Option<&str>, key: &str) -> String {
    match code {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => key.to_owned(),
    }
}

/// Convert `glyph_port::MouseButton` to `termd_client::MouseButton`.
#[must_use]
pub(super) fn wire_mouse_button(button: MouseButton) -> WireMouseButton {
    match button {
        MouseButton::Left => WireMouseButton::Left,
        MouseButton::Right => WireMouseButton::Right,
        MouseButton::Middle => WireMouseButton::Middle,
        MouseButton::Other(n) => WireMouseButton::Extra(n.min(u16::from(u8::MAX)) as u8),
    }
}

/// Action chosen by macOS legacy (`kitty_keyboard == 0`) terminal editing rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacosLegacyKeyAction {
    /// Forward normally as a `Key` event to `g3d-termd`.
    Forward,
    /// Emit raw legacy bytes instead of a `Key` event (press / repeat only).
    SendBytes(&'static [u8]),
    /// Suppress the event so unbound `Cmd+<char>` never leaks raw text into a legacy shell.
    Suppress,
}

/// Returns `true` when W3C logical `key` names a standalone modifier / lock key whose press should
/// not dismiss an active text selection.
#[must_use]
pub(crate) fn is_modifier_key_name(key: &str) -> bool {
    matches!(
        key,
        "Shift"
            | "Control"
            | "Alt"
            | "Meta"
            | "Super"
            | "AltGraph"
            | "CapsLock"
            | "NumLock"
            | "ScrollLock"
            | "Fn"
            | "Hyper"
            | "Symbol"
    )
}

/// Evaluate macOS legacy (`kitty_keyboard == 0`) terminal editing chords:
/// - `Option+Left` / `Option+Right` -> `\x1bb` / `\x1bf` (backward / forward word)
/// - `Cmd+Backspace` -> `\x15` (kill line backward)
/// - unbound `Cmd+Left` / `Cmd+Right` -> `\x01` / `\x05` (beginning / end of line)
/// - unbound `Cmd+<char>` (no `Ctrl`/`Alt`) -> suppressed so raw letters never leak to the shell.
///
/// Inactive on non-macOS hosts or whenever the application enabled Kitty keyboard protocol
/// (`kitty_keyboard != 0`).
#[expect(
    clippy::too_many_arguments,
    reason = "pure testable helper evaluating macOS legacy key rules across OS, mode, and wire key fields"
)]
#[must_use]
pub(crate) fn macos_legacy_key_action(
    is_macos: bool,
    kitty_keyboard: u8,
    pressed: bool,
    key: &str,
    code: Option<&str>,
    text: Option<&str>,
    mods: Modifiers,
    option_as_alt: OptionAsAlt,
) -> MacosLegacyKeyAction {
    if !is_macos || kitty_keyboard != 0 {
        return MacosLegacyKeyAction::Forward;
    }

    if mods.alt && !mods.ctrl && !mods.super_key && !mods.shift {
        if key == "ArrowLeft" || code == Some("ArrowLeft") {
            return if pressed {
                MacosLegacyKeyAction::SendBytes(b"\x1bb")
            } else {
                MacosLegacyKeyAction::Suppress
            };
        }
        if key == "ArrowRight" || code == Some("ArrowRight") {
            return if pressed {
                MacosLegacyKeyAction::SendBytes(b"\x1bf")
            } else {
                MacosLegacyKeyAction::Suppress
            };
        }
    }

    if mods.super_key && !mods.ctrl {
        if !mods.alt && !mods.shift {
            if key == "Backspace" || code == Some("Backspace") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x15")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
            if key == "ArrowLeft" || code == Some("ArrowLeft") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x01")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
            if key == "ArrowRight" || code == Some("ArrowRight") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x05")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
        }
        let suppresses_char = !mods.alt || option_as_alt == OptionAsAlt::False;
        let is_char = !is_modifier_key_name(key)
            && (text.is_some_and(|t| !t.is_empty()) || key.chars().count() == 1);
        if suppresses_char && is_char {
            return MacosLegacyKeyAction::Suppress;
        }
    }

    MacosLegacyKeyAction::Forward
}

/// Tracks key-to-present and cells-to-present latency timestamps for one terminal.
pub(super) struct PresentLatencyTracker {
    /// Earliest unanswered non-modifier key press/repeat, paste, or input timestamp on this
    /// terminal (not overwritten while active, so bursts measure from the earliest key).
    pending_key_at: Option<Instant>,
    /// True once a fresh `CELLS` commit arrived after `pending_key_at` (within
    /// [`MAX_UNANSWERED_KEY_AGE`]), so `key_to_present` records only real key->echo->present
    /// cycles rather than unrelated presents or silent/swallowed keys.
    pending_key_echoed: bool,
    /// Earliest unpresented fresh `CELLS` commit timestamp on this terminal.
    pending_cells_at: Option<Instant>,
}

impl PresentLatencyTracker {
    pub(super) const fn new() -> Self {
        Self {
            pending_key_at: None,
            pending_key_echoed: false,
            pending_cells_at: None,
        }
    }

    pub(super) fn stamp_pending_key(&mut self, now: Instant) {
        let max_age = if self.pending_key_echoed {
            MAX_PENDING_LATENCY_AGE
        } else {
            MAX_UNANSWERED_KEY_AGE
        };
        let replace = self
            .pending_key_at
            .is_none_or(|prev| now.saturating_duration_since(prev) > max_age);
        if replace {
            self.pending_key_at = Some(now);
            self.pending_key_echoed = false;
        }
    }

    pub(super) fn note_fresh_cells_at(&mut self, now: Instant) {
        let replace_cells = self
            .pending_cells_at
            .is_none_or(|prev| now.saturating_duration_since(prev) > MAX_PENDING_LATENCY_AGE);
        if replace_cells {
            self.pending_cells_at = Some(now);
        }
        if let Some(key_at) = self.pending_key_at {
            let max_age = if self.pending_key_echoed {
                MAX_PENDING_LATENCY_AGE
            } else {
                MAX_UNANSWERED_KEY_AGE
            };
            if now.saturating_duration_since(key_at) <= max_age {
                self.pending_key_echoed = true;
            } else {
                self.pending_key_at = None;
                self.pending_key_echoed = false;
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.pending_key_at = None;
        self.pending_key_echoed = false;
        self.pending_cells_at = None;
    }

    pub(super) fn take_presented(&mut self, now: Instant) -> (Option<f64>, Option<f64>) {
        let cells_ms = self
            .pending_cells_at
            .take()
            .filter(|&at| now.saturating_duration_since(at) <= MAX_PENDING_LATENCY_AGE)
            .map(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.0);
        let key_ms = if self.pending_key_echoed {
            self.pending_key_echoed = false;
            self.pending_key_at
                .take()
                .filter(|&at| now.saturating_duration_since(at) <= MAX_PENDING_LATENCY_AGE)
                .map(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.0)
        } else {
            if self
                .pending_key_at
                .is_some_and(|at| now.saturating_duration_since(at) > MAX_UNANSWERED_KEY_AGE)
            {
                self.pending_key_at = None;
            }
            None
        };
        (key_ms, cells_ms)
    }
}

impl TerminalProvider {
    /// Whether the program asked for mouse reports, so a click in its body is the program's.
    #[must_use]
    pub fn reports_mouse(&self) -> bool {
        self.backend_modes().mouse != MouseTracking::Off
    }

    /// Set the effective `option_as_alt` mode applied to the next dispatched key event.
    pub fn set_active_option_as_alt(&mut self, mode: OptionAsAlt) {
        self.active_option_as_alt = mode;
    }

    /// Clear any pending key/cells latency timestamps (called on disconnect, capture, or when a
    /// commit lands on or transitions onto a hidden or non-renderable output).
    pub fn clear_pending_latencies(&mut self) {
        self.latency.clear();
    }

    /// Consume and return `(key_to_present_ms, cells_to_present_ms)` as of `now` (immediately
    /// after `gpu.queue.present()`).
    ///
    /// - `cells_to_present_ms` measures from the first unpresented fresh `CELLS` commit to `now`
    ///   (dropped if older than [`MAX_PENDING_LATENCY_AGE`]).
    /// - `key_to_present_ms` is recorded ONLY when a fresh `CELLS` commit arrived after the
    ///   earliest unanswered key within [`MAX_UNANSWERED_KEY_AGE`] (`pending_key_echoed == true`)
    ///   and presented within [`MAX_PENDING_LATENCY_AGE`], preventing silent keys or unrelated
    ///   redraws from polluting the ring while still capturing long Stage render stalls.
    pub fn take_presented_latencies(&mut self, now: Instant) -> (Option<f64>, Option<f64>) {
        self.latency.take_presented(now)
    }

    pub(super) fn note_fresh_cells_at(&mut self, now: Instant) {
        self.latency.note_fresh_cells_at(now);
    }

    pub(super) fn handle_input(&mut self, event: SurfaceInput) {
        self.handle_input_at(event, Instant::now(), cfg!(target_os = "macos"));
    }

    pub(super) fn handle_input_at(&mut self, event: SurfaceInput, now: Instant, is_macos: bool) {
        match event {
            SurfaceInput::Key {
                key,
                code,
                text,
                pressed,
                repeat,
                mods,
            } => {
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                let kitty_keyboard = self.backend_modes().kitty_keyboard;
                let legacy_action = macos_legacy_key_action(
                    is_macos,
                    kitty_keyboard,
                    pressed,
                    &key,
                    code.as_deref(),
                    text.as_deref(),
                    mods,
                    self.active_option_as_alt,
                );
                match legacy_action {
                    MacosLegacyKeyAction::Suppress => {}
                    MacosLegacyKeyAction::SendBytes(bytes) => {
                        if pressed
                            && self.config.selection_clear_on_typing
                            && !is_modifier_key_name(&key)
                        {
                            self.clear_selection();
                        }
                        self.send_wire_input(bytes.to_vec(), now);
                    }
                    MacosLegacyKeyAction::Forward => {
                        if pressed
                            && self.config.selection_clear_on_typing
                            && !is_modifier_key_name(&key)
                        {
                            self.clear_selection();
                        }
                        // termd's key op names keys as the web does: `code` is the physical key,
                        // `key` the logical one (kept on release, so Ctrl+<punct> and key-up
                        // events stay exact).
                        let action = if !pressed {
                            KeyAction::Release
                        } else if repeat {
                            KeyAction::Repeat
                        } else {
                            KeyAction::Press
                        };
                        let wire_key = Key {
                            handle,
                            code: wire_key_code(code.as_deref(), &key),
                            key,
                            mods: wire_mod_names(mods),
                            text: if pressed {
                                text.unwrap_or_default()
                            } else {
                                String::new()
                            },
                            action: Some(action),
                            option_as_alt: self.active_option_as_alt,
                        };
                        self.send_wire_key(wire_key, now);
                    }
                }
            }
            SurfaceInput::Paste(text) => {
                if self.backend_handle().is_none() || text.is_empty() {
                    return;
                }
                if self.config.selection_clear_on_typing {
                    self.clear_selection();
                }
                self.send_wire_paste(text, now);
            }
            SurfaceInput::ImeCommit { text } => {
                if self.backend_handle().is_none() || text.is_empty() {
                    return;
                }
                if self.config.selection_clear_on_typing {
                    self.clear_selection();
                }
                self.send_wire_input(text.into_bytes(), now);
            }
            SurfaceInput::ImePreedit { .. } => {}
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                mods,
            } => {
                let (fx, fy) = self.px_to_frac_cell(x, y);
                let cell = self.frac_cell_to_cell(fx, fy);
                if pressed {
                    self.handle_pointer_press(button, (x, y), (fx, fy), cell, mods, now);
                } else {
                    self.handle_pointer_release(button, cell, mods);
                }
            }
            SurfaceInput::PointerMotion { x, y, mods } => {
                let (fx, fy) = self.px_to_frac_cell(x, y);
                let cell = self.frac_cell_to_cell(fx, fy);
                self.handle_pointer_motion((x, y), (fx, fy), cell, mods);
            }
            SurfaceInput::PointerLeave => {
                if self.pointer.capture == PointerCapture::Selecting && self.config.copy_on_select {
                    let text = self.selection.selection.text(&self.cached_screen);
                    if !text.is_empty() {
                        self.selection.pending_copy_on_select = Some(text);
                    }
                }
                self.pointer.reset_capture();
                self.pointer.scroll_accum.reset();
            }
            SurfaceInput::Scroll { dy, x, y, mods, .. } => {
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                let lines = self.pointer.scroll_accum.consume_lines(dy);
                if lines == 0 {
                    return;
                }
                let modes = self.backend_modes();
                let Some(dispatch) = plan_scroll_dispatch(&modes, i64::from(lines), 32) else {
                    return;
                };
                match dispatch {
                    ScrollDispatch::MouseWheel { button, clicks } => {
                        let (fx, fy) = self.px_to_frac_cell(x, y);
                        let cell = self.frac_cell_to_cell(fx, fy);
                        let wire_mods = wire_mod_names(mods);
                        for _ in 0..clicks {
                            self.send_wire_mouse(Mouse {
                                handle,
                                action: MouseAction::Press,
                                button,
                                col: f64::from(cell.0),
                                row: f64::from(cell.1),
                                mods: wire_mods.clone(),
                            });
                        }
                    }
                    ScrollDispatch::ViewDelta(delta) => {
                        self.send_wire_view(View::Delta(delta));
                    }
                }
            }
        }
    }
}
