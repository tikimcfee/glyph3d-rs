//! Key chords (`app.key` specs such as `cmd+shift+k`) and typed text (`app.type`)
//! resolved into the physical keys, logical keys and modifiers winit would report.

use winit::keyboard::{
    Key, KeyCode, ModifiersState, NamedKey, NativeKeyCode, PhysicalKey, SmolStr,
};

use super::{parse_mods, ScriptKey, ScriptKeyPhase};

/// Parse a chord specification such as `cmd+d`, `cmd+shift+d`, `shift+Tab`, `Enter`,
/// `Escape`, `cmd+backslash`, `cmd+\`, or `F1` into a [`ScriptKey`].
pub fn parse_key_chord(spec: &str) -> Result<ScriptKey, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty key chord".to_string());
    }

    // Split `mod1+mod2+key` while preserving `+` itself as the key when written `+` or `cmd++`.
    let (mod_prefix, key_tok) = if trimmed == "+" {
        ("", "+")
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        (prefix, "+")
    } else if let Some((mods_part, last)) = trimmed.rsplit_once('+') {
        if last.is_empty() {
            return Err(format!("missing key after '+' in '{spec}'"));
        }
        (mods_part, last)
    } else {
        ("", trimmed)
    };

    let mut mods = if mod_prefix.is_empty() {
        ModifiersState::empty()
    } else {
        parse_mods(mod_prefix)?
    };

    let (code, logical, text, extra_shift) = resolve_key_token(key_tok, mods)?;
    if extra_shift {
        mods |= ModifiersState::SHIFT;
    }
    Ok(ScriptKey {
        physical: PhysicalKey::Code(code),
        logical,
        text,
        mods,
        phase: ScriptKeyPhase::Tap,
    })
}

fn resolve_key_token(
    tok: &str,
    mods: ModifiersState,
) -> Result<(KeyCode, Key, Option<String>, bool), String> {
    let shift = mods.shift_key();
    let has_chord_mod = mods.super_key() || mods.control_key() || mods.alt_key();

    // Single ASCII letter: `a`..`z` / `A`..`Z` (`cmd+d` and `cmd+D` both mean `KeyD` without
    // implicit Shift unless `shift+` was written explicitly).
    if tok.len() == 1 {
        let ch = tok.chars().next().expect("tok len == 1");
        if ch.is_ascii_alphabetic() {
            let code = letter_keycode(ch);
            let out_ch = if shift {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
            let s = out_ch.to_string();
            let text = (!mods.super_key()).then(|| s.clone());
            return Ok((code, Key::Character(SmolStr::new(&s)), text, false));
        }
        if ch.is_ascii_digit() {
            let code = digit_keycode(ch);
            let out = if shift { shifted_digit(ch) } else { ch }.to_string();
            let text = (!mods.super_key()).then(|| out.clone());
            return Ok((code, Key::Character(SmolStr::new(&out)), text, false));
        }
    }

    // Explicit W3C `KeyA`..`KeyZ` or `Digit0`..`Digit9`.
    if tok.len() == 4 && tok[..3].eq_ignore_ascii_case("key") {
        let ch = tok.chars().nth(3).expect("len == 4");
        if ch.is_ascii_alphabetic() {
            let code = letter_keycode(ch);
            let out_ch = if shift {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
            let s = out_ch.to_string();
            let text = (!mods.super_key()).then(|| s.clone());
            return Ok((code, Key::Character(SmolStr::new(&s)), text, false));
        }
    }
    if tok.len() == 6 && tok[..5].eq_ignore_ascii_case("digit") {
        let ch = tok.chars().nth(5).expect("len == 6");
        if ch.is_ascii_digit() {
            let code = digit_keycode(ch);
            let out = if shift { shifted_digit(ch) } else { ch }.to_string();
            let text = (!mods.super_key()).then(|| out.clone());
            return Ok((code, Key::Character(SmolStr::new(&out)), text, false));
        }
    }

    let sym = |code: KeyCode, unshifted: &str, shifted: &str, force_shift: bool| {
        let use_s = if shift || force_shift {
            shifted
        } else {
            unshifted
        };
        let text = (!has_chord_mod || (!mods.super_key() && !mods.control_key()))
            .then(|| use_s.to_string());
        Ok((code, Key::Character(SmolStr::new(use_s)), text, force_shift))
    };

    match tok.to_ascii_lowercase().as_str() {
        "enter" | "return" => Ok((KeyCode::Enter, Key::Named(NamedKey::Enter), None, false)),
        "tab" => Ok((KeyCode::Tab, Key::Named(NamedKey::Tab), None, false)),
        "escape" | "esc" => Ok((KeyCode::Escape, Key::Named(NamedKey::Escape), None, false)),
        "space" | " " => Ok((
            KeyCode::Space,
            Key::Named(NamedKey::Space),
            Some(" ".to_string()),
            false,
        )),
        "backspace" => Ok((
            KeyCode::Backspace,
            Key::Named(NamedKey::Backspace),
            None,
            false,
        )),
        "delete" | "del" => Ok((KeyCode::Delete, Key::Named(NamedKey::Delete), None, false)),
        "insert" => Ok((KeyCode::Insert, Key::Named(NamedKey::Insert), None, false)),
        "home" => Ok((KeyCode::Home, Key::Named(NamedKey::Home), None, false)),
        "end" => Ok((KeyCode::End, Key::Named(NamedKey::End), None, false)),
        "pageup" | "pgup" => Ok((KeyCode::PageUp, Key::Named(NamedKey::PageUp), None, false)),
        "pagedown" | "pgdn" => Ok((
            KeyCode::PageDown,
            Key::Named(NamedKey::PageDown),
            None,
            false,
        )),
        "arrowup" | "up" => Ok((KeyCode::ArrowUp, Key::Named(NamedKey::ArrowUp), None, false)),
        "arrowdown" | "down" => Ok((
            KeyCode::ArrowDown,
            Key::Named(NamedKey::ArrowDown),
            None,
            false,
        )),
        "arrowleft" | "left" => Ok((
            KeyCode::ArrowLeft,
            Key::Named(NamedKey::ArrowLeft),
            None,
            false,
        )),
        "arrowright" | "right" => Ok((
            KeyCode::ArrowRight,
            Key::Named(NamedKey::ArrowRight),
            None,
            false,
        )),
        "f1" => Ok((KeyCode::F1, Key::Named(NamedKey::F1), None, false)),
        "f2" => Ok((KeyCode::F2, Key::Named(NamedKey::F2), None, false)),
        "f3" => Ok((KeyCode::F3, Key::Named(NamedKey::F3), None, false)),
        "f4" => Ok((KeyCode::F4, Key::Named(NamedKey::F4), None, false)),
        "f5" => Ok((KeyCode::F5, Key::Named(NamedKey::F5), None, false)),
        "f6" => Ok((KeyCode::F6, Key::Named(NamedKey::F6), None, false)),
        "f7" => Ok((KeyCode::F7, Key::Named(NamedKey::F7), None, false)),
        "f8" => Ok((KeyCode::F8, Key::Named(NamedKey::F8), None, false)),
        "f9" => Ok((KeyCode::F9, Key::Named(NamedKey::F9), None, false)),
        "f10" => Ok((KeyCode::F10, Key::Named(NamedKey::F10), None, false)),
        "f11" => Ok((KeyCode::F11, Key::Named(NamedKey::F11), None, false)),
        "f12" => Ok((KeyCode::F12, Key::Named(NamedKey::F12), None, false)),
        "f13" => Ok((KeyCode::F13, Key::Named(NamedKey::F13), None, false)),
        "f14" => Ok((KeyCode::F14, Key::Named(NamedKey::F14), None, false)),
        "f15" => Ok((KeyCode::F15, Key::Named(NamedKey::F15), None, false)),
        "f16" => Ok((KeyCode::F16, Key::Named(NamedKey::F16), None, false)),
        "f17" => Ok((KeyCode::F17, Key::Named(NamedKey::F17), None, false)),
        "f18" => Ok((KeyCode::F18, Key::Named(NamedKey::F18), None, false)),
        "f19" => Ok((KeyCode::F19, Key::Named(NamedKey::F19), None, false)),
        "f20" => Ok((KeyCode::F20, Key::Named(NamedKey::F20), None, false)),
        "numlock" => Ok((KeyCode::NumLock, Key::Named(NamedKey::NumLock), None, false)),
        "numpadenter" | "kp_enter" => Ok((
            KeyCode::NumpadEnter,
            Key::Named(NamedKey::Enter),
            None,
            false,
        )),
        "numpad0" => Ok((
            KeyCode::Numpad0,
            Key::Character(SmolStr::new("0")),
            (!mods.super_key()).then(|| "0".to_string()),
            false,
        )),
        "numpad1" => Ok((
            KeyCode::Numpad1,
            Key::Character(SmolStr::new("1")),
            (!mods.super_key()).then(|| "1".to_string()),
            false,
        )),
        "numpad2" => Ok((
            KeyCode::Numpad2,
            Key::Character(SmolStr::new("2")),
            (!mods.super_key()).then(|| "2".to_string()),
            false,
        )),
        "numpad3" => Ok((
            KeyCode::Numpad3,
            Key::Character(SmolStr::new("3")),
            (!mods.super_key()).then(|| "3".to_string()),
            false,
        )),
        "numpad4" => Ok((
            KeyCode::Numpad4,
            Key::Character(SmolStr::new("4")),
            (!mods.super_key()).then(|| "4".to_string()),
            false,
        )),
        "numpad5" => Ok((
            KeyCode::Numpad5,
            Key::Character(SmolStr::new("5")),
            (!mods.super_key()).then(|| "5".to_string()),
            false,
        )),
        "numpad6" => Ok((
            KeyCode::Numpad6,
            Key::Character(SmolStr::new("6")),
            (!mods.super_key()).then(|| "6".to_string()),
            false,
        )),
        "numpad7" => Ok((
            KeyCode::Numpad7,
            Key::Character(SmolStr::new("7")),
            (!mods.super_key()).then(|| "7".to_string()),
            false,
        )),
        "numpad8" => Ok((
            KeyCode::Numpad8,
            Key::Character(SmolStr::new("8")),
            (!mods.super_key()).then(|| "8".to_string()),
            false,
        )),
        "numpad9" => Ok((
            KeyCode::Numpad9,
            Key::Character(SmolStr::new("9")),
            (!mods.super_key()).then(|| "9".to_string()),
            false,
        )),
        "numpadadd" => Ok((
            KeyCode::NumpadAdd,
            Key::Character(SmolStr::new("+")),
            (!mods.super_key()).then(|| "+".to_string()),
            false,
        )),
        "numpadsubtract" => Ok((
            KeyCode::NumpadSubtract,
            Key::Character(SmolStr::new("-")),
            (!mods.super_key()).then(|| "-".to_string()),
            false,
        )),
        "numpadmultiply" => Ok((
            KeyCode::NumpadMultiply,
            Key::Character(SmolStr::new("*")),
            (!mods.super_key()).then(|| "*".to_string()),
            false,
        )),
        "numpaddivide" => Ok((
            KeyCode::NumpadDivide,
            Key::Character(SmolStr::new("/")),
            (!mods.super_key()).then(|| "/".to_string()),
            false,
        )),
        "numpaddecimal" => Ok((
            KeyCode::NumpadDecimal,
            Key::Character(SmolStr::new(".")),
            (!mods.super_key()).then(|| ".".to_string()),
            false,
        )),
        "numpadequal" => Ok((
            KeyCode::NumpadEqual,
            Key::Character(SmolStr::new("=")),
            (!mods.super_key()).then(|| "=".to_string()),
            false,
        )),
        "shift" | "shiftleft" => Ok((KeyCode::ShiftLeft, Key::Named(NamedKey::Shift), None, false)),
        "shiftright" => Ok((
            KeyCode::ShiftRight,
            Key::Named(NamedKey::Shift),
            None,
            false,
        )),
        "ctrl" | "control" | "controlleft" => Ok((
            KeyCode::ControlLeft,
            Key::Named(NamedKey::Control),
            None,
            false,
        )),
        "controlright" => Ok((
            KeyCode::ControlRight,
            Key::Named(NamedKey::Control),
            None,
            false,
        )),
        "alt" | "opt" | "option" | "altleft" => {
            Ok((KeyCode::AltLeft, Key::Named(NamedKey::Alt), None, false))
        }
        "altright" => Ok((KeyCode::AltRight, Key::Named(NamedKey::Alt), None, false)),
        "cmd" | "command" | "meta" | "super" | "metaleft" | "superleft" => {
            Ok((KeyCode::SuperLeft, Key::Named(NamedKey::Super), None, false))
        }
        "metaright" | "superright" => Ok((
            KeyCode::SuperRight,
            Key::Named(NamedKey::Super),
            None,
            false,
        )),
        "capslock" => Ok((
            KeyCode::CapsLock,
            Key::Named(NamedKey::CapsLock),
            None,
            false,
        )),
        "contextmenu" | "menu" => Ok((
            KeyCode::ContextMenu,
            Key::Named(NamedKey::ContextMenu),
            None,
            false,
        )),
        "\\" | "backslash" => sym(KeyCode::Backslash, "\\", "|", false),
        "|" | "pipe" => sym(KeyCode::Backslash, "\\", "|", true),
        "/" | "slash" => sym(KeyCode::Slash, "/", "?", false),
        "?" | "question" => sym(KeyCode::Slash, "/", "?", true),
        "," | "comma" => sym(KeyCode::Comma, ",", "<", false),
        "<" => sym(KeyCode::Comma, ",", "<", true),
        "." | "period" => sym(KeyCode::Period, ".", ">", false),
        ">" => sym(KeyCode::Period, ".", ">", true),
        ";" | "semicolon" => sym(KeyCode::Semicolon, ";", ":", false),
        ":" | "colon" => sym(KeyCode::Semicolon, ";", ":", true),
        "'" | "quote" => sym(KeyCode::Quote, "'", "\"", false),
        "\"" => sym(KeyCode::Quote, "'", "\"", true),
        "[" | "bracketleft" => sym(KeyCode::BracketLeft, "[", "{", false),
        "{" => sym(KeyCode::BracketLeft, "[", "{", true),
        "]" | "bracketright" => sym(KeyCode::BracketRight, "]", "}", false),
        "}" => sym(KeyCode::BracketRight, "]", "}", true),
        "-" | "minus" => sym(KeyCode::Minus, "-", "_", false),
        "_" | "underscore" => sym(KeyCode::Minus, "-", "_", true),
        "=" | "equal" | "equals" => sym(KeyCode::Equal, "=", "+", false),
        "+" | "plus" => sym(KeyCode::Equal, "=", "+", true),
        "`" | "backquote" | "grave" => sym(KeyCode::Backquote, "`", "~", false),
        "~" | "tilde" => sym(KeyCode::Backquote, "`", "~", true),
        _ => Err(format!("unknown key '{tok}'")),
    }
}

/// Expand typed text (`app.type`) into one [`ScriptKey`] per character (`'\n'` -> `Enter`,
/// `'\t'` -> `Tab`, `' '` -> `Space`, printable ASCII/Unicode -> character press).
pub fn keys_for_typed_text(text: &str) -> Vec<ScriptKey> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' => continue,
            '\n' => out.push(ScriptKey {
                physical: PhysicalKey::Code(KeyCode::Enter),
                logical: Key::Named(NamedKey::Enter),
                text: None,
                mods: ModifiersState::empty(),
                phase: ScriptKeyPhase::Tap,
            }),
            '\t' => out.push(ScriptKey {
                physical: PhysicalKey::Code(KeyCode::Tab),
                logical: Key::Named(NamedKey::Tab),
                text: None,
                mods: ModifiersState::empty(),
                phase: ScriptKeyPhase::Tap,
            }),
            ' ' => out.push(ScriptKey {
                physical: PhysicalKey::Code(KeyCode::Space),
                logical: Key::Named(NamedKey::Space),
                text: Some(" ".to_string()),
                mods: ModifiersState::empty(),
                phase: ScriptKeyPhase::Tap,
            }),
            c if c.is_ascii_alphabetic() => {
                let is_upper = c.is_ascii_uppercase();
                let s = c.to_string();
                out.push(ScriptKey {
                    physical: PhysicalKey::Code(letter_keycode(c)),
                    logical: Key::Character(SmolStr::new(&s)),
                    text: Some(s),
                    mods: if is_upper {
                        ModifiersState::SHIFT
                    } else {
                        ModifiersState::empty()
                    },
                    phase: ScriptKeyPhase::Tap,
                });
            }
            c if c.is_ascii_digit() => {
                let s = c.to_string();
                out.push(ScriptKey {
                    physical: PhysicalKey::Code(digit_keycode(c)),
                    logical: Key::Character(SmolStr::new(&s)),
                    text: Some(s),
                    mods: ModifiersState::empty(),
                    phase: ScriptKeyPhase::Tap,
                });
            }
            c => {
                let s = c.to_string();
                if let Some((code, shifted)) = ascii_punct_keycode(c) {
                    out.push(ScriptKey {
                        physical: PhysicalKey::Code(code),
                        logical: Key::Character(SmolStr::new(&s)),
                        text: Some(s),
                        mods: if shifted {
                            ModifiersState::SHIFT
                        } else {
                            ModifiersState::empty()
                        },
                        phase: ScriptKeyPhase::Tap,
                    });
                } else {
                    out.push(ScriptKey {
                        physical: PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
                        logical: Key::Character(SmolStr::new(&s)),
                        text: Some(s),
                        mods: ModifiersState::empty(),
                        phase: ScriptKeyPhase::Tap,
                    });
                }
            }
        }
    }
    out
}

fn letter_keycode(ch: char) -> KeyCode {
    match ch.to_ascii_lowercase() {
        'a' => KeyCode::KeyA,
        'b' => KeyCode::KeyB,
        'c' => KeyCode::KeyC,
        'd' => KeyCode::KeyD,
        'e' => KeyCode::KeyE,
        'f' => KeyCode::KeyF,
        'g' => KeyCode::KeyG,
        'h' => KeyCode::KeyH,
        'i' => KeyCode::KeyI,
        'j' => KeyCode::KeyJ,
        'k' => KeyCode::KeyK,
        'l' => KeyCode::KeyL,
        'm' => KeyCode::KeyM,
        'n' => KeyCode::KeyN,
        'o' => KeyCode::KeyO,
        'p' => KeyCode::KeyP,
        'q' => KeyCode::KeyQ,
        'r' => KeyCode::KeyR,
        's' => KeyCode::KeyS,
        't' => KeyCode::KeyT,
        'u' => KeyCode::KeyU,
        'v' => KeyCode::KeyV,
        'w' => KeyCode::KeyW,
        'x' => KeyCode::KeyX,
        'y' => KeyCode::KeyY,
        'z' => KeyCode::KeyZ,
        _ => unreachable!("checked is_ascii_alphabetic"),
    }
}

fn digit_keycode(ch: char) -> KeyCode {
    match ch {
        '0' => KeyCode::Digit0,
        '1' => KeyCode::Digit1,
        '2' => KeyCode::Digit2,
        '3' => KeyCode::Digit3,
        '4' => KeyCode::Digit4,
        '5' => KeyCode::Digit5,
        '6' => KeyCode::Digit6,
        '7' => KeyCode::Digit7,
        '8' => KeyCode::Digit8,
        '9' => KeyCode::Digit9,
        _ => unreachable!("checked is_ascii_digit"),
    }
}

fn shifted_digit(ch: char) -> char {
    match ch {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        _ => ch,
    }
}

fn ascii_punct_keycode(ch: char) -> Option<(KeyCode, bool)> {
    Some(match ch {
        '`' => (KeyCode::Backquote, false),
        '~' => (KeyCode::Backquote, true),
        '!' => (KeyCode::Digit1, true),
        '@' => (KeyCode::Digit2, true),
        '#' => (KeyCode::Digit3, true),
        '$' => (KeyCode::Digit4, true),
        '%' => (KeyCode::Digit5, true),
        '^' => (KeyCode::Digit6, true),
        '&' => (KeyCode::Digit7, true),
        '*' => (KeyCode::Digit8, true),
        '(' => (KeyCode::Digit9, true),
        ')' => (KeyCode::Digit0, true),
        '-' => (KeyCode::Minus, false),
        '_' => (KeyCode::Minus, true),
        '=' => (KeyCode::Equal, false),
        '+' => (KeyCode::Equal, true),
        '[' => (KeyCode::BracketLeft, false),
        '{' => (KeyCode::BracketLeft, true),
        ']' => (KeyCode::BracketRight, false),
        '}' => (KeyCode::BracketRight, true),
        '\\' => (KeyCode::Backslash, false),
        '|' => (KeyCode::Backslash, true),
        ';' => (KeyCode::Semicolon, false),
        ':' => (KeyCode::Semicolon, true),
        '\'' => (KeyCode::Quote, false),
        '"' => (KeyCode::Quote, true),
        ',' => (KeyCode::Comma, false),
        '<' => (KeyCode::Comma, true),
        '.' => (KeyCode::Period, false),
        '>' => (KeyCode::Period, true),
        '/' => (KeyCode::Slash, false),
        '?' => (KeyCode::Slash, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wall::script::{parse_script_line, ScriptCommand};

    #[test]
    fn parses_key_chords_and_typed_strings_matching_winit_and_wall_conventions() {
        let cmd_d = parse_key_chord("cmd+d").unwrap();
        assert_eq!(cmd_d.physical, PhysicalKey::Code(KeyCode::KeyD));
        assert_eq!(cmd_d.logical, Key::Character(SmolStr::new("d")));
        assert_eq!(cmd_d.mods, ModifiersState::SUPER);

        let cmd_shift_d = parse_key_chord("cmd+shift+d").unwrap();
        assert_eq!(cmd_shift_d.physical, PhysicalKey::Code(KeyCode::KeyD));
        assert_eq!(cmd_shift_d.logical, Key::Character(SmolStr::new("D")));
        assert_eq!(
            cmd_shift_d.mods,
            ModifiersState::SUPER | ModifiersState::SHIFT
        );

        let cmd_bs = parse_key_chord("cmd+backslash").unwrap();
        assert_eq!(cmd_bs.physical, PhysicalKey::Code(KeyCode::Backslash));
        assert_eq!(cmd_bs.mods, ModifiersState::SUPER);

        let shift_tab = parse_key_chord("shift+Tab").unwrap();
        assert_eq!(shift_tab.physical, PhysicalKey::Code(KeyCode::Tab));
        assert_eq!(shift_tab.logical, Key::Named(NamedKey::Tab));
        assert_eq!(shift_tab.mods, ModifiersState::SHIFT);

        let enter = parse_key_chord("Enter").unwrap();
        assert_eq!(enter.physical, PhysicalKey::Code(KeyCode::Enter));
        assert_eq!(enter.text, None);

        let typed = match parse_script_line(r#"app.type "tput cols\n""#)
            .unwrap()
            .unwrap()
        {
            ScriptCommand::Type(s) => keys_for_typed_text(&s),
            other => panic!("expected Type, got {other:?}"),
        };
        assert_eq!(typed.len(), 10);
        assert_eq!(typed[4].physical, PhysicalKey::Code(KeyCode::Space));
        assert_eq!(typed[4].text.as_deref(), Some(" "));
        assert_eq!(typed[9].physical, PhysicalKey::Code(KeyCode::Enter));
        assert_eq!(typed[9].text, None);
    }
}
