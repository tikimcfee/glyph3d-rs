//! `input` and `elements` parsing and human-format tests.

use std::ffi::OsString;

use glyph_port::{
    ControlCommand, ControlResponse, InputButton, InputEvent, KeyAction, ScrollUnit, STAGECTL_VERBS,
};
use glyph_wm::OutputId;

use crate::args::parse_cli;
use crate::format::format_response_human;
use crate::tests_parse_core::{action_of, parse_ok, s};
use crate::types::{CliOutcome, ParsedAction};

fn input(items: &[&str]) -> (InputEvent, Option<OutputId>) {
    match action_of(items) {
        ParsedAction::Command(ControlCommand::Input { event, output_id }) => (event, output_id),
        other => panic!("{items:?} parsed to {other:?}"),
    }
}

fn event(items: &[&str]) -> InputEvent {
    let (event, output_id) = input(items);
    assert_eq!(output_id, None, "{items:?}");
    event
}

fn usage_err(items: &[&str]) -> String {
    parse_cli(s(items), Some(OsString::from("/tmp/stage.sock"))).expect_err("usage error")
}

#[test]
fn elements_takes_an_optional_output() {
    assert_eq!(
        action_of(&["elements"]),
        ParsedAction::Command(ControlCommand::ListElements { output_id: None })
    );
    assert_eq!(
        action_of(&["elements", "--output", "3"]),
        ParsedAction::Command(ControlCommand::ListElements {
            output_id: Some(OutputId(3))
        })
    );
    assert_eq!(
        parse_ok(&["elements", "--json"]),
        CliOutcome::Run {
            socket: "/tmp/stage.sock".into(),
            raw_json: true,
            action: ParsedAction::Command(ControlCommand::ListElements { output_id: None }),
        }
    );
    assert!(usage_err(&["elements", "dock"]).contains("unexpected argument 'dock'"));
    assert!(usage_err(&["elements", "--output", "x"]).contains("invalid --output"));
}

#[test]
fn pointer_forms_take_a_point_or_an_element_id() {
    assert_eq!(
        event(&["input", "move", "120", "48.5"]),
        InputEvent::move_to(120.0, 48.5)
    );
    assert_eq!(
        event(&["input", "move", "--id", "dock:toggle_settings"]),
        InputEvent::move_to_id("dock:toggle_settings")
    );
    assert_eq!(
        event(&["input", "move", "--id=dock:toggle_settings"]),
        InputEvent::move_to_id("dock:toggle_settings")
    );
    // A negative coordinate is a number, not an option.
    assert_eq!(
        event(&["input", "move", "-4", "-8"]),
        InputEvent::move_to(-4.0, -8.0)
    );
    assert_eq!(
        event(&["input", "click", "--id", "dock:spawn_agent"]),
        InputEvent::click_id("dock:spawn_agent")
    );
    assert_eq!(
        event(&["input", "click", "10", "20"]),
        InputEvent::click_at(10.0, 20.0)
    );
    // A click with no place clicks where the pointer is.
    assert_eq!(
        event(&["input", "click"]),
        InputEvent::Click {
            x: None,
            y: None,
            id: None,
            button: InputButton::Left,
            count: 1,
        }
    );
    assert_eq!(
        event(&["input", "click", "10", "20", "--button", "right", "--count", "2"]),
        InputEvent::Click {
            x: Some(10.0),
            y: Some(20.0),
            id: None,
            button: InputButton::Right,
            count: 2,
        }
    );
    assert_eq!(
        event(&["input", "down", "--button=middle", "--id", "titlebar:7"]),
        InputEvent::PointerDown {
            x: None,
            y: None,
            id: Some("titlebar:7".to_owned()),
            button: InputButton::Middle,
        }
    );
    assert_eq!(
        event(&["input", "up"]),
        InputEvent::PointerUp {
            x: None,
            y: None,
            id: None,
            button: InputButton::Left,
        }
    );
    assert_eq!(
        input(&["input", "click", "1", "2", "--output", "4"]),
        (InputEvent::click_at(1.0, 2.0), Some(OutputId(4)))
    );
}

#[test]
fn scroll_takes_a_delta_and_an_optional_place() {
    assert_eq!(
        event(&["input", "scroll", "0", "-3"]),
        InputEvent::Scroll {
            x: None,
            y: None,
            id: None,
            dx: 0.0,
            dy: -3.0,
            unit: ScrollUnit::Lines,
        }
    );
    assert_eq!(
        event(&["input", "scroll", "0", "-3", "--id", "palette:scroll_area"]),
        InputEvent::Scroll {
            x: None,
            y: None,
            id: Some("palette:scroll_area".to_owned()),
            dx: 0.0,
            dy: -3.0,
            unit: ScrollUnit::Lines,
        }
    );
    assert_eq!(
        event(&["input", "scroll", "--at", "300", "400", "0", "40", "--pixels"]),
        InputEvent::Scroll {
            x: Some(300.0),
            y: Some(400.0),
            id: None,
            dx: 0.0,
            dy: 40.0,
            unit: ScrollUnit::Pixels,
        }
    );
}

#[test]
fn key_takes_one_chord_and_text_takes_the_rest_of_the_line() {
    assert_eq!(event(&["input", "key", "Mod+K"]), InputEvent::key("Mod+K"));
    assert_eq!(
        event(&["input", "key", "Shift", "--press"]),
        InputEvent::Key {
            key: "Shift".to_owned(),
            mods: 0,
            action: KeyAction::Press,
        }
    );
    assert_eq!(
        event(&["input", "key", "--release", "Shift"]),
        InputEvent::Key {
            key: "Shift".to_owned(),
            mods: 0,
            action: KeyAction::Release,
        }
    );
    // `-` and `--` name keys: after `--` nothing is an option.
    assert_eq!(event(&["input", "key", "-"]), InputEvent::key("-"));
    assert_eq!(
        event(&["input", "key", "--", "Ctrl+-"]),
        InputEvent::key("Ctrl+-")
    );
    assert_eq!(
        event(&["input", "text", "spawn", "agent"]),
        InputEvent::text("spawn agent")
    );
    assert_eq!(
        event(&["input", "text", "--", "--json", "-h"]),
        InputEvent::text("--json -h")
    );
    assert_eq!(
        input(&["input", "text", "--output", "2", "hi"]),
        (InputEvent::text("hi"), Some(OutputId(2)))
    );
}

#[test]
fn input_usage_errors_say_what_is_wrong() {
    let cases: &[(&[&str], &str)] = &[
        (&["input"], "usage: stagectl input"),
        (&["input", "tap"], "unknown input subcommand 'tap'"),
        (&["input", "move"], "usage: stagectl input move"),
        (&["input", "move", "10"], "a point is two numbers"),
        (
            &["input", "move", "10", "20", "30"],
            "a point is two numbers",
        ),
        (
            &["input", "move", "x", "20"],
            "invalid input move value 'x'",
        ),
        (&["input", "move", "1", "2", "--id", "a"], "not both"),
        (&["input", "move", "--id"], "--id requires an element id"),
        (
            &["input", "move", "--id", " "],
            "--id requires an element id",
        ),
        (
            &["input", "move", "1", "2", "--button", "left"],
            "unknown option '--button'",
        ),
        (
            &["input", "click", "--button", "side"],
            "invalid button 'side'",
        ),
        (&["input", "click", "--count", "0"], "invalid --count '0'"),
        (&["input", "click", "--count", "4"], "invalid --count '4'"),
        (&["input", "click", "--fast"], "unknown option '--fast'"),
        (&["input", "scroll"], "usage: stagectl input scroll"),
        (&["input", "scroll", "1"], "usage: stagectl input scroll"),
        (
            &["input", "scroll", "0", "1", "--at", "5"],
            "--at requires X and Y",
        ),
        (
            &["input", "scroll", "0", "1", "--at", "5", "6", "--id", "a"],
            "give --at or --id, not both",
        ),
        (&["input", "key"], "usage: stagectl input key"),
        (&["input", "key", "A", "B"], "usage: stagectl input key"),
        (&["input", "key", "A", "--press", "--release"], "not both"),
        (&["input", "key", "A", "--hold"], "unknown option '--hold'"),
        (&["input", "text"], "usage: stagectl input text"),
        (&["input", "text", "--bogus"], "unknown option '--bogus'"),
        (&["input", "click", "--output", "one"], "invalid --output"),
    ];
    for (argv, want) in cases {
        let err = usage_err(argv);
        assert!(err.contains(want), "{argv:?}: {err}");
    }
}

#[test]
fn the_verb_table_lists_input_and_elements() {
    for verb in ["input", "elements"] {
        assert!(
            STAGECTL_VERBS.iter().any(|v| v.verb == verb),
            "{verb} missing from STAGECTL_VERBS"
        );
    }
    let input = STAGECTL_VERBS.iter().find(|v| v.verb == "input").unwrap();
    assert!(input.summary.contains(glyph_port::INPUT_INJECTION_FLAG));
    for form in ["move", "down|up", "click", "scroll", "key", "text"] {
        assert!(input.syntax.contains(form), "{form} missing from syntax");
    }
}

#[test]
fn replies_read_as_one_line_per_fact() {
    let click = ControlCommand::Input {
        event: InputEvent::click_id("dock:toggle_settings"),
        output_id: None,
    };
    let resp = ControlResponse::ok(
        1,
        serde_json::json!({
            "output": 1,
            "kind": "click",
            "delivered": ["cursor_moved", "mouse_down:left", "mouse_up:left"],
            "at": [150.0, 22.0],
            "hit": {
                "layer": "dock",
                "id": "dock:toggle_settings",
                "rect": [121.0, 8.0, 110.0, 28.0],
                "label": "Settings",
            },
        }),
    );
    assert_eq!(
        format_response_human(&click, &resp),
        "click: 3 event(s) to output 1 at 150,22 on dock dock:toggle_settings [121,8 110x28] \"Settings\""
    );
    let miss = ControlResponse::ok(
        1,
        serde_json::json!({
            "output": 1, "kind": "pointer_move", "delivered": ["cursor_moved"],
            "at": [5.0, 5.0], "hit": null,
        }),
    );
    assert_eq!(
        format_response_human(&click, &miss),
        "pointer_move: 1 event(s) to output 1 at 5,5 on nothing"
    );
    let key = ControlResponse::ok(
        1,
        serde_json::json!({ "output": 1, "kind": "key", "delivered": ["key_down:Escape", "key_up:Escape"] }),
    );
    assert_eq!(
        format_response_human(&click, &key),
        "key: 2 event(s) to output 1"
    );

    let list = ControlCommand::ListElements { output_id: None };
    let table = ControlResponse::ok(
        1,
        serde_json::json!({
            "outputs": [{ "id": 1 }],
            "elements": [
                { "output": 1, "layer": "palette", "id": "palette:query", "rect": [400.0, 96.0, 480.0, 40.0], "label": "Search" },
                { "output": 1, "layer": "titlebar", "id": "close:7", "rect": [900.0, 4.0, 20.0, 20.0] },
            ],
        }),
    );
    assert_eq!(
        format_response_human(&list, &table),
        "palette palette:query [400,96 480x40] \"Search\"\ntitlebar close:7 [900,4 20x20]"
    );
    let empty = ControlResponse::ok(1, serde_json::json!({ "outputs": [], "elements": [] }));
    assert_eq!(format_response_human(&list, &empty), "no elements");
}
