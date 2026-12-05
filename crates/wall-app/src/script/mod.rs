//! Scripted window-level input verbs (`app.move`, `app.down`, `app.up`, `app.click`,
//! `app.dblclick`, `app.tplclick`, `app.drag`, `app.wheel`, `app.wheel_seq`, `app.pinch`,
//! `app.doubletap`, `app.drop`, `app.hover_file`, `app.cancel_file`, `app.key`, `app.type`,
//! `app.ime`, `app.focus`, `app.clipboard`, `app.primary`, and `app.where`) for driving a
//! live `--wall` window over `wallctl`.
//!
//! Coordinates are logical pixels from the window's top-left `(0, 0)`, matching
//! `App::cursor` and `Wall`'s viewport coordinate space.

use std::path::PathBuf;

use wall_core::router::CommandRouter;
use winit::event::{MouseButton, TouchPhase};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey, SmolStr};

mod chords;

pub use chords::{keys_for_typed_text, parse_key_chord};
pub use wall_render::locate::format_where;

/// Default interpolation step count for `app.drag` when omitted.
pub const DEFAULT_DRAG_STEPS: usize = 12;

/// Unit of a scripted scroll delta (`MouseScrollDelta::PixelDelta` vs `LineDelta`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScriptScrollUnit {
    /// Logical pixel delta (`MouseScrollDelta::PixelDelta` after `scale_factor` scaling).
    #[default]
    Pixel,
    /// Discrete mouse-wheel detents (`MouseScrollDelta::LineDelta`).
    Line,
}

/// One timed event in an `app.wheel_seq` stream (`[<phase>:]<dx>,<dy>[@<dt_ms>]`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScriptWheelStep {
    pub phase: TouchPhase,
    pub unit: ScriptScrollUnit,
    pub dx: f64,
    pub dy: f64,
    pub dt_ms: f64,
}

/// Amount supplied to `app.pinch`: multiplicative zoom factor or raw `PinchGesture` delta.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScriptPinchAmount {
    /// Multiplicative zoom factor (`> 0`), passed into `App::pinch` as `factor.ln()`.
    Factor(f64),
    /// Raw `WindowEvent::PinchGesture` `delta` (`NSEvent.magnification`), zoomed by `delta.exp()`.
    Delta(f64),
}

/// One parsed `app.*` scripted-input or inspection command.
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptCommand {
    /// `app.latency [reset]`: keypress-to-glyph timing (`crate::latency`); `reset` forgets it after reporting.
    Latency { reset: bool },
    /// `app.move <x> <y>`
    Move { x: f64, y: f64 },
    /// `app.down [left|right|middle] [mods]`
    Down {
        button: MouseButton,
        mods: Option<ModifiersState>,
    },
    /// `app.up [left|right|middle] [mods]`
    Up {
        button: MouseButton,
        mods: Option<ModifiersState>,
    },
    /// `app.click <x> <y> [left|right|middle] [mods]`
    Click {
        x: f64,
        y: f64,
        button: MouseButton,
        mods: ModifiersState,
    },
    /// `app.dblclick <x> <y>`
    DblClick { x: f64, y: f64 },
    /// `app.tplclick <x> <y>`
    TplClick { x: f64, y: f64 },
    /// `app.drag <x0> <y0> <x1> <y1> [steps] [left|right|middle] [mods]`
    Drag {
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        steps: usize,
        button: MouseButton,
        mods: ModifiersState,
    },
    /// `app.wheel [--line|--pixel] [--phase <phase>] [--dt <ms>] <x> <y> <dx> <dy> [mods]`
    /// (winit delta convention: `+dy` scrolls up / zooms in).
    Wheel {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        unit: ScriptScrollUnit,
        phase: TouchPhase,
        dt_ms: Option<f64>,
        mods: ModifiersState,
    },
    /// `app.wheel_seq <x> <y> [--mods <mods>] [--line] <step...>`
    WheelSeq {
        x: f64,
        y: f64,
        mods: ModifiersState,
        steps: Vec<ScriptWheelStep>,
    },
    /// `app.pinch [--delta] [--phase <phase>] <x> <y> <factor_or_delta>`
    Pinch {
        x: f64,
        y: f64,
        amount: ScriptPinchAmount,
        phase: TouchPhase,
    },
    /// `app.doubletap [x y]` (macOS two-finger smart-zoom `DoubleTapGesture`)
    DoubleTap { at: Option<(f64, f64)> },
    /// `app.drop [--at <x> <y>] <path...>`
    Drop {
        at: Option<(f64, f64)>,
        paths: Vec<PathBuf>,
    },
    /// `app.hover_file <path...>`
    HoverFile(Vec<PathBuf>),
    /// `app.cancel_file`
    CancelFile,
    /// `app.key [--down|--up|--repeat] [--key <logical>] [--text <typed>] <chord>`
    Key(ScriptKey),
    /// `app.type <text>`
    Type(String),
    /// `app.ime preedit <text> | commit <text> | disable`
    Ime(ScriptIme),
    /// `app.focus on|off`
    Focus(bool),
    /// `app.clipboard [clear | set <text>]`
    Clipboard(ScriptClipboard),
    /// `app.primary [clear | set <text>]` (Linux `PRIMARY` selection / memory-mode stand-in)
    Primary(ScriptClipboard),
    /// `app.where`
    Where,
}

/// Phase of a scripted keystroke (`app.key`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScriptKeyPhase {
    /// Press followed immediately by release (default).
    #[default]
    Tap,
    /// Press only (`--down`).
    Down,
    /// Release only (`--up`).
    Up,
    /// Repeated press (`--repeat`, `KeyEvent.repeat = true`).
    Repeat,
}

/// Physical key, logical key, typed text, modifiers, and phase for one synthesized keystroke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptKey {
    pub physical: PhysicalKey,
    pub logical: Key,
    pub text: Option<String>,
    pub mods: ModifiersState,
    pub phase: ScriptKeyPhase,
}

/// Scripted IME composition event (`app.ime`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptIme {
    Preedit(String),
    Commit(String),
    Disable,
}

/// Scripted clipboard inspection or memory-clipboard mutation (`app.clipboard`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptClipboard {
    Get,
    Clear,
    Set(String),
}

/// Modifier flag corresponding to a physical modifier key, if `physical` is one.
pub fn modifier_bit_of_physical(physical: PhysicalKey) -> Option<ModifiersState> {
    match physical {
        PhysicalKey::Code(KeyCode::ShiftLeft | KeyCode::ShiftRight) => Some(ModifiersState::SHIFT),
        PhysicalKey::Code(KeyCode::ControlLeft | KeyCode::ControlRight) => {
            Some(ModifiersState::CONTROL)
        }
        PhysicalKey::Code(KeyCode::AltLeft | KeyCode::AltRight) => Some(ModifiersState::ALT),
        PhysicalKey::Code(KeyCode::SuperLeft | KeyCode::SuperRight) => Some(ModifiersState::SUPER),
        _ => None,
    }
}

/// Check whether `line` targets one of the scripted `app.*` verbs handled by this module.
///
/// Returns `None` if `line` is not one of these verbs (e.g. `app.shot`, `app.text`, `app.quit`,
/// or any `wall.*` / `terminal.*` router verb).
pub fn parse_script_line(line: &str) -> Option<Result<ScriptCommand, String>> {
    let argv = match CommandRouter::<()>::parse_line(line) {
        Ok(argv) => argv,
        Err(err) => {
            let first = line
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('"');
            if first.starts_with("app.") {
                return Some(Err(err));
            }
            return None;
        }
    };
    let verb = argv.first()?.as_str();
    let args = &argv[1..];
    match verb {
        "app.move" => Some(parse_move(args)),
        "app.down" => Some(parse_down_or_up("app.down", args, true)),
        "app.up" => Some(parse_down_or_up("app.up", args, false)),
        "app.click" => Some(parse_click(args)),
        "app.dblclick" => Some(parse_dblclick(args)),
        "app.tplclick" => Some(parse_tplclick(args)),
        "app.drag" => Some(parse_drag(args)),
        "app.wheel" => Some(parse_wheel(args)),
        "app.wheel_seq" => Some(parse_wheel_seq(args)),
        "app.pinch" => Some(parse_pinch(args)),
        "app.doubletap" => Some(parse_doubletap(args)),
        "app.drop" => Some(parse_drop_verb(args)),
        "app.hover_file" => Some(parse_hover_file_verb(args)),
        "app.cancel_file" => {
            if !args.is_empty() {
                Some(Err("usage: app.cancel_file".to_string()))
            } else {
                Some(Ok(ScriptCommand::CancelFile))
            }
        }
        "app.key" => Some(parse_key_verb(args)),
        "app.type" => Some(parse_type_verb(args)),
        "app.ime" => Some(parse_ime_verb(args)),
        "app.focus" => Some(parse_focus_verb(args)),
        "app.clipboard" => Some(parse_clipboard_verb(
            "app.clipboard",
            args,
            ScriptCommand::Clipboard,
        )),
        "app.primary" => Some(parse_clipboard_verb(
            "app.primary",
            args,
            ScriptCommand::Primary,
        )),
        "app.latency" => match args {
            [] => Some(Ok(ScriptCommand::Latency { reset: false })),
            [a] if a == "reset" => Some(Ok(ScriptCommand::Latency { reset: true })),
            _ => Some(Err("usage: app.latency [reset]".to_string())),
        },
        "app.where" => {
            if !args.is_empty() {
                Some(Err("usage: app.where".to_string()))
            } else {
                Some(Ok(ScriptCommand::Where))
            }
        }
        _ => None,
    }
}

fn parse_f64_arg(args: &[String], idx: usize, name: &str, usage: &str) -> Result<f64, String> {
    let Some(raw) = args.get(idx) else {
        return Err(format!("usage: {usage}"));
    };
    let val: f64 = raw
        .parse()
        .map_err(|_| format!("{name} must be a number, not '{raw}'"))?;
    if !val.is_finite() {
        return Err(format!("{name} must be finite, not '{raw}'"));
    }
    Ok(val)
}

/// Parse a mouse button token (`left`, `right`, `middle`, `back`, `forward`).
pub fn parse_button(raw: &str) -> Result<MouseButton, String> {
    match raw.to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        "back" => Ok(MouseButton::Back),
        "forward" => Ok(MouseButton::Forward),
        _ => Err(format!("button is left|right|middle, not '{raw}'")),
    }
}

pub(crate) fn button_label(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::Back => "back",
        MouseButton::Forward => "forward",
        MouseButton::Other(_) => "other",
    }
}

/// Parse `+`-joined modifier names (`shift`, `ctrl`, `alt`/`opt`, `cmd`/`meta`/`super`, or `none`).
pub fn parse_mods(raw: &str) -> Result<ModifiersState, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(ModifiersState::empty());
    }
    let mut out = ModifiersState::empty();
    for part in trimmed.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "" => return Err(format!("empty modifier in '{raw}'")),
            "none" => {}
            "shift" => out |= ModifiersState::SHIFT,
            "ctrl" | "control" => out |= ModifiersState::CONTROL,
            "alt" | "opt" | "option" => out |= ModifiersState::ALT,
            "cmd" | "command" | "meta" | "super" => out |= ModifiersState::SUPER,
            other => {
                return Err(format!(
                    "unknown modifier '{other}' (expected shift, ctrl, alt, cmd)"
                ));
            }
        }
    }
    Ok(out)
}

fn parse_move(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.move <x> <y>";
    if args.len() != 2 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(args, 0, "x", USAGE)?;
    let y = parse_f64_arg(args, 1, "y", USAGE)?;
    Ok(ScriptCommand::Move { x, y })
}

fn parse_down_or_up(verb: &str, args: &[String], is_down: bool) -> Result<ScriptCommand, String> {
    if args.len() > 2 {
        return Err(format!("usage: {verb} [left|right|middle] [mods]"));
    }
    let (button, mods) = match args.len() {
        0 => (MouseButton::Left, None),
        1 => match parse_button(&args[0]) {
            Ok(b) => (b, None),
            Err(btn_err) => match parse_mods(&args[0]) {
                Ok(m) => (MouseButton::Left, Some(m)),
                Err(_) => return Err(btn_err),
            },
        },
        _ => (parse_button(&args[0])?, Some(parse_mods(&args[1])?)),
    };
    if is_down {
        Ok(ScriptCommand::Down { button, mods })
    } else {
        Ok(ScriptCommand::Up { button, mods })
    }
}

fn parse_click(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.click <x> <y> [left|right|middle] [mods]";
    if args.len() < 2 || args.len() > 4 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(args, 0, "x", USAGE)?;
    let y = parse_f64_arg(args, 1, "y", USAGE)?;
    let (button, mods) = match args.len() {
        2 => (MouseButton::Left, ModifiersState::empty()),
        3 => match parse_button(&args[2]) {
            Ok(b) => (b, ModifiersState::empty()),
            Err(btn_err) => match parse_mods(&args[2]) {
                Ok(m) => (MouseButton::Left, m),
                Err(_) => return Err(btn_err),
            },
        },
        _ => (parse_button(&args[2])?, parse_mods(&args[3])?),
    };
    Ok(ScriptCommand::Click { x, y, button, mods })
}

fn parse_dblclick(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.dblclick <x> <y>";
    if args.len() != 2 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(args, 0, "x", USAGE)?;
    let y = parse_f64_arg(args, 1, "y", USAGE)?;
    Ok(ScriptCommand::DblClick { x, y })
}

fn parse_tplclick(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.tplclick <x> <y>";
    if args.len() != 2 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(args, 0, "x", USAGE)?;
    let y = parse_f64_arg(args, 1, "y", USAGE)?;
    Ok(ScriptCommand::TplClick { x, y })
}

fn parse_doubletap(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.doubletap [x y]";
    match args.len() {
        0 => Ok(ScriptCommand::DoubleTap { at: None }),
        2 => {
            let x = parse_f64_arg(args, 0, "x", USAGE)?;
            let y = parse_f64_arg(args, 1, "y", USAGE)?;
            Ok(ScriptCommand::DoubleTap { at: Some((x, y)) })
        }
        _ => Err(format!("usage: {USAGE}")),
    }
}

pub fn parse_touch_phase(raw: &str) -> Result<TouchPhase, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "started" | "start" | "began" => Ok(TouchPhase::Started),
        "moved" | "move" | "changed" => Ok(TouchPhase::Moved),
        "ended" | "end" => Ok(TouchPhase::Ended),
        "cancelled" | "canceled" | "cancel" => Ok(TouchPhase::Cancelled),
        _ => Err(format!(
            "phase must be started|moved|ended|cancelled, not '{raw}'"
        )),
    }
}

fn parse_drag(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.drag <x0> <y0> <x1> <y1> [steps] [left|right|middle] [mods]";
    if args.len() < 4 || args.len() > 7 {
        return Err(format!("usage: {USAGE}"));
    }
    let x0 = parse_f64_arg(args, 0, "x0", USAGE)?;
    let y0 = parse_f64_arg(args, 1, "y0", USAGE)?;
    let x1 = parse_f64_arg(args, 2, "x1", USAGE)?;
    let y1 = parse_f64_arg(args, 3, "y1", USAGE)?;

    let mut steps: Option<usize> = None;
    let mut button: Option<MouseButton> = None;
    let mut mods: Option<ModifiersState> = None;

    for tok in &args[4..] {
        if steps.is_none() {
            if let Ok(n) = tok.parse::<isize>() {
                if n < 1 {
                    return Err(format!("steps must be >= 1, not '{tok}'"));
                }
                steps = Some(n as usize);
                continue;
            }
        }
        if button.is_none() {
            if let Ok(b) = parse_button(tok) {
                button = Some(b);
                continue;
            }
        }
        if mods.is_none() {
            if let Ok(m) = parse_mods(tok) {
                mods = Some(m);
                continue;
            }
        }
        return Err(format!("unexpected drag argument '{tok}' (usage: {USAGE})"));
    }

    Ok(ScriptCommand::Drag {
        x0,
        y0,
        x1,
        y1,
        steps: steps.unwrap_or(DEFAULT_DRAG_STEPS),
        button: button.unwrap_or(MouseButton::Left),
        mods: mods.unwrap_or_else(ModifiersState::empty),
    })
}

fn parse_wheel(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str =
        "app.wheel [--line|--pixel] [--phase <started|moved|ended|cancelled>] [--dt <ms>] <x> <y> <dx> <dy> [mods]";
    let mut unit = ScriptScrollUnit::Pixel;
    let mut phase = TouchPhase::Moved;
    let mut dt_ms: Option<f64> = None;
    let mut pos: Vec<String> = Vec::with_capacity(args.len());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--line" => unit = ScriptScrollUnit::Line,
            "--pixel" => unit = ScriptScrollUnit::Pixel,
            "--phase" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --phase (usage: {USAGE})"));
                };
                phase = parse_touch_phase(val)?;
            }
            "--dt" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --dt (usage: {USAGE})"));
                };
                let d: f64 = val
                    .parse()
                    .map_err(|_| format!("dt must be a number, not '{val}'"))?;
                if !d.is_finite() || d < 0.0 {
                    return Err(format!("dt must be finite and >= 0, not '{val}'"));
                }
                dt_ms = Some(d);
            }
            tok if tok.starts_with("--") => {
                return Err(format!("unknown flag '{tok}' (usage: {USAGE})"));
            }
            tok => pos.push(tok.to_string()),
        }
        i += 1;
    }

    if pos.len() < 4 || pos.len() > 5 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(&pos, 0, "x", USAGE)?;
    let y = parse_f64_arg(&pos, 1, "y", USAGE)?;
    let dx = parse_f64_arg(&pos, 2, "dx", USAGE)?;
    let dy = parse_f64_arg(&pos, 3, "dy", USAGE)?;
    let mods = match pos.get(4) {
        Some(raw) => parse_mods(raw)?,
        None => ModifiersState::empty(),
    };
    Ok(ScriptCommand::Wheel {
        x,
        y,
        dx,
        dy,
        unit,
        phase,
        dt_ms,
        mods,
    })
}

fn parse_wheel_step_token(
    raw: &str,
    default_unit: ScriptScrollUnit,
    usage: &str,
) -> Result<ScriptWheelStep, String> {
    let (body, dt_ms) = match raw.rsplit_once('@') {
        Some((b, dt_raw)) => {
            let d: f64 = dt_raw
                .parse()
                .map_err(|_| format!("step dt must be a number in '{raw}'"))?;
            if !d.is_finite() || d < 0.0 {
                return Err(format!("step dt must be finite and >= 0 in '{raw}'"));
            }
            (b, d)
        }
        None => (raw, 8.0),
    };

    let mut unit = default_unit;
    let mut phase = TouchPhase::Moved;
    let mut rest = body;
    while let Some((prefix, tail)) = rest.split_once(':') {
        match prefix.trim().to_ascii_lowercase().as_str() {
            "line" => unit = ScriptScrollUnit::Line,
            "pixel" | "px" => unit = ScriptScrollUnit::Pixel,
            other => phase = parse_touch_phase(other)?,
        }
        rest = tail;
    }

    let Some((dx_raw, dy_raw)) = rest.split_once(',') else {
        return Err(format!(
            "wheel_seq step '{raw}' must look like [phase:]dx,dy[@dt_ms] (usage: {usage})"
        ));
    };
    let dx: f64 = dx_raw
        .parse()
        .map_err(|_| format!("dx must be a number in step '{raw}'"))?;
    let dy: f64 = dy_raw
        .parse()
        .map_err(|_| format!("dy must be a number in step '{raw}'"))?;
    if !dx.is_finite() || !dy.is_finite() {
        return Err(format!("dx and dy must be finite in step '{raw}'"));
    }
    Ok(ScriptWheelStep {
        phase,
        unit,
        dx,
        dy,
        dt_ms,
    })
}

fn parse_wheel_seq(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str =
        "app.wheel_seq <x> <y> [--mods <mods>] [--line|--pixel] <[phase:]dx,dy[@dt_ms] ...>";
    if args.len() < 3 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(args, 0, "x", USAGE)?;
    let y = parse_f64_arg(args, 1, "y", USAGE)?;

    let mut mods = ModifiersState::empty();
    let mut default_unit = ScriptScrollUnit::Pixel;
    let mut steps = Vec::new();
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--mods" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --mods (usage: {USAGE})"));
                };
                mods = parse_mods(val)?;
            }
            "--line" => default_unit = ScriptScrollUnit::Line,
            "--pixel" => default_unit = ScriptScrollUnit::Pixel,
            tok if tok.starts_with("--") => {
                return Err(format!("unknown flag '{tok}' (usage: {USAGE})"));
            }
            tok => steps.push(parse_wheel_step_token(tok, default_unit, USAGE)?),
        }
        i += 1;
    }
    if steps.is_empty() {
        return Err(format!("usage: {USAGE}"));
    }
    Ok(ScriptCommand::WheelSeq { x, y, mods, steps })
}

fn parse_pinch(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str =
        "app.pinch [--delta] [--phase <started|moved|ended|cancelled>] <x> <y> <factor_or_delta>";
    let mut raw_delta = false;
    let mut phase = TouchPhase::Moved;
    let mut pos: Vec<String> = Vec::with_capacity(args.len());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--delta" => raw_delta = true,
            "--phase" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --phase (usage: {USAGE})"));
                };
                phase = parse_touch_phase(val)?;
            }
            tok if tok.starts_with("--") => {
                return Err(format!("unknown flag '{tok}' (usage: {USAGE})"));
            }
            tok => pos.push(tok.to_string()),
        }
        i += 1;
    }

    if pos.len() != 3 {
        return Err(format!("usage: {USAGE}"));
    }
    let x = parse_f64_arg(&pos, 0, "x", USAGE)?;
    let y = parse_f64_arg(&pos, 1, "y", USAGE)?;
    let amount = if raw_delta {
        let d = parse_f64_arg(&pos, 2, "delta", USAGE)?;
        ScriptPinchAmount::Delta(d)
    } else {
        let factor = parse_f64_arg(&pos, 2, "factor", USAGE)?;
        if factor <= 0.0 {
            return Err(format!("factor must be > 0, not '{factor}'"));
        }
        ScriptPinchAmount::Factor(factor)
    };
    Ok(ScriptCommand::Pinch {
        x,
        y,
        amount,
        phase,
    })
}

fn parse_key_verb(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str =
        "app.key [--down|--up|--repeat] [--key <logical>] [--text <typed>|--no-text] <chord>";
    if args.is_empty() {
        return Err(format!("usage: {USAGE}"));
    }
    let mut phase = ScriptKeyPhase::Tap;
    let mut phase_set = false;
    let mut key_override: Option<String> = None;
    let mut text_override: Option<Option<String>> = None;
    let mut chord_spec: Option<&str> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--down" => {
                if phase_set {
                    return Err("conflicting phase flags in app.key".to_string());
                }
                phase = ScriptKeyPhase::Down;
                phase_set = true;
            }
            "--up" => {
                if phase_set {
                    return Err("conflicting phase flags in app.key".to_string());
                }
                phase = ScriptKeyPhase::Up;
                phase_set = true;
            }
            "--repeat" => {
                if phase_set {
                    return Err("conflicting phase flags in app.key".to_string());
                }
                phase = ScriptKeyPhase::Repeat;
                phase_set = true;
            }
            "--key" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --key (usage: {USAGE})"));
                };
                key_override = Some(val.clone());
            }
            "--text" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("missing value after --text (usage: {USAGE})"));
                };
                text_override = Some((!val.is_empty()).then(|| val.clone()));
            }
            "--no-text" => {
                text_override = Some(None);
            }
            tok => {
                if chord_spec.is_some() {
                    return Err(format!("unexpected argument '{tok}' (usage: {USAGE})"));
                }
                chord_spec = Some(tok);
            }
        }
        i += 1;
    }

    let Some(spec) = chord_spec else {
        return Err(format!("usage: {USAGE}"));
    };
    let mut parsed = parse_key_chord(spec)?;
    parsed.phase = phase;
    if let Some(raw_key) = key_override {
        parsed.logical = parse_logical_key_override(&raw_key);
        if text_override.is_none() {
            parsed.text = match &parsed.logical {
                Key::Named(NamedKey::Space) => Some(" ".to_string()),
                Key::Character(s) if !s.is_empty() && !s.chars().any(char::is_control) => {
                    Some(s.to_string())
                }
                _ => None,
            };
        }
    }
    if let Some(explicit_text) = text_override {
        parsed.text = explicit_text;
    }
    Ok(ScriptCommand::Key(parsed))
}

fn parse_logical_key_override(raw: &str) -> Key {
    match raw {
        " " | "Space" => Key::Named(NamedKey::Space),
        "Dead" => Key::Dead(None),
        "Unidentified" => Key::Unidentified(winit::keyboard::NativeKey::Unidentified),
        "Enter" => Key::Named(NamedKey::Enter),
        "Tab" => Key::Named(NamedKey::Tab),
        "Escape" => Key::Named(NamedKey::Escape),
        "Backspace" => Key::Named(NamedKey::Backspace),
        "Delete" => Key::Named(NamedKey::Delete),
        "Insert" => Key::Named(NamedKey::Insert),
        "Home" => Key::Named(NamedKey::Home),
        "End" => Key::Named(NamedKey::End),
        "PageUp" => Key::Named(NamedKey::PageUp),
        "PageDown" => Key::Named(NamedKey::PageDown),
        "ArrowUp" => Key::Named(NamedKey::ArrowUp),
        "ArrowDown" => Key::Named(NamedKey::ArrowDown),
        "ArrowLeft" => Key::Named(NamedKey::ArrowLeft),
        "ArrowRight" => Key::Named(NamedKey::ArrowRight),
        "Clear" => Key::Named(NamedKey::Clear),
        "Shift" => Key::Named(NamedKey::Shift),
        "Control" => Key::Named(NamedKey::Control),
        "Alt" => Key::Named(NamedKey::Alt),
        "Meta" | "Super" => Key::Named(NamedKey::Super),
        "CapsLock" => Key::Named(NamedKey::CapsLock),
        "NumLock" => Key::Named(NamedKey::NumLock),
        other => Key::Character(SmolStr::new(other)),
    }
}

fn parse_type_verb(args: &[String]) -> Result<ScriptCommand, String> {
    if args.is_empty() {
        return Err("usage: app.type <text>".to_string());
    }
    Ok(ScriptCommand::Type(args.join(" ")))
}

fn parse_ime_verb(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.ime preedit [text] | commit <text> | disable";
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(format!("usage: {USAGE}"));
    };
    match sub {
        "preedit" => Ok(ScriptCommand::Ime(ScriptIme::Preedit(args[1..].join(" ")))),
        "commit" => {
            if args.len() < 2 {
                return Err(format!("usage: {USAGE}"));
            }
            Ok(ScriptCommand::Ime(ScriptIme::Commit(args[1..].join(" "))))
        }
        "disable" if args.len() == 1 => Ok(ScriptCommand::Ime(ScriptIme::Disable)),
        _ => Err(format!("usage: {USAGE}")),
    }
}

fn parse_focus_verb(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.focus on|off";
    if args.len() != 1 {
        return Err(format!("usage: {USAGE}"));
    }
    match args[0].to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Ok(ScriptCommand::Focus(true)),
        "off" | "false" | "0" => Ok(ScriptCommand::Focus(false)),
        _ => Err(format!("usage: {USAGE}")),
    }
}

fn parse_drop_verb(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.drop [--at <x> <y>] <path...>";
    let mut at: Option<(f64, f64)> = None;
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--at" => {
                let x = parse_f64_arg(args, i + 1, "x", USAGE)?;
                let y = parse_f64_arg(args, i + 2, "y", USAGE)?;
                at = Some((x, y));
                i += 3;
            }
            "--" => {
                for rest in &args[i + 1..] {
                    if !rest.is_empty() {
                        paths.push(PathBuf::from(rest));
                    }
                }
                break;
            }
            tok => {
                if !tok.is_empty() {
                    paths.push(PathBuf::from(tok));
                }
                i += 1;
            }
        }
    }
    if paths.is_empty() {
        return Err(format!("usage: {USAGE}"));
    }
    Ok(ScriptCommand::Drop { at, paths })
}

fn parse_hover_file_verb(args: &[String]) -> Result<ScriptCommand, String> {
    const USAGE: &str = "app.hover_file <path...>";
    let paths: Vec<PathBuf> = args
        .iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        return Err(format!("usage: {USAGE}"));
    }
    Ok(ScriptCommand::HoverFile(paths))
}

fn parse_clipboard_verb(
    verb: &str,
    args: &[String],
    wrap: fn(ScriptClipboard) -> ScriptCommand,
) -> Result<ScriptCommand, String> {
    let usage = format!("{verb} [clear | set <text>]");
    match args.first().map(String::as_str) {
        None => Ok(wrap(ScriptClipboard::Get)),
        Some("clear") if args.len() == 1 => Ok(wrap(ScriptClipboard::Clear)),
        Some("set") if args.len() >= 2 => Ok(wrap(ScriptClipboard::Set(args[1..].join(" ")))),
        _ => Err(format!("usage: {usage}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pointer_wheel_and_pinch_verbs_and_rejects_bad_inputs() {
        assert_eq!(parse_script_line("wall.spawn"), None);
        assert_eq!(parse_script_line("app.shot /tmp/a.png"), None);

        assert_eq!(
            parse_script_line("app.move 320.5 180").unwrap().unwrap(),
            ScriptCommand::Move { x: 320.5, y: 180.0 }
        );
        assert_eq!(
            parse_script_line("app.down").unwrap().unwrap(),
            ScriptCommand::Down {
                button: MouseButton::Left,
                mods: None,
            }
        );
        assert_eq!(
            parse_script_line("app.down right shift").unwrap().unwrap(),
            ScriptCommand::Down {
                button: MouseButton::Right,
                mods: Some(ModifiersState::SHIFT),
            }
        );
        assert_eq!(
            parse_script_line("app.up middle").unwrap().unwrap(),
            ScriptCommand::Up {
                button: MouseButton::Middle,
                mods: None,
            }
        );
        assert_eq!(
            parse_script_line("app.click 400 300 right")
                .unwrap()
                .unwrap(),
            ScriptCommand::Click {
                x: 400.0,
                y: 300.0,
                button: MouseButton::Right,
                mods: ModifiersState::empty(),
            }
        );
        assert_eq!(
            parse_script_line("app.dblclick 512 164").unwrap().unwrap(),
            ScriptCommand::DblClick { x: 512.0, y: 164.0 }
        );
        assert_eq!(
            parse_script_line("app.drag 10 20 300 400")
                .unwrap()
                .unwrap(),
            ScriptCommand::Drag {
                x0: 10.0,
                y0: 20.0,
                x1: 300.0,
                y1: 400.0,
                steps: DEFAULT_DRAG_STEPS,
                button: MouseButton::Left,
                mods: ModifiersState::empty(),
            }
        );
        assert_eq!(
            parse_script_line("app.drag 10 20 300 400 24 left shift+alt")
                .unwrap()
                .unwrap(),
            ScriptCommand::Drag {
                x0: 10.0,
                y0: 20.0,
                x1: 300.0,
                y1: 400.0,
                steps: 24,
                button: MouseButton::Left,
                mods: ModifiersState::SHIFT | ModifiersState::ALT,
            }
        );
        // Omitting optional steps/button while supplying mods still parses cleanly.
        assert_eq!(
            parse_script_line("app.drag 0 0 200 200 shift")
                .unwrap()
                .unwrap(),
            ScriptCommand::Drag {
                x0: 0.0,
                y0: 0.0,
                x1: 200.0,
                y1: 200.0,
                steps: DEFAULT_DRAG_STEPS,
                button: MouseButton::Left,
                mods: ModifiersState::SHIFT,
            }
        );
        assert_eq!(
            parse_script_line("app.wheel 800 500 -40 120 ctrl")
                .unwrap()
                .unwrap(),
            ScriptCommand::Wheel {
                x: 800.0,
                y: 500.0,
                dx: -40.0,
                dy: 120.0,
                unit: ScriptScrollUnit::Pixel,
                phase: TouchPhase::Moved,
                dt_ms: None,
                mods: ModifiersState::CONTROL,
            }
        );
        assert_eq!(
            parse_script_line("app.wheel --line --phase started --dt 12 400 300 0 -1")
                .unwrap()
                .unwrap(),
            ScriptCommand::Wheel {
                x: 400.0,
                y: 300.0,
                dx: 0.0,
                dy: -1.0,
                unit: ScriptScrollUnit::Line,
                phase: TouchPhase::Started,
                dt_ms: Some(12.0),
                mods: ModifiersState::empty(),
            }
        );
        assert_eq!(
            parse_script_line("app.wheel_seq 24 24 started:0,0@0 moved:-30,-20@8 ended:0,0@8")
                .unwrap()
                .unwrap(),
            ScriptCommand::WheelSeq {
                x: 24.0,
                y: 24.0,
                mods: ModifiersState::empty(),
                steps: vec![
                    ScriptWheelStep {
                        phase: TouchPhase::Started,
                        unit: ScriptScrollUnit::Pixel,
                        dx: 0.0,
                        dy: 0.0,
                        dt_ms: 0.0,
                    },
                    ScriptWheelStep {
                        phase: TouchPhase::Moved,
                        unit: ScriptScrollUnit::Pixel,
                        dx: -30.0,
                        dy: -20.0,
                        dt_ms: 8.0,
                    },
                    ScriptWheelStep {
                        phase: TouchPhase::Ended,
                        unit: ScriptScrollUnit::Pixel,
                        dx: 0.0,
                        dy: 0.0,
                        dt_ms: 8.0,
                    },
                ],
            }
        );
        assert_eq!(
            parse_script_line("app.pinch 640 420 1.25")
                .unwrap()
                .unwrap(),
            ScriptCommand::Pinch {
                x: 640.0,
                y: 420.0,
                amount: ScriptPinchAmount::Factor(1.25),
                phase: TouchPhase::Moved,
            }
        );
        assert_eq!(
            parse_script_line("app.pinch --delta --phase moved 640 420 -0.25")
                .unwrap()
                .unwrap(),
            ScriptCommand::Pinch {
                x: 640.0,
                y: 420.0,
                amount: ScriptPinchAmount::Delta(-0.25),
                phase: TouchPhase::Moved,
            }
        );
        assert_eq!(
            parse_script_line("app.tplclick 120 240").unwrap().unwrap(),
            ScriptCommand::TplClick { x: 120.0, y: 240.0 }
        );
        assert_eq!(
            parse_script_line("app.doubletap 500 350").unwrap().unwrap(),
            ScriptCommand::DoubleTap {
                at: Some((500.0, 350.0))
            }
        );
        assert_eq!(
            parse_script_line("app.doubletap").unwrap().unwrap(),
            ScriptCommand::DoubleTap { at: None }
        );
        assert_eq!(
            parse_script_line("app.where").unwrap().unwrap(),
            ScriptCommand::Where
        );
        assert_eq!(
            parse_script_line("app.latency reset").unwrap().unwrap(),
            ScriptCommand::Latency { reset: true }
        );
        assert!(parse_script_line("app.latency now").unwrap().is_err());

        assert!(parse_script_line("app.pinch 10 10 0").unwrap().is_err());
        assert!(parse_script_line("app.drag 0 0 10 10 0").unwrap().is_err());
        assert!(parse_script_line("app.down side").unwrap().is_err());
        assert!(parse_script_line("app.wheel 0 0 0 10 hyper")
            .unwrap()
            .is_err());
    }

    #[test]
    fn parses_extended_key_flags_ime_focus_clipboard_and_numpad_modifiers() {
        let opt_b = match parse_script_line("app.key --key ∫ --text ∫ alt+KeyB")
            .unwrap()
            .unwrap()
        {
            ScriptCommand::Key(k) => k,
            other => panic!("expected Key, got {other:?}"),
        };
        assert_eq!(opt_b.physical, PhysicalKey::Code(KeyCode::KeyB));
        assert_eq!(opt_b.logical, Key::Character(SmolStr::new("∫")));
        assert_eq!(opt_b.text.as_deref(), Some("∫"));
        assert_eq!(opt_b.mods, ModifiersState::ALT);
        assert_eq!(opt_b.phase, ScriptKeyPhase::Tap);

        let dead = match parse_script_line("app.key --key Dead --no-text alt+KeyE")
            .unwrap()
            .unwrap()
        {
            ScriptCommand::Key(k) => k,
            other => panic!("expected Key, got {other:?}"),
        };
        assert_eq!(dead.logical, Key::Dead(None));
        assert_eq!(dead.text, None);

        let down_cmd = match parse_script_line("app.key --down cmd").unwrap().unwrap() {
            ScriptCommand::Key(k) => k,
            other => panic!("expected Key, got {other:?}"),
        };
        assert_eq!(down_cmd.physical, PhysicalKey::Code(KeyCode::SuperLeft));
        assert_eq!(down_cmd.phase, ScriptKeyPhase::Down);

        let rep_kp = match parse_script_line("app.key --repeat NumpadEnter")
            .unwrap()
            .unwrap()
        {
            ScriptCommand::Key(k) => k,
            other => panic!("expected Key, got {other:?}"),
        };
        assert_eq!(rep_kp.physical, PhysicalKey::Code(KeyCode::NumpadEnter));
        assert_eq!(rep_kp.phase, ScriptKeyPhase::Repeat);

        assert_eq!(
            parse_script_line("app.ime preedit ´").unwrap().unwrap(),
            ScriptCommand::Ime(ScriptIme::Preedit("´".to_string()))
        );
        assert_eq!(
            parse_script_line("app.ime commit é").unwrap().unwrap(),
            ScriptCommand::Ime(ScriptIme::Commit("é".to_string()))
        );
        assert_eq!(
            parse_script_line("app.focus off").unwrap().unwrap(),
            ScriptCommand::Focus(false)
        );
        assert_eq!(
            parse_script_line("app.clipboard").unwrap().unwrap(),
            ScriptCommand::Clipboard(ScriptClipboard::Get)
        );
        assert_eq!(
            parse_script_line("app.clipboard clear").unwrap().unwrap(),
            ScriptCommand::Clipboard(ScriptClipboard::Clear)
        );
        assert_eq!(
            parse_script_line("app.clipboard set hello world")
                .unwrap()
                .unwrap(),
            ScriptCommand::Clipboard(ScriptClipboard::Set("hello world".to_string()))
        );
        assert_eq!(
            parse_script_line("app.primary set linux primary")
                .unwrap()
                .unwrap(),
            ScriptCommand::Primary(ScriptClipboard::Set("linux primary".to_string()))
        );
        assert_eq!(
            parse_script_line(r#"app.drop --at 420 310 /tmp/a.txt "/tmp/my file's.txt""#)
                .unwrap()
                .unwrap(),
            ScriptCommand::Drop {
                at: Some((420.0, 310.0)),
                paths: vec![
                    PathBuf::from("/tmp/a.txt"),
                    PathBuf::from("/tmp/my file's.txt"),
                ],
            }
        );
        assert_eq!(
            parse_script_line("app.hover_file /tmp/dragged.rs")
                .unwrap()
                .unwrap(),
            ScriptCommand::HoverFile(vec![PathBuf::from("/tmp/dragged.rs")])
        );
        assert_eq!(
            parse_script_line("app.cancel_file").unwrap().unwrap(),
            ScriptCommand::CancelFile
        );
    }
}
