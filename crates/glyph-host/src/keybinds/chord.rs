//! Key chords: modifiers plus one key, with their display and parse forms.

use super::*;

/// Whether `code` is a standalone physical modifier key (not valid as a chord trigger key).
#[must_use]
pub const fn is_modifier_keycode(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::SuperLeft
            | KeyCode::SuperRight
    )
}

/// Whether `code` is a valid, round-trip-serializable non-modifier Stage keybinding trigger.
#[cfg(test)]
pub(crate) fn is_supported_keycode(code: KeyCode) -> bool {
    !is_modifier_keycode(code) && parse_keycode_name(&keycode_display_name(code)) == Some(code)
}

/// Complete keybinding chord combining any subset of `(Ctrl, Alt, Shift, Super)` with a physical
/// non-modifier [`KeyCode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub code: KeyCode,
}

impl KeyChord {
    /// Construct a validated [`KeyChord`], rejecting standalone modifier keys and any key code
    /// that cannot round-trip cleanly through [`keycode_display_name`] / [`parse_keycode_name`].
    pub fn new(code: KeyCode, mods: Modifiers) -> Result<Self, String> {
        if is_modifier_keycode(code) {
            return Err(format!(
                "modifier key '{code:?}' cannot be used alone as a keybinding trigger"
            ));
        }
        if parse_keycode_name(&keycode_display_name(code)) != Some(code) {
            return Err(format!(
                "key '{code:?}' is not supported as a Stage keybinding trigger"
            ));
        }
        Ok(Self {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            super_key: mods.super_key,
            code,
        })
    }

    /// Construct a chord using the host's primary WM modifier (`Super` or `Ctrl+Alt`) plus `shift`.
    #[must_use]
    pub const fn with_wm_mod(code: KeyCode, wm_mod: StageModKey, shift: bool) -> Self {
        match wm_mod {
            StageModKey::Super => Self {
                ctrl: false,
                alt: false,
                shift,
                super_key: true,
                code,
            },
            StageModKey::CtrlAlt => Self {
                ctrl: true,
                alt: true,
                shift,
                super_key: false,
                code,
            },
        }
    }

    /// Construct a `Mod+Ctrl` chord (`Ctrl+Super` under `Super`, or `Ctrl+Alt+Super` under
    /// `CtrlAlt` so it never collides with bare `Ctrl+Alt` chords).
    #[must_use]
    pub const fn with_wm_mod_ctrl(code: KeyCode, wm_mod: StageModKey) -> Self {
        match wm_mod {
            StageModKey::Super => Self {
                ctrl: true,
                alt: false,
                shift: false,
                super_key: true,
                code,
            },
            StageModKey::CtrlAlt => Self {
                ctrl: true,
                alt: true,
                shift: false,
                super_key: true,
                code,
            },
        }
    }

    /// Construct a `Mod+Alt` chord (`Alt+Super` under both `Super` and `CtrlAlt` so it never
    /// collides with `Ctrl+Alt`, `Ctrl+Alt+Shift`, or `Ctrl+Alt+Super`).
    #[must_use]
    pub const fn with_wm_mod_alt(code: KeyCode, _wm_mod: StageModKey) -> Self {
        Self {
            ctrl: false,
            alt: true,
            shift: false,
            super_key: true,
            code,
        }
    }

    /// Modifier flags carried by this chord.
    #[must_use]
    pub const fn modifiers(self) -> Modifiers {
        Modifiers {
            shift: self.shift,
            ctrl: self.ctrl,
            alt: self.alt,
            super_key: self.super_key,
        }
    }

    /// Whether a live `(code, mods)` keypress matches this chord exactly.
    #[must_use]
    pub const fn matches(self, code: KeyCode, mods: Modifiers) -> bool {
        self.code as u32 == code as u32
            && self.ctrl == mods.ctrl
            && self.alt == mods.alt
            && self.shift == mods.shift
            && self.super_key == mods.super_key
    }

    /// Platform-appropriate ASCII display label for the `Super`/`Cmd` modifier key
    /// (`"Cmd"` on macOS, `"Super"` on Linux and other platforms).
    #[must_use]
    pub const fn super_label_for_macos(is_macos: bool) -> &'static str {
        if is_macos {
            "Cmd"
        } else {
            "Super"
        }
    }

    /// Canonical portable serialization format (`"Ctrl+Alt+Shift+Super+K"`, always `"Super"`
    /// regardless of host OS so saved `stage.json` files stay portable across Linux and macOS).
    #[must_use]
    pub fn format_canonical(self) -> String {
        self.format_display_for(false)
    }

    /// Human-readable formatting for a specific platform (`"Cmd+T"` on macOS, `"Super+T"`
    /// elsewhere).
    #[must_use]
    pub fn format_display_for(self, is_macos: bool) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.alt {
            parts.push("Alt".to_owned());
        }
        if self.shift {
            parts.push("Shift".to_owned());
        }
        if self.super_key {
            parts.push(Self::super_label_for_macos(is_macos).to_owned());
        }
        parts.push(keycode_display_name(self.code));
        parts.join("+")
    }

    /// Human-readable formatting for the current OS (`"Cmd+T"` on macOS, `"Super+T"` elsewhere).
    #[must_use]
    pub fn format_display(self) -> String {
        self.format_display_for(cfg!(target_os = "macos"))
    }

    /// Parse a chord string such as `"Super+,"`, `"Super++"`, `"Ctrl+Alt+Shift+F"`,
    /// `"Ctrl+Super+K"`, or `"F12"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("keybinding chord cannot be empty".to_owned());
        }
        // Handle literal `+` as the trigger key (`"+"`, `"Super++"`, `"Ctrl+Shift++"`), while
        // still rejecting trailing separators like `"Ctrl+"` or `"Super+++"`.
        let (mod_toks, key_tok): (Vec<&str>, &str) = if trimmed == "+" {
            (Vec::new(), "+")
        } else if let Some(prefix) = trimmed.strip_suffix("++") {
            let prefix = prefix.trim();
            if prefix.is_empty() {
                return Err(format!("malformed keybinding chord '{raw}'"));
            }
            let mods: Vec<&str> = prefix.split('+').map(str::trim).collect();
            if mods.iter().any(|t| t.is_empty()) {
                return Err(format!("malformed keybinding chord '{raw}'"));
            }
            (mods, "+")
        } else {
            let tokens: Vec<&str> = trimmed.split('+').map(str::trim).collect();
            if tokens.iter().any(|t| t.is_empty()) {
                return Err(format!("malformed keybinding chord '{raw}'"));
            }
            let Some((key_tok, mod_toks)) = tokens.split_last() else {
                return Err(format!("malformed keybinding chord '{raw}'"));
            };
            (mod_toks.to_vec(), *key_tok)
        };
        let mut mods = Modifiers::default();
        for tok in mod_toks {
            match tok.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => {
                    if mods.ctrl {
                        return Err(format!("duplicate Ctrl modifier in '{raw}'"));
                    }
                    mods.ctrl = true;
                }
                "alt" | "option" | "opt" => {
                    if mods.alt {
                        return Err(format!("duplicate Alt modifier in '{raw}'"));
                    }
                    mods.alt = true;
                }
                "shift" => {
                    if mods.shift {
                        return Err(format!("duplicate Shift modifier in '{raw}'"));
                    }
                    mods.shift = true;
                }
                "super" | "meta" | "cmd" | "command" | "logo" | "win" => {
                    if mods.super_key {
                        return Err(format!("duplicate Super modifier in '{raw}'"));
                    }
                    mods.super_key = true;
                }
                other => {
                    return Err(format!(
                        "unknown modifier '{other}' in keybinding chord '{raw}'"
                    ));
                }
            }
        }
        let code = parse_keycode_name(key_tok)
            .ok_or_else(|| format!("unknown key '{key_tok}' in keybinding chord '{raw}'"))?;
        Self::new(code, mods)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_display())
    }
}

impl FromStr for KeyChord {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for KeyChord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.format_canonical())
    }
}

impl<'de> Deserialize<'de> for KeyChord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Every key a chord may use: its code, its display name, and any extra lowercase spelling
/// [`parse_keycode_name`] accepts beyond the display name and winit's name.
const KEY_NAMES: &[(KeyCode, &str, &[&str])] = &[
    (KeyCode::KeyA, "A", &[]),
    (KeyCode::KeyB, "B", &[]),
    (KeyCode::KeyC, "C", &[]),
    (KeyCode::KeyD, "D", &[]),
    (KeyCode::KeyE, "E", &[]),
    (KeyCode::KeyF, "F", &[]),
    (KeyCode::KeyG, "G", &[]),
    (KeyCode::KeyH, "H", &[]),
    (KeyCode::KeyI, "I", &[]),
    (KeyCode::KeyJ, "J", &[]),
    (KeyCode::KeyK, "K", &[]),
    (KeyCode::KeyL, "L", &[]),
    (KeyCode::KeyM, "M", &[]),
    (KeyCode::KeyN, "N", &[]),
    (KeyCode::KeyO, "O", &[]),
    (KeyCode::KeyP, "P", &[]),
    (KeyCode::KeyQ, "Q", &[]),
    (KeyCode::KeyR, "R", &[]),
    (KeyCode::KeyS, "S", &[]),
    (KeyCode::KeyT, "T", &[]),
    (KeyCode::KeyU, "U", &[]),
    (KeyCode::KeyV, "V", &[]),
    (KeyCode::KeyW, "W", &[]),
    (KeyCode::KeyX, "X", &[]),
    (KeyCode::KeyY, "Y", &[]),
    (KeyCode::KeyZ, "Z", &[]),
    (KeyCode::Digit0, "0", &[]),
    (KeyCode::Digit1, "1", &[]),
    (KeyCode::Digit2, "2", &[]),
    (KeyCode::Digit3, "3", &[]),
    (KeyCode::Digit4, "4", &[]),
    (KeyCode::Digit5, "5", &[]),
    (KeyCode::Digit6, "6", &[]),
    (KeyCode::Digit7, "7", &[]),
    (KeyCode::Digit8, "8", &[]),
    (KeyCode::Digit9, "9", &[]),
    (KeyCode::ArrowLeft, "Left", &[]),
    (KeyCode::ArrowRight, "Right", &[]),
    (KeyCode::ArrowUp, "Up", &[]),
    (KeyCode::ArrowDown, "Down", &[]),
    (KeyCode::BracketLeft, "[", &["lbracket"]),
    (KeyCode::BracketRight, "]", &["rbracket"]),
    (KeyCode::Backslash, "\\", &[]),
    (KeyCode::Slash, "/", &[]),
    (KeyCode::Comma, ",", &[]),
    (KeyCode::Period, ".", &[]),
    (KeyCode::Semicolon, ";", &[]),
    (KeyCode::Quote, "'", &["apostrophe"]),
    (KeyCode::Minus, "-", &[]),
    (KeyCode::Equal, "=", &["equals"]),
    (KeyCode::Backquote, "`", &["grave"]),
    (KeyCode::Space, "Space", &[]),
    (KeyCode::Enter, "Enter", &["return"]),
    (KeyCode::Tab, "Tab", &[]),
    (KeyCode::Backspace, "Backspace", &[]),
    (KeyCode::Delete, "Delete", &["del"]),
    (KeyCode::Insert, "Insert", &["ins"]),
    (KeyCode::Home, "Home", &[]),
    (KeyCode::End, "End", &[]),
    (KeyCode::PageUp, "PageUp", &["pgup"]),
    (KeyCode::PageDown, "PageDown", &["pgdn"]),
    (KeyCode::Escape, "Escape", &["esc"]),
    (KeyCode::F1, "F1", &[]),
    (KeyCode::F2, "F2", &[]),
    (KeyCode::F3, "F3", &[]),
    (KeyCode::F4, "F4", &[]),
    (KeyCode::F5, "F5", &[]),
    (KeyCode::F6, "F6", &[]),
    (KeyCode::F7, "F7", &[]),
    (KeyCode::F8, "F8", &[]),
    (KeyCode::F9, "F9", &[]),
    (KeyCode::F10, "F10", &[]),
    (KeyCode::F11, "F11", &[]),
    (KeyCode::F12, "F12", &[]),
    (KeyCode::F13, "F13", &[]),
    (KeyCode::F14, "F14", &[]),
    (KeyCode::F15, "F15", &[]),
    (KeyCode::F16, "F16", &[]),
    (KeyCode::F17, "F17", &[]),
    (KeyCode::F18, "F18", &[]),
    (KeyCode::F19, "F19", &[]),
    (KeyCode::F20, "F20", &[]),
    (KeyCode::F21, "F21", &[]),
    (KeyCode::F22, "F22", &[]),
    (KeyCode::F23, "F23", &[]),
    (KeyCode::F24, "F24", &[]),
    (KeyCode::Numpad0, "Numpad0", &[]),
    (KeyCode::Numpad1, "Numpad1", &[]),
    (KeyCode::Numpad2, "Numpad2", &[]),
    (KeyCode::Numpad3, "Numpad3", &[]),
    (KeyCode::Numpad4, "Numpad4", &[]),
    (KeyCode::Numpad5, "Numpad5", &[]),
    (KeyCode::Numpad6, "Numpad6", &[]),
    (KeyCode::Numpad7, "Numpad7", &[]),
    (KeyCode::Numpad8, "Numpad8", &[]),
    (KeyCode::Numpad9, "Numpad9", &[]),
    (KeyCode::NumpadEnter, "NumpadEnter", &[]),
    (KeyCode::NumpadAdd, "NumpadAdd", &["plus", "+"]),
    (KeyCode::NumpadSubtract, "NumpadSubtract", &[]),
    (KeyCode::NumpadMultiply, "NumpadMultiply", &[]),
    (KeyCode::NumpadDivide, "NumpadDivide", &[]),
    (KeyCode::NumpadDecimal, "NumpadDecimal", &[]),
    (KeyCode::NumpadEqual, "NumpadEqual", &[]),
    (KeyCode::NumpadComma, "NumpadComma", &[]),
    (KeyCode::PrintScreen, "PrintScreen", &[]),
    (KeyCode::ScrollLock, "ScrollLock", &[]),
    (KeyCode::Pause, "Pause", &[]),
    (KeyCode::CapsLock, "CapsLock", &[]),
    (KeyCode::NumLock, "NumLock", &[]),
    (KeyCode::IntlBackslash, "IntlBackslash", &[]),
    (KeyCode::IntlRo, "IntlRo", &[]),
    (KeyCode::IntlYen, "IntlYen", &[]),
    (KeyCode::ContextMenu, "ContextMenu", &["menu"]),
];

/// Display name of `code` (`"A"`, `"["`, `"Left"`, `"F1"`), or winit's name for keys outside
/// `KEY_NAMES`.
#[must_use]
pub fn keycode_display_name(code: KeyCode) -> String {
    KEY_NAMES
        .iter()
        .find(|(c, _, _)| *c == code)
        .map_or_else(|| format!("{code:?}"), |(_, name, _)| (*name).to_owned())
}

/// Parse a key of `KEY_NAMES` from its display name (`"["`, `"Left"`, `"A"`), its winit name
/// (`"BracketLeft"`, `"ArrowLeft"`, `"KeyA"`) or an alias (`"esc"`), ignoring case.
#[must_use]
pub fn parse_keycode_name(raw: &str) -> Option<KeyCode> {
    let wanted = raw.trim().to_ascii_lowercase();
    KEY_NAMES
        .iter()
        .find(|(code, name, aliases)| {
            name.eq_ignore_ascii_case(&wanted)
                || format!("{code:?}").eq_ignore_ascii_case(&wanted)
                || aliases.contains(&wanted.as_str())
        })
        .map(|(code, _, _)| *code)
}
