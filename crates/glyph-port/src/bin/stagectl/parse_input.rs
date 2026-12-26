//! Subcommand parsers for `input` (synthetic pointer, wheel, key and text events) and
//! `elements` (the flat element table).

use glyph_port::{ControlCommand, InputButton, InputEvent, KeyAction, ScrollUnit};
use glyph_wm::OutputId;

use crate::args::{parse_f32_arg, parse_u64_arg, ArgCursor};
use crate::types::ParsedAction;

const INPUT_USAGE: &str = "usage: stagectl input <move <X Y | --id ID> | down|up [X Y | --id ID] [--button left|right|middle] | click [X Y | --id ID] [--button B] [--count N] | scroll <DX> <DY> [--at X Y | --id ID] [--pixels] | key <CHORD> [--press | --release] | text <STRING>> [--output ID]";

pub(crate) fn parse_elements_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let mut output_id: Option<OutputId> = None;
    let mut cursor = ArgCursor::new(args, literal_from);
    while cursor.peek().is_some() {
        if let Some(val) = cursor.take_value_flag("--output", "--output requires an output ID")? {
            output_id = Some(OutputId(parse_u64_arg("--output", val)?));
            continue;
        }
        if let Some((arg, _)) = cursor.next() {
            return Err(format!("unexpected argument '{arg}' for 'elements'"));
        }
    }
    Ok(ParsedAction::Command(ControlCommand::ListElements {
        output_id,
    }))
}

/// A token that is not a number and starts with `-` is an option, unless it came after `--`.
fn is_option(arg: &str, is_lit: bool) -> bool {
    !is_lit && arg.len() > 1 && arg.starts_with('-') && arg.parse::<f32>().is_err()
}

/// What the flags and positionals of one `input` form came to.
#[derive(Default)]
struct InputArgs {
    numbers: Vec<f32>,
    words: Vec<String>,
    id: Option<String>,
    at: Option<(f32, f32)>,
    button: Option<InputButton>,
    count: Option<u8>,
    pixels: bool,
    press: bool,
    release: bool,
    output_id: Option<OutputId>,
}

/// Which flags and how many positionals one `input` form takes.
#[derive(Clone, Copy)]
struct InputForm {
    name: &'static str,
    /// Positionals are numbers (`true`) or words (`false`).
    numeric: bool,
    id: bool,
    at: bool,
    button: bool,
    count: bool,
    pixels: bool,
    press_release: bool,
}

impl InputForm {
    const fn new(name: &'static str, numeric: bool) -> Self {
        Self {
            name,
            numeric,
            id: false,
            at: false,
            button: false,
            count: false,
            pixels: false,
            press_release: false,
        }
    }

    fn parse(self, args: &[String], literal_from: usize) -> Result<InputArgs, String> {
        let name = self.name;
        let mut out = InputArgs::default();
        let mut cursor = ArgCursor::new(args, literal_from);
        while cursor.peek().is_some() {
            if let Some(val) =
                cursor.take_value_flag("--output", "--output requires an output ID")?
            {
                out.output_id = Some(OutputId(parse_u64_arg("--output", val)?));
                continue;
            }
            if self.id {
                if let Some(val) =
                    cursor.take_non_empty_flag("--id", "--id requires an element id")?
                {
                    out.id = Some(val.to_owned());
                    continue;
                }
            }
            if self.at && cursor.take_flag("--at") {
                let mut xy = [0.0_f32; 2];
                for slot in &mut xy {
                    let (raw, _) = cursor
                        .next()
                        .ok_or_else(|| "--at requires X and Y".to_owned())?;
                    *slot = parse_f32_arg("--at", raw)?;
                }
                out.at = Some((xy[0], xy[1]));
                continue;
            }
            if self.button {
                if let Some(val) =
                    cursor.take_value_flag("--button", "--button requires left, right or middle")?
                {
                    out.button = Some(InputButton::parse(val)?);
                    continue;
                }
            }
            if self.count {
                if let Some(val) = cursor.take_value_flag("--count", "--count requires a number")? {
                    let n = val
                        .trim()
                        .parse::<u8>()
                        .ok()
                        .filter(|n| (1..=glyph_port::MAX_INPUT_CLICK_COUNT).contains(n))
                        .ok_or_else(|| {
                            format!(
                                "invalid --count '{val}' (expected 1 to {})",
                                glyph_port::MAX_INPUT_CLICK_COUNT
                            )
                        })?;
                    out.count = Some(n);
                    continue;
                }
            }
            if self.pixels && cursor.take_flag("--pixels") {
                out.pixels = true;
                continue;
            }
            if self.press_release && cursor.take_flag("--press") {
                out.press = true;
                continue;
            }
            if self.press_release && cursor.take_flag("--release") {
                out.release = true;
                continue;
            }
            let Some((arg, is_lit)) = cursor.next() else {
                break;
            };
            if is_option(arg, is_lit) {
                return Err(format!("unknown option '{arg}' for 'input {name}'"));
            }
            if self.numeric {
                out.numbers
                    .push(parse_f32_arg(&format!("input {name}"), arg)?);
            } else {
                out.words.push(arg.to_owned());
            }
        }
        Ok(out)
    }
}

/// The place a pointer form names: `X Y`, `--id ID`, or neither (`None, None, None`).
type Place = (Option<f32>, Option<f32>, Option<String>);

fn place_of(name: &str, numbers: &[f32], id: Option<String>) -> Result<Place, String> {
    match (numbers, id) {
        ([], id) => Ok((None, None, id)),
        ([x, y], None) => Ok((Some(*x), Some(*y), None)),
        ([_, _], Some(_)) => Err(format!("input {name}: give X Y or --id, not both")),
        _ => Err(format!("input {name}: a point is two numbers, X and Y")),
    }
}

pub(crate) fn parse_input_subcommand(
    args: &[String],
    literal_from: usize,
) -> Result<ParsedAction, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(INPUT_USAGE.to_owned());
    };
    if literal_from == 0 {
        return Err(INPUT_USAGE.to_owned());
    }
    let rest_literal_from = literal_from.saturating_sub(1);
    let (event, output_id) = match sub.as_str() {
        "move" => {
            let form = InputForm {
                id: true,
                ..InputForm::new("move", true)
            };
            let a = form.parse(rest, rest_literal_from)?;
            let (x, y, id) = place_of("move", &a.numbers, a.id)?;
            if x.is_none() && id.is_none() {
                return Err("usage: stagectl input move <X Y | --id ID> [--output ID]".to_owned());
            }
            (InputEvent::PointerMove { x, y, id }, a.output_id)
        }
        "down" | "up" => {
            let name = if sub == "down" { "down" } else { "up" };
            let form = InputForm {
                id: true,
                button: true,
                ..InputForm::new(name, true)
            };
            let a = form.parse(rest, rest_literal_from)?;
            let (x, y, id) = place_of(name, &a.numbers, a.id)?;
            let button = a.button.unwrap_or_default();
            let event = if sub == "down" {
                InputEvent::PointerDown { x, y, id, button }
            } else {
                InputEvent::PointerUp { x, y, id, button }
            };
            (event, a.output_id)
        }
        "click" => {
            let form = InputForm {
                id: true,
                button: true,
                count: true,
                ..InputForm::new("click", true)
            };
            let a = form.parse(rest, rest_literal_from)?;
            let (x, y, id) = place_of("click", &a.numbers, a.id)?;
            (
                InputEvent::Click {
                    x,
                    y,
                    id,
                    button: a.button.unwrap_or_default(),
                    count: a.count.unwrap_or(1),
                },
                a.output_id,
            )
        }
        "scroll" => {
            let form = InputForm {
                id: true,
                at: true,
                pixels: true,
                ..InputForm::new("scroll", true)
            };
            let a = form.parse(rest, rest_literal_from)?;
            let [dx, dy] = a.numbers[..] else {
                return Err(
                    "usage: stagectl input scroll <DX> <DY> [--at X Y | --id ID] [--pixels] [--output ID]"
                        .to_owned(),
                );
            };
            if a.at.is_some() && a.id.is_some() {
                return Err("input scroll: give --at or --id, not both".to_owned());
            }
            (
                InputEvent::Scroll {
                    x: a.at.map(|p| p.0),
                    y: a.at.map(|p| p.1),
                    id: a.id,
                    dx,
                    dy,
                    unit: if a.pixels {
                        ScrollUnit::Pixels
                    } else {
                        ScrollUnit::Lines
                    },
                },
                a.output_id,
            )
        }
        "key" => {
            let form = InputForm {
                press_release: true,
                ..InputForm::new("key", false)
            };
            let a = form.parse(rest, rest_literal_from)?;
            let [key] = &a.words[..] else {
                return Err(
                    "usage: stagectl input key <CHORD> [--press | --release] [--output ID]"
                        .to_owned(),
                );
            };
            if key.trim().is_empty() {
                return Err("input key <CHORD> must not be empty".to_owned());
            }
            let action = match (a.press, a.release) {
                (true, true) => {
                    return Err("input key: give --press or --release, not both".to_owned());
                }
                (true, false) => KeyAction::Press,
                (false, true) => KeyAction::Release,
                (false, false) => KeyAction::Tap,
            };
            (
                InputEvent::Key {
                    key: key.clone(),
                    mods: 0,
                    action,
                },
                a.output_id,
            )
        }
        "text" => {
            let a = InputForm::new("text", false).parse(rest, rest_literal_from)?;
            let text = a.words.join(" ");
            if text.is_empty() {
                return Err("usage: stagectl input text <STRING> [--output ID]".to_owned());
            }
            (InputEvent::Text { text }, a.output_id)
        }
        other => {
            return Err(format!(
                "unknown input subcommand '{other}' (expected move|down|up|click|scroll|key|text)"
            ));
        }
    };
    event.validate().map_err(|e| format!("input {e}"))?;
    Ok(ParsedAction::Command(ControlCommand::Input {
        event,
        output_id,
    }))
}
