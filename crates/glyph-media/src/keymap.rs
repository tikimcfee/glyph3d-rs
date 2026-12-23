//! Canonical W3C `KeyboardEvent.code` / `KeyboardEvent.key` and [`glyph_port::MouseButton`]
//! mappings to Linux `evdev` (`input-event-codes.h`) and macOS virtual keycodes (`HIToolbox`).
//!
//! Shared by `g3d-desk` Linux (`ConnectToEIS`) and macOS (`CoreGraphics`) input backends so
//! Stage's `SurfaceInput::Key` / `PointerButton` events translate deterministically across hosts.

use glyph_port::MouseButton;

/// Linux `BTN_LEFT` (`0x110`).
pub const BTN_LEFT: u32 = 0x110;
/// Linux `BTN_RIGHT` (`0x111`).
pub const BTN_RIGHT: u32 = 0x111;
/// Linux `BTN_MIDDLE` (`0x112`).
pub const BTN_MIDDLE: u32 = 0x112;
/// Linux `BTN_SIDE` (`0x113`, browser back).
pub const BTN_SIDE: u32 = 0x113;
/// Linux `BTN_EXTRA` (`0x114`, browser forward).
pub const BTN_EXTRA: u32 = 0x114;

/// Map a [`MouseButton`] to a Linux `evdev` button code (`BTN_*`).
#[must_use]
pub const fn mouse_button_to_evdev(btn: MouseButton) -> Option<u32> {
    match btn {
        MouseButton::Left => Some(BTN_LEFT),
        MouseButton::Right => Some(BTN_RIGHT),
        MouseButton::Middle => Some(BTN_MIDDLE),
        MouseButton::Other(3) | MouseButton::Other(8) => Some(BTN_SIDE),
        MouseButton::Other(4) | MouseButton::Other(9) => Some(BTN_EXTRA),
        MouseButton::Other(_) => None,
    }
}

/// Translate a W3C physical `KeyboardEvent.code` (preferred) or logical `KeyboardEvent.key`
/// fallback into a Linux `evdev` keycode (`KEY_*` from `linux/input-event-codes.h`).
#[must_use]
pub fn w3c_to_evdev(code: Option<&str>, key: &str) -> Option<u32> {
    if let Some(c) = code {
        if let Some(ev) = w3c_code_to_evdev(c) {
            return Some(ev);
        }
    }
    w3c_key_fallback_to_evdev(key)
}

/// Translate a W3C physical `KeyboardEvent.code` string (e.g. `"KeyA"`, `"BracketLeft"`,
/// `"ControlLeft"`, `"MetaLeft"`) into a Linux `evdev` keycode.
#[must_use]
pub fn w3c_code_to_evdev(code: &str) -> Option<u32> {
    let ev = match code {
        "Escape" => 1,
        "Digit1" => 2,
        "Digit2" => 3,
        "Digit3" => 4,
        "Digit4" => 5,
        "Digit5" => 6,
        "Digit6" => 7,
        "Digit7" => 8,
        "Digit8" => 9,
        "Digit9" => 10,
        "Digit0" => 11,
        "Minus" => 12,
        "Equal" => 13,
        "Backspace" => 14,
        "Tab" => 15,
        "KeyQ" => 16,
        "KeyW" => 17,
        "KeyE" => 18,
        "KeyR" => 19,
        "KeyT" => 20,
        "KeyY" => 21,
        "KeyU" => 22,
        "KeyI" => 23,
        "KeyO" => 24,
        "KeyP" => 25,
        "BracketLeft" => 26,
        "BracketRight" => 27,
        "Enter" => 28,
        "ControlLeft" => 29,
        "KeyA" => 30,
        "KeyS" => 31,
        "KeyD" => 32,
        "KeyF" => 33,
        "KeyG" => 34,
        "KeyH" => 35,
        "KeyJ" => 36,
        "KeyK" => 37,
        "KeyL" => 38,
        "Semicolon" => 39,
        "Quote" => 40,
        "Backquote" => 41,
        "ShiftLeft" => 42,
        "Backslash" => 43,
        "KeyZ" => 44,
        "KeyX" => 45,
        "KeyC" => 46,
        "KeyV" => 47,
        "KeyB" => 48,
        "KeyN" => 49,
        "KeyM" => 50,
        "Comma" => 51,
        "Period" => 52,
        "Slash" => 53,
        "ShiftRight" => 54,
        "NumpadMultiply" => 55,
        "AltLeft" => 56,
        "Space" => 57,
        "CapsLock" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "NumLock" => 69,
        "ScrollLock" => 70,
        "Numpad7" => 71,
        "Numpad8" => 72,
        "Numpad9" => 73,
        "NumpadSubtract" => 74,
        "Numpad4" => 75,
        "Numpad5" => 76,
        "Numpad6" => 77,
        "NumpadAdd" => 78,
        "Numpad1" => 79,
        "Numpad2" => 80,
        "Numpad3" => 81,
        "Numpad0" => 82,
        "NumpadDecimal" => 83,
        "IntlBackslash" => 86,
        "F11" => 87,
        "F12" => 88,
        "NumpadEnter" => 96,
        "ControlRight" => 97,
        "NumpadDivide" => 98,
        "PrintScreen" => 99,
        "AltRight" => 100,
        "Home" => 102,
        "ArrowUp" => 103,
        "PageUp" => 104,
        "ArrowLeft" => 105,
        "ArrowRight" => 106,
        "End" => 107,
        "ArrowDown" => 108,
        "PageDown" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "AudioVolumeMute" => 113,
        "AudioVolumeDown" => 114,
        "AudioVolumeUp" => 115,
        "NumpadEqual" => 117,
        "Pause" => 119,
        "NumpadComma" => 121,
        "MetaLeft" | "SuperLeft" | "OSLeft" => 125,
        "MetaRight" | "SuperRight" | "OSRight" => 126,
        "ContextMenu" => 127,
        "F13" => 183,
        "F14" => 184,
        "F15" => 185,
        "F16" => 186,
        "F17" => 187,
        "F18" => 188,
        "F19" => 189,
        "F20" => 190,
        "F21" => 191,
        "F22" => 192,
        "F23" => 193,
        "F24" => 194,
        _ => return None,
    };
    Some(ev)
}

fn w3c_key_fallback_to_evdev(key: &str) -> Option<u32> {
    match key {
        "Escape" => Some(1),
        "Backspace" => Some(14),
        "Tab" => Some(15),
        "Enter" => Some(28),
        "Control" => Some(29),
        "Shift" => Some(42),
        "Alt" => Some(56),
        " " => Some(57),
        "CapsLock" => Some(58),
        "Home" => Some(102),
        "ArrowUp" => Some(103),
        "PageUp" => Some(104),
        "ArrowLeft" => Some(105),
        "ArrowRight" => Some(106),
        "End" => Some(107),
        "ArrowDown" => Some(108),
        "PageDown" => Some(109),
        "Insert" => Some(110),
        "Delete" => Some(111),
        "Meta" | "Super" => Some(125),
        "a" | "A" => Some(30),
        "b" | "B" => Some(48),
        "c" | "C" => Some(46),
        "d" | "D" => Some(32),
        "e" | "E" => Some(18),
        "f" | "F" => Some(33),
        "g" | "G" => Some(34),
        "h" | "H" => Some(35),
        "i" | "I" => Some(23),
        "j" | "J" => Some(36),
        "k" | "K" => Some(37),
        "l" | "L" => Some(38),
        "m" | "M" => Some(50),
        "n" | "N" => Some(49),
        "o" | "O" => Some(24),
        "p" | "P" => Some(25),
        "q" | "Q" => Some(16),
        "r" | "R" => Some(19),
        "s" | "S" => Some(31),
        "t" | "T" => Some(20),
        "u" | "U" => Some(22),
        "v" | "V" => Some(47),
        "w" | "W" => Some(17),
        "x" | "X" => Some(45),
        "y" | "Y" => Some(21),
        "z" | "Z" => Some(44),
        "1" | "!" => Some(2),
        "2" | "@" => Some(3),
        "3" | "#" => Some(4),
        "4" | "$" => Some(5),
        "5" | "%" => Some(6),
        "6" | "^" => Some(7),
        "7" | "&" => Some(8),
        "8" | "*" => Some(9),
        "9" | "(" => Some(10),
        "0" | ")" => Some(11),
        "-" | "_" => Some(12),
        "=" | "+" => Some(13),
        "[" | "{" => Some(26),
        "]" | "}" => Some(27),
        ";" | ":" => Some(39),
        "'" | "\"" => Some(40),
        "`" | "~" => Some(41),
        "\\" | "|" => Some(43),
        "," | "<" => Some(51),
        "." | ">" => Some(52),
        "/" | "?" => Some(53),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w3c_codes_and_fallbacks_map_to_canonical_evdev_values() {
        assert_eq!(w3c_to_evdev(Some("KeyA"), "a"), Some(30));
        assert_eq!(w3c_to_evdev(Some("BracketLeft"), "["), Some(26));
        assert_eq!(w3c_to_evdev(Some("MetaLeft"), "Meta"), Some(125));
        assert_eq!(w3c_to_evdev(Some("ControlRight"), "Control"), Some(97));
        assert_eq!(w3c_to_evdev(Some("F12"), "F12"), Some(88));
        assert_eq!(w3c_to_evdev(None, "Enter"), Some(28));
        assert_eq!(w3c_to_evdev(None, " "), Some(57));
        assert_eq!(w3c_to_evdev(None, "UnknownKey"), None);
    }

    #[test]
    fn mouse_buttons_map_to_evdev() {
        assert_eq!(mouse_button_to_evdev(MouseButton::Left), Some(BTN_LEFT));
        assert_eq!(mouse_button_to_evdev(MouseButton::Right), Some(BTN_RIGHT));
        assert_eq!(mouse_button_to_evdev(MouseButton::Middle), Some(BTN_MIDDLE));
        assert_eq!(mouse_button_to_evdev(MouseButton::Other(8)), Some(BTN_SIDE));
    }
}
