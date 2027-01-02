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
        // A Mac counts the sixth button and up from 5; Wayland gives the evdev code itself.
        MouseButton::Other(n @ 5..=7) => Some(BTN_EXTRA + n as u32 - 4),
        MouseButton::Other(n @ 0x110..=0x117) => Some(n as u32),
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
        "IntlRo" => 89,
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
        "Lang1" => 122,
        "Lang2" => 123,
        "IntlYen" => 124,
        "MetaLeft" | "SuperLeft" | "OSLeft" => 125,
        "MetaRight" | "SuperRight" | "OSRight" => 126,
        "ContextMenu" => 127,
        "MediaTrackNext" => 163,
        "MediaPlayPause" => 164,
        "MediaTrackPrevious" => 165,
        "MediaStop" => 166,
        "NumpadParenLeft" => 179,
        "NumpadParenRight" => 180,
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
        "Lang5" => 85,
        "Katakana" | "Lang3" => 90,
        "Hiragana" | "Lang4" => 91,
        "Convert" => 92,
        "KanaMode" => 93,
        "NonConvert" => 94,
        "BrowserStop" => 128,
        "Again" => 129,
        "Props" => 130,
        "Undo" => 131,
        "Copy" => 133,
        "Open" => 134,
        "Paste" => 135,
        "Find" => 136,
        "Cut" => 137,
        "Help" => 138,
        "LaunchApp2" => 140,
        "LaunchMail" => 155,
        "BrowserFavorites" => 156,
        "LaunchApp1" => 157,
        "BrowserBack" => 158,
        "BrowserForward" => 159,
        "Eject" => 161,
        "MediaSelect" => 171,
        "BrowserHome" => 172,
        "BrowserRefresh" => 173,
        "BrowserSearch" => 217,
        // Power, Sleep and WakeUp stay with the keyboard they are on.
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

/// macOS CoreGraphics `kCGMouseButtonLeft` (`0`).
pub const CG_MOUSE_BUTTON_LEFT: u32 = 0;
/// macOS CoreGraphics `kCGMouseButtonRight` (`1`).
pub const CG_MOUSE_BUTTON_RIGHT: u32 = 1;
/// macOS CoreGraphics `kCGMouseButtonCenter` (`2`).
pub const CG_MOUSE_BUTTON_CENTER: u32 = 2;
/// macOS CoreGraphics button 3 (browser back / side).
pub const CG_MOUSE_BUTTON_BACK: u32 = 3;
/// macOS CoreGraphics button 4 (browser forward / extra).
pub const CG_MOUSE_BUTTON_FORWARD: u32 = 4;

/// Map a [`MouseButton`] to a macOS CoreGraphics `CGMouseButton` constant (`0..=4`).
#[must_use]
pub const fn mouse_button_to_cg(btn: MouseButton) -> Option<u32> {
    match btn {
        MouseButton::Left => Some(CG_MOUSE_BUTTON_LEFT),
        MouseButton::Right => Some(CG_MOUSE_BUTTON_RIGHT),
        MouseButton::Middle => Some(CG_MOUSE_BUTTON_CENTER),
        MouseButton::Other(3) | MouseButton::Other(8) => Some(CG_MOUSE_BUTTON_BACK),
        MouseButton::Other(4) | MouseButton::Other(9) => Some(CG_MOUSE_BUTTON_FORWARD),
        MouseButton::Other(_) => None,
    }
}

/// Translate a W3C physical `KeyboardEvent.code` (preferred) or logical `KeyboardEvent.key`
/// fallback into a macOS `HIToolbox` (`Events.h`) virtual keycode (`kVK_*`).
#[must_use]
pub fn w3c_to_macos_vk(code: Option<&str>, key: &str) -> Option<u16> {
    if let Some(c) = code {
        if let Some(vk) = w3c_code_to_macos_vk(c) {
            return Some(vk);
        }
    }
    w3c_key_fallback_to_macos_vk(key)
}

/// Translate a W3C physical `KeyboardEvent.code` string into a macOS `HIToolbox` virtual keycode
/// (`kVK_*` from `<Carbon/HIToolbox/Events.h>`).
#[must_use]
pub fn w3c_code_to_macos_vk(code: &str) -> Option<u16> {
    let vk = match code {
        "KeyA" => 0x00,
        "KeyS" => 0x01,
        "KeyD" => 0x02,
        "KeyF" => 0x03,
        "KeyH" => 0x04,
        "KeyG" => 0x05,
        "KeyZ" => 0x06,
        "KeyX" => 0x07,
        "KeyC" => 0x08,
        "KeyV" => 0x09,
        "IntlBackslash" => 0x0A,
        "KeyB" => 0x0B,
        "KeyQ" => 0x0C,
        "KeyW" => 0x0D,
        "KeyE" => 0x0E,
        "KeyR" => 0x0F,
        "KeyY" => 0x10,
        "KeyT" => 0x11,
        "Digit1" => 0x12,
        "Digit2" => 0x13,
        "Digit3" => 0x14,
        "Digit4" => 0x15,
        "Digit6" => 0x16,
        "Digit5" => 0x17,
        "Equal" => 0x18,
        "Digit9" => 0x19,
        "Digit7" => 0x1A,
        "Minus" => 0x1B,
        "Digit8" => 0x1C,
        "Digit0" => 0x1D,
        "BracketRight" => 0x1E,
        "KeyO" => 0x1F,
        "KeyU" => 0x20,
        "BracketLeft" => 0x21,
        "KeyI" => 0x22,
        "KeyP" => 0x23,
        "Enter" => 0x24,
        "KeyL" => 0x25,
        "KeyJ" => 0x26,
        "Quote" => 0x27,
        "KeyK" => 0x28,
        "Semicolon" => 0x29,
        "Backslash" => 0x2A,
        "Comma" => 0x2B,
        "Slash" => 0x2C,
        "KeyN" => 0x2D,
        "KeyM" => 0x2E,
        "Period" => 0x2F,
        "Tab" => 0x30,
        "Space" => 0x31,
        "Backquote" => 0x32,
        "Backspace" => 0x33,
        "Escape" => 0x35,
        "MetaRight" | "SuperRight" | "OSRight" => 0x36,
        "MetaLeft" | "SuperLeft" | "OSLeft" => 0x37,
        "ShiftLeft" => 0x38,
        "CapsLock" => 0x39,
        "AltLeft" => 0x3A,
        "ControlLeft" => 0x3B,
        "ShiftRight" => 0x3C,
        "AltRight" => 0x3D,
        "ControlRight" => 0x3E,
        "F17" => 0x40,
        "NumpadDecimal" => 0x41,
        "NumpadMultiply" => 0x43,
        "NumpadAdd" => 0x45,
        "NumLock" => 0x47,
        "AudioVolumeUp" => 0x48,
        "AudioVolumeDown" => 0x49,
        "AudioVolumeMute" => 0x4A,
        "NumpadDivide" => 0x4B,
        "NumpadEnter" => 0x4C,
        "NumpadSubtract" => 0x4E,
        "F18" => 0x4F,
        "F19" => 0x50,
        "NumpadEqual" => 0x51,
        "Numpad0" => 0x52,
        "Numpad1" => 0x53,
        "Numpad2" => 0x54,
        "Numpad3" => 0x55,
        "Numpad4" => 0x56,
        "Numpad5" => 0x57,
        "Numpad6" => 0x58,
        "Numpad7" => 0x59,
        "F20" => 0x5A,
        "Numpad8" => 0x5B,
        "Numpad9" => 0x5C,
        "F5" => 0x60,
        "F6" => 0x61,
        "F7" => 0x62,
        "F3" => 0x63,
        "F8" => 0x64,
        "F9" => 0x65,
        "F11" => 0x67,
        "F13" | "PrintScreen" => 0x69,
        "F16" => 0x6A,
        "F14" | "ScrollLock" => 0x6B,
        "F10" => 0x6D,
        "ContextMenu" => 0x6E,
        "F12" => 0x6F,
        "F15" | "Pause" => 0x71,
        "Insert" => 0x72,
        "Home" => 0x73,
        "PageUp" => 0x74,
        "Delete" => 0x75,
        "F4" => 0x76,
        "End" => 0x77,
        "F2" => 0x78,
        "PageDown" => 0x79,
        "F1" => 0x7A,
        "ArrowLeft" => 0x7B,
        "ArrowRight" => 0x7C,
        "ArrowDown" => 0x7D,
        "ArrowUp" => 0x7E,
        _ => return None,
    };
    Some(vk)
}

fn w3c_key_fallback_to_macos_vk(key: &str) -> Option<u16> {
    match key {
        "Escape" => Some(0x35),
        "Backspace" => Some(0x33),
        "Tab" => Some(0x30),
        "Enter" => Some(0x24),
        "Control" => Some(0x3B),
        "Shift" => Some(0x38),
        "Alt" => Some(0x3A),
        " " => Some(0x31),
        "CapsLock" => Some(0x39),
        "Home" => Some(0x73),
        "ArrowUp" => Some(0x7E),
        "PageUp" => Some(0x74),
        "ArrowLeft" => Some(0x7B),
        "ArrowRight" => Some(0x7C),
        "End" => Some(0x77),
        "ArrowDown" => Some(0x7D),
        "PageDown" => Some(0x79),
        "Insert" => Some(0x72),
        "Delete" => Some(0x75),
        "Meta" | "Super" => Some(0x37),
        "a" | "A" => Some(0x00),
        "b" | "B" => Some(0x0B),
        "c" | "C" => Some(0x08),
        "d" | "D" => Some(0x02),
        "e" | "E" => Some(0x0E),
        "f" | "F" => Some(0x03),
        "g" | "G" => Some(0x05),
        "h" | "H" => Some(0x04),
        "i" | "I" => Some(0x22),
        "j" | "J" => Some(0x26),
        "k" | "K" => Some(0x28),
        "l" | "L" => Some(0x25),
        "m" | "M" => Some(0x2E),
        "n" | "N" => Some(0x2D),
        "o" | "O" => Some(0x1F),
        "p" | "P" => Some(0x23),
        "q" | "Q" => Some(0x0C),
        "r" | "R" => Some(0x0F),
        "s" | "S" => Some(0x01),
        "t" | "T" => Some(0x11),
        "u" | "U" => Some(0x20),
        "v" | "V" => Some(0x09),
        "w" | "W" => Some(0x0D),
        "x" | "X" => Some(0x07),
        "y" | "Y" => Some(0x10),
        "z" | "Z" => Some(0x06),
        "1" | "!" => Some(0x12),
        "2" | "@" => Some(0x13),
        "3" | "#" => Some(0x14),
        "4" | "$" => Some(0x15),
        "5" | "%" => Some(0x17),
        "6" | "^" => Some(0x16),
        "7" | "&" => Some(0x1A),
        "8" | "*" => Some(0x1C),
        "9" | "(" => Some(0x19),
        "0" | ")" => Some(0x1D),
        "-" | "_" => Some(0x1B),
        "=" | "+" => Some(0x18),
        "[" | "{" => Some(0x21),
        "]" | "}" => Some(0x1E),
        ";" | ":" => Some(0x29),
        "'" | "\"" => Some(0x27),
        "`" | "~" => Some(0x32),
        "\\" | "|" => Some(0x2A),
        "," | "<" => Some(0x2B),
        "." | ">" => Some(0x2F),
        "/" | "?" => Some(0x2C),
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
        assert_eq!(w3c_to_evdev(Some("BrowserBack"), ""), Some(158));
        assert_eq!(w3c_to_evdev(Some("Help"), ""), Some(138));
        assert_eq!(w3c_to_evdev(Some("Power"), ""), None);
    }

    #[test]
    fn mouse_buttons_map_to_evdev() {
        assert_eq!(mouse_button_to_evdev(MouseButton::Left), Some(BTN_LEFT));
        assert_eq!(mouse_button_to_evdev(MouseButton::Right), Some(BTN_RIGHT));
        assert_eq!(mouse_button_to_evdev(MouseButton::Middle), Some(BTN_MIDDLE));
        assert_eq!(mouse_button_to_evdev(MouseButton::Other(8)), Some(BTN_SIDE));
        for (mac, evdev) in [(5, 0x115), (6, 0x116), (7, 0x117)] {
            assert_eq!(mouse_button_to_evdev(MouseButton::Other(mac)), Some(evdev));
            let wayland = MouseButton::Other(evdev as u16);
            assert_eq!(mouse_button_to_evdev(wayland), Some(evdev));
        }
        assert_eq!(mouse_button_to_evdev(MouseButton::Other(10)), None);
    }

    #[test]
    fn w3c_codes_and_fallbacks_map_to_canonical_macos_hitoolbox_values() {
        assert_eq!(w3c_to_macos_vk(Some("KeyA"), "a"), Some(0x00));
        assert_eq!(w3c_to_macos_vk(Some("BracketLeft"), "["), Some(0x21));
        assert_eq!(w3c_to_macos_vk(Some("MetaLeft"), "Meta"), Some(0x37));
        assert_eq!(w3c_to_macos_vk(Some("MetaRight"), "Meta"), Some(0x36));
        assert_eq!(w3c_to_macos_vk(Some("ControlRight"), "Control"), Some(0x3E));
        assert_eq!(w3c_to_macos_vk(Some("F12"), "F12"), Some(0x6F));
        assert_eq!(w3c_to_macos_vk(None, "Enter"), Some(0x24));
        assert_eq!(w3c_to_macos_vk(None, " "), Some(0x31));
        assert_eq!(w3c_to_macos_vk(None, "UnknownKey"), None);
    }

    #[test]
    fn mouse_buttons_map_to_coregraphics() {
        assert_eq!(
            mouse_button_to_cg(MouseButton::Left),
            Some(CG_MOUSE_BUTTON_LEFT)
        );
        assert_eq!(
            mouse_button_to_cg(MouseButton::Right),
            Some(CG_MOUSE_BUTTON_RIGHT)
        );
        assert_eq!(
            mouse_button_to_cg(MouseButton::Middle),
            Some(CG_MOUSE_BUTTON_CENTER)
        );
        assert_eq!(
            mouse_button_to_cg(MouseButton::Other(8)),
            Some(CG_MOUSE_BUTTON_BACK)
        );
        assert_eq!(
            mouse_button_to_cg(MouseButton::Other(9)),
            Some(CG_MOUSE_BUTTON_FORWARD)
        );
    }
}
