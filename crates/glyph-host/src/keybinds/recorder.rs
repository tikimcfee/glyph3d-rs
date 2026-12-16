//! The live keybinding recorder behind the Settings window's record button.

use super::*;

/// Outcome of feeding one keyboard event into [`LiveKeyRecorder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderStep {
    /// Event did not change visible live recording state.
    Ignored,
    /// Held modifiers or preview key changed — redraw the Settings recording indicator live.
    Changed,
    /// User completed the shortcut chord — apply this binding to the target action.
    Committed(KeybindAction, KeyChord),
    /// User pressed bare `Escape` to cancel recording.
    Cancelled,
}

/// Live keybinding recorder tracking currently held modifier keys (`Ctrl`, `Alt`, `Shift`,
/// `Super`/`Meta`) and currently pressed trigger key so users verify every input live.
///
/// Pressing a non-modifier key captures the chord and displays it live while held; releasing
/// either that key or a modifier commits the captured chord cleanly (preventing dropped
/// modifiers when keys release out of order). Bare `Escape` cancels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveKeyRecorder {
    target: KeybindAction,
    mods: ModifierTracker,
    held_key: Option<KeyCode>,
    captured: Option<KeyChord>,
}

impl LiveKeyRecorder {
    /// Begin recording a new keybinding for `target`, seeded with currently held `initial_mods`.
    #[must_use]
    pub fn start(target: KeybindAction, initial_mods: Modifiers) -> Self {
        Self {
            target,
            mods: ModifierTracker::with_reported(initial_mods),
            held_key: None,
            captured: None,
        }
    }

    /// Action currently being recorded.
    #[must_use]
    pub const fn target(&self) -> KeybindAction {
        self.target
    }

    /// Captured chord waiting for key release or explicit confirmation, if any.
    #[must_use]
    pub const fn captured(&self) -> Option<KeyChord> {
        self.captured
    }

    /// Currently held physical non-modifier trigger key, if any.
    #[cfg(test)]
    pub(crate) const fn held_key(&self) -> Option<KeyCode> {
        self.held_key
    }

    /// Currently held modifiers combining `winit::ModifiersChanged` and live physical modifier keys.
    #[must_use]
    pub fn live_modifiers(&self) -> Modifiers {
        self.mods.modifiers()
    }

    /// Modifiers to highlight in the live recording pills (captured chord mods while a trigger key
    /// is captured, otherwise live currently held modifiers).
    #[must_use]
    pub fn display_modifiers(&self) -> Modifiers {
        self.captured
            .map_or_else(|| self.live_modifiers(), KeyChord::modifiers)
    }

    /// Label for the non-modifier trigger keycap pill (`None` while waiting for a key).
    #[must_use]
    pub fn display_key_label(&self) -> Option<String> {
        self.captured
            .map(|c| keycode_display_name(c.code))
            .or_else(|| self.held_key.map(keycode_display_name))
    }

    /// Live human-readable preview string updated on every modifier and key transition.
    #[must_use]
    pub fn live_preview(&self) -> String {
        self.live_preview_for(cfg!(target_os = "macos"))
    }

    /// Platform-parameterized live preview string (`"Cmd"` on macOS, `"Super"` elsewhere).
    #[must_use]
    pub fn live_preview_for(&self, is_macos: bool) -> String {
        let (mods, key_code) = match self.captured {
            Some(chord) => (chord.modifiers(), Some(chord.code)),
            None => (self.live_modifiers(), self.held_key),
        };
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if mods.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if mods.alt {
            parts.push("Alt".to_owned());
        }
        if mods.shift {
            parts.push("Shift".to_owned());
        }
        if mods.super_key {
            parts.push(KeyChord::super_label_for_macos(is_macos).to_owned());
        }
        if let Some(code) = key_code {
            parts.push(keycode_display_name(code));
            parts.join(" + ")
        } else if parts.is_empty() {
            "Press any key combo (Esc to cancel)".to_owned()
        } else {
            parts.push("...".to_owned());
            parts.join(" + ")
        }
    }

    /// Sync live modifier state from `WindowEvent::ModifiersChanged`.
    /// Returns `true` when the displayed live state changed (caller should redraw).
    pub fn on_modifiers_changed(&mut self, mods: Modifiers) -> bool {
        let prev = self.display_modifiers();
        self.mods.on_reported(mods);
        self.display_modifiers() != prev
    }

    /// Process one physical + logical keyboard press or release event while recording.
    ///
    /// Live modifier state is tracked via [`LiveKeyRecorder::start`],
    /// [`LiveKeyRecorder::on_modifiers_changed`], and physical modifier press/release transitions
    /// so releasing a modifier before winit emits `ModifiersChanged` never resurrects stale bits.
    pub fn on_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        pressed: bool,
    ) -> RecorderStep {
        let prev_preview = self.live_preview();
        let prev_mods = self.display_modifiers();

        // Update tracked modifier key codes first because winit can deliver modifier `KeyboardInput`
        // before `ModifiersChanged`.
        let is_mod_key = code.is_some_and(is_modifier_keycode)
            || matches!(
                logical,
                Key::Named(
                    NamedKey::Shift
                        | NamedKey::Control
                        | NamedKey::Alt
                        | NamedKey::Super
                        | NamedKey::Meta
                )
            );

        if is_mod_key {
            let physical = code.map_or(
                PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
                PhysicalKey::Code,
            );
            self.mods.on_key_event(physical, logical, pressed);
            if !pressed {
                if let Some(chord) = self.captured {
                    return RecorderStep::Committed(self.target, chord);
                }
            }
            return if self.live_preview() != prev_preview || self.display_modifiers() != prev_mods {
                RecorderStep::Changed
            } else {
                RecorderStep::Ignored
            };
        }

        let Some(c) = code else {
            return RecorderStep::Ignored;
        };

        if pressed {
            let effective = self.live_modifiers();
            let any_mod = effective.ctrl || effective.alt || effective.shift || effective.super_key;

            // Bare Escape with no modifiers cancels recording cleanly.
            if c == KeyCode::Escape && !any_mod {
                return RecorderStep::Cancelled;
            }
            match KeyChord::new(c, effective) {
                Ok(chord) => {
                    self.held_key = Some(c);
                    self.captured = Some(chord);
                    RecorderStep::Changed
                }
                Err(_) => RecorderStep::Ignored,
            }
        } else {
            if self.held_key == Some(c) {
                self.held_key = None;
            }
            if let Some(chord) = self.captured {
                return RecorderStep::Committed(self.target, chord);
            }
            if self.live_preview() != prev_preview {
                RecorderStep::Changed
            } else {
                RecorderStep::Ignored
            }
        }
    }
}
