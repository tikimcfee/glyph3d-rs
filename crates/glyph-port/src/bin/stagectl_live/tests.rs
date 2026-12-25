//! Shared test harness and parse / load / stream / transport tests for `stagectl live`.

mod commands;
mod patch;

use std::io::{self, Read};
use std::time::Duration;

use glyph_port::{ControlCommand, ControlResponse, LiveCommand};
use serde_json::{json, Value};

use crate::{EXIT_ERR, EXIT_OK};

use super::parse::{parse, EvalInput, LiveAction};
use super::transport::{run_with, Events};

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

/// A transport that records what it was sent and answers from a queue.
struct Fake {
    sent: Vec<LiveCommand>,
    replies: Vec<Result<Value, String>>,
}

impl Fake {
    fn new(replies: Vec<Result<Value, String>>) -> Self {
        Self {
            sent: Vec::new(),
            replies,
        }
    }

    fn send(&mut self, cmd: ControlCommand) -> Result<ControlResponse, String> {
        let ControlCommand::Live { command } = cmd else {
            return Err("not a live command".to_owned());
        };
        self.sent.push(command);
        assert!(!self.replies.is_empty(), "more sends than replies");
        self.replies
            .remove(0)
            .map(|result| ControlResponse::ok(1, result))
    }
}

/// A reader that hands out its input in the given pieces, one per `read`.
struct Pieces(Vec<Vec<u8>>);

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Ok(0);
        }
        let piece = self.0.remove(0);
        buf[..piece.len()].copy_from_slice(&piece);
        Ok(piece.len())
    }
}

/// An event stream that hands out a fixed list, then ends.
struct Queue(Vec<Value>);

impl Events for Queue {
    fn next(&mut self, _wait: Duration) -> Result<Option<Value>, String> {
        Ok(if self.0.is_empty() {
            None
        } else {
            Some(self.0.remove(0))
        })
    }
}

fn run_fake(
    fake: &mut Fake,
    input: &mut dyn Read,
    action: LiveAction,
    raw_json: bool,
) -> (u8, String, String) {
    run_fake_with_events(fake, Vec::new(), input, action, raw_json)
}

fn run_fake_with_events(
    fake: &mut Fake,
    events: Vec<Value>,
    input: &mut dyn Read,
    action: LiveAction,
    raw_json: bool,
) -> (u8, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut send = |cmd: ControlCommand| fake.send(cmd);
    let mut open = || Ok(Box::new(Queue(events.clone())) as Box<dyn Events>);
    let code = run_with(
        &mut send, &mut open, input, action, raw_json, &mut out, &mut err,
    );
    (
        code,
        String::from_utf8(out).expect("stdout utf8"),
        String::from_utf8(err).expect("stderr utf8"),
    )
}

#[test]
fn parse_reads_every_verb() {
    assert_eq!(
        parse(&args(&["load", "clock", "clock.rs", "--keep"])),
        Ok(LiveAction::Load {
            name: "clock".to_owned(),
            file: "clock.rs".to_owned(),
            keep: true,
        })
    );
    assert_eq!(
        parse(&args(&["load", "--keep", "clock"])),
        Ok(LiveAction::Load {
            name: "clock".to_owned(),
            file: "-".to_owned(),
            keep: true,
        })
    );
    assert_eq!(
        parse(&args(&["load", "clock", "-"])),
        Ok(LiveAction::Load {
            name: "clock".to_owned(),
            file: "-".to_owned(),
            keep: false,
        })
    );
    assert_eq!(
        parse(&args(&["stream", "clock"])),
        Ok(LiveAction::Stream {
            name: "clock".to_owned()
        })
    );
    for (verb, cmd) in [
        (
            "unload",
            LiveCommand::Unload {
                name: "a".to_owned(),
            },
        ),
        (
            "keep",
            LiveCommand::Keep {
                name: "a".to_owned(),
            },
        ),
        (
            "drop",
            LiveCommand::Drop {
                name: "a".to_owned(),
            },
        ),
    ] {
        assert_eq!(parse(&args(&[verb, "a"])), Ok(LiveAction::Send(cmd)));
    }
    assert_eq!(
        parse(&args(&["list"])),
        Ok(LiveAction::Send(LiveCommand::List))
    );
    assert_eq!(
        parse(&args(&[
            "patch",
            "crates/glyph-ui/src/theme.rs",
            "new.rs",
            "--keep"
        ])),
        Ok(LiveAction::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            file: "new.rs".to_owned(),
            keep: true,
        })
    );
    assert_eq!(
        parse(&args(&["patch", "crates/glyph-ui/src/theme.rs"])),
        Ok(LiveAction::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            file: "-".to_owned(),
            keep: false,
        })
    );
    assert_eq!(
        parse(&args(&["call", "arc", "widen", "--by", "2"])),
        Ok(LiveAction::Send(LiveCommand::Call {
            name: "arc".to_owned(),
            payload: "widen --by 2".to_owned(),
        }))
    );
    assert_eq!(
        parse(&args(&["call", "arc"])),
        Ok(LiveAction::Send(LiveCommand::Call {
            name: "arc".to_owned(),
            payload: String::new(),
        }))
    );
    assert_eq!(
        parse(&args(&["revert", "crates/glyph-ui/src/theme.rs"])),
        Ok(LiveAction::Send(LiveCommand::Revert {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
        }))
    );
    assert_eq!(
        parse(&args(&["enable", "arc_stage"])),
        Ok(LiveAction::Send(LiveCommand::Enable {
            name: "arc_stage".to_owned(),
            hook: None,
        }))
    );
    assert_eq!(
        parse(&args(&["enable", "arc_stage", "--hook", "arrange"])),
        Ok(LiveAction::Send(LiveCommand::Enable {
            name: "arc_stage".to_owned(),
            hook: Some("arrange".to_owned()),
        }))
    );
    assert_eq!(
        parse(&args(&["disable", "--hook=on_event", "os_procman"])),
        Ok(LiveAction::Send(LiveCommand::Disable {
            name: "os_procman".to_owned(),
            hook: Some("on_event".to_owned()),
        }))
    );
    assert_eq!(
        parse(&args(&["eval", "-"])),
        Ok(LiveAction::Eval {
            input: EvalInput::Stdin,
        })
    );
    assert_eq!(
        parse(&args(&["eval", "live::reply(h, \"ok\");"])),
        Ok(LiveAction::Eval {
            input: EvalInput::CodeOrFile("live::reply(h, \"ok\");".to_owned()),
        })
    );
    assert_eq!(
        parse(&args(&["eval", "--file", "snippet.rs"])),
        Ok(LiveAction::Eval {
            input: EvalInput::File("snippet.rs".to_owned()),
        })
    );
    assert_eq!(
        parse(&args(&["eval", "--file=-"])),
        Ok(LiveAction::Eval {
            input: EvalInput::Stdin,
        })
    );
    assert_eq!(
        parse(&args(&["send", "os_procman", "ping"])),
        Ok(LiveAction::Send(LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "ping".to_owned(),
            payload: String::new(),
        }))
    );
    assert_eq!(
        parse(&args(&[
            "send",
            "os_procman",
            "term.spawned",
            "id=t1",
            "ok"
        ])),
        Ok(LiveAction::Send(LiveCommand::Send {
            name: "os_procman".to_owned(),
            topic: "term.spawned".to_owned(),
            payload: "id=t1 ok".to_owned(),
        }))
    );
}

#[test]
fn parse_refuses_what_it_does_not_know() {
    for bad in [
        &[][..],
        &["load"][..],
        &["load", "Clock"][..],
        &["load", "a", "f.rs", "extra"][..],
        &["stream", "a", "f.rs"][..],
        &["stream", "a", "--keep"][..],
        &["unload"][..],
        &["keep", "../x"][..],
        &["list", "a"][..],
        &["frobnicate", "a"][..],
        &["load", "a", "--force"][..],
        &["patch"][..],
        &["patch", "a.rs", "f.rs", "extra"][..],
        &["revert"][..],
        &["revert", "a.rs", "--keep"][..],
        &["revert", "a.rs", "b.rs"][..],
        &["call"][..],
        &["call", "Arc", "x"][..],
        &["enable"][..],
        &["enable", "Arc"][..],
        &["enable", "arc", "--hook"][..],
        &["enable", "arc", "--hook", "bogus"][..],
        &["enable", "arc", "--hook", "hud", "--hook", "world"][..],
        &["enable", "arc", "extra"][..],
        &["disable"][..],
        &["disable", "arc", "--keep"][..],
        &["disable", "arc", "--hook="][..],
        &["eval"][..],
        &["eval", "   "][..],
        &["eval", "--bogus"][..],
        &["eval", "--file"][..],
        &["eval", "--file", "a.rs", "b.rs"][..],
        &["eval", "one", "two"][..],
        &["send"][..],
        &["send", "os_procman"][..],
        &["send", "BadName", "ping"][..],
        &["send", "os_procman", "--bogus"][..],
        &["send", "os_procman", "   "][..],
    ] {
        assert!(parse(&args(bad)).is_err(), "{bad:?} was accepted");
    }
}

#[test]
fn a_taken_load_prints_one_line_and_exits_zero() {
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": true, "name": "clock", "action": "loaded", "gen": 1,
        "hooks": ["hud"], "has_state": false, "compile_ms": 12.345, "error": null,
        "kept": true,
    }))]);
    let action = LiveAction::Load {
        name: "clock".to_owned(),
        file: "-".to_owned(),
        keep: true,
    };
    let mut input: &[u8] = b"pub fn hud() {}";
    let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_OK, "{err}");
    assert_eq!(out, "loaded clock (gen 1; hooks: hud), kept in 12.35 ms\n");
    assert_eq!(
        fake.sent,
        vec![LiveCommand::Load {
            name: "clock".to_owned(),
            source: "pub fn hud() {}".to_owned(),
            keep: true,
        }]
    );
}

#[test]
fn a_load_that_was_taken_but_not_kept_says_so_and_exits_one() {
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": true, "name": "clock", "action": "loaded", "gen": 1, "hooks": ["hud"],
        "compile_ms": 10.0, "error": null,
        "kept": false, "keep_error": "live directory: not private",
    }))]);
    let action = LiveAction::Load {
        name: "clock".to_owned(),
        file: "-".to_owned(),
        keep: true,
    };
    let mut input: &[u8] = b"pub fn hud() {}";
    let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "loaded clock (gen 1; hooks: hud) in 10.00 ms\nnot kept: live directory: not private\n"
    );
}

#[test]
fn a_refused_load_prints_the_compiler_text_and_exits_one() {
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": false, "name": "clock", "action": "refused", "gen": 2, "hooks": ["hud"],
        "error": "memory/clock.rs:1:9: E0308: mismatched types\nmemory/clock.rs:2:1: E0425: x",
    }))]);
    let action = LiveAction::Load {
        name: "clock".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let mut input: &[u8] = b"pub fn hud() { 1 + true }";
    let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "refused clock (gen 2 keeps running):\n\
         memory/clock.rs:1:9: E0308: mismatched types\nmemory/clock.rs:2:1: E0425: x\n"
    );
}

#[test]
fn json_mode_prints_the_whole_reply() {
    let mut fake = Fake::new(vec![Ok(json!({"name": "a", "unloaded": true}))]);
    let action = LiveAction::Send(LiveCommand::Unload {
        name: "a".to_owned(),
    });
    let mut input: &[u8] = b"";
    let (code, out, _) = run_fake(&mut fake, &mut input, action, true);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "{\"id\":1,\"ok\":true,\"result\":{\"name\":\"a\",\"unloaded\":true}}\n"
    );
}

#[test]
fn a_transport_error_goes_to_stderr() {
    let mut fake = Fake::new(vec![Err("this Stage is not live".to_owned())]);
    let action = LiveAction::Send(LiveCommand::Keep {
        name: "a".to_owned(),
    });
    let mut input: &[u8] = b"";
    let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(out, "");
    assert_eq!(err, "error: this Stage is not live\n");
}

#[test]
fn stream_sends_the_text_so_far_then_the_final_text() {
    let applied = |generation: u64| {
        Ok(json!({
            "ok": true, "name": "a", "status": "applied", "kept_items": 0, "gen": generation,
            "hooks": ["hud"], "elapsed_ms": 0.9, "error": null,
        }))
    };
    let mut fake = Fake::new(vec![applied(1), applied(2), applied(3)]);
    let mut input = Pieces(vec![
        b"pub fn a() {}\n".to_vec(),
        b"pub fn b() {}\n".to_vec(),
    ]);
    let action = LiveAction::Stream {
        name: "a".to_owned(),
    };
    let (code, out, err) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_OK, "{err}");
    let stream = |text: &str, done: bool| LiveCommand::Stream {
        name: "a".to_owned(),
        text: text.to_owned(),
        done,
    };
    assert_eq!(
        fake.sent,
        vec![
            stream("pub fn a() {}\n", false),
            stream("pub fn a() {}\npub fn b() {}\n", false),
            stream("pub fn a() {}\npub fn b() {}\n", true),
        ]
    );
    assert_eq!(
        out,
        "stream a part: applied (gen 1; hooks: hud) in 0.90 ms\n\
         stream a part: applied (gen 2; hooks: hud) in 0.90 ms\n\
         stream a final: applied (gen 3; hooks: hud) in 0.90 ms\n"
    );
}

#[test]
fn stream_never_sends_half_a_character() {
    let ok = || Ok(json!({"ok": true, "status": "incomplete", "gen": 0, "hooks": []}));
    let mut fake = Fake::new(vec![ok(), ok(), ok()]);
    // "é" is 0xC3 0xA9: the first read ends between its two bytes.
    let mut input = Pieces(vec![b"// caf\xC3".to_vec(), b"\xA9\n".to_vec()]);
    let action = LiveAction::Stream {
        name: "a".to_owned(),
    };
    let (code, _, err) = run_fake(&mut fake, &mut input, action, true);
    assert_eq!(code, EXIT_OK, "{err}");
    let texts: Vec<&str> = fake.sent.iter().filter_map(LiveCommand::text).collect();
    assert_eq!(texts, vec!["// caf", "// café\n", "// café\n"]);
}

#[test]
fn stream_refuses_bytes_that_are_not_utf8() {
    let mut fake = Fake::new(Vec::new());
    let mut input = Pieces(vec![b"ok \xFF\xFE".to_vec()]);
    let action = LiveAction::Stream {
        name: "a".to_owned(),
    };
    let (code, _, err) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert!(err.contains("not valid UTF-8"), "{err}");
    assert!(fake.sent.is_empty());
}

#[test]
fn the_final_verdict_decides_a_stream() {
    let mut fake = Fake::new(vec![
        Ok(json!({"ok": true, "status": "applied", "gen": 1, "hooks": ["hud"]})),
        Ok(json!({
            "ok": false, "status": "refused", "gen": 1, "hooks": ["hud"],
            "error": "memory/a.rs:2:1: E0425: cannot find value `y`",
        })),
    ]);
    let mut input = Pieces(vec![b"pub fn hud() {}\nfn z() { y }".to_vec()]);
    let action = LiveAction::Stream {
        name: "a".to_owned(),
    };
    let (code, out, _) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert!(
        out.ends_with(
            "stream a final: refused (gen 1; hooks: hud):\n\
             memory/a.rs:2:1: E0425: cannot find value `y`\n"
        ),
        "{out}"
    );
}

#[test]
fn list_shows_loaded_kept_and_faulted() {
    commands::list_shows_loaded_kept_and_faulted();
}

#[test]
fn enable_disable_eval_and_send_format_and_exit_codes() {
    commands::enable_disable_eval_and_send_format_and_exit_codes();
}

#[test]
fn keep_drop_and_unload_say_what_happened() {
    commands::keep_drop_and_unload_say_what_happened();
}

#[test]
fn a_call_prints_the_guests_reply_and_fails_when_the_guest_does() {
    commands::a_call_prints_the_guests_reply_and_fails_when_the_guest_does();
}

#[test]
fn printed_text_carries_no_terminal_control_bytes() {
    commands::printed_text_carries_no_terminal_control_bytes();
}

#[test]
fn an_oversized_source_is_refused_before_it_is_sent() {
    commands::an_oversized_source_is_refused_before_it_is_sent();
}

#[test]
fn a_patch_takes_only_when_stage_runs_the_new_text() {
    patch::a_patch_takes_only_when_stage_runs_the_new_text();
}

#[test]
fn a_patch_that_did_not_land_prints_the_compilers_reasons() {
    patch::a_patch_that_did_not_land_prints_the_compilers_reasons();
}

#[test]
fn the_wait_is_for_the_refusal_not_the_interim_record() {
    patch::the_wait_is_for_the_refusal_not_the_interim_record();
}

#[test]
fn a_kept_patch_succeeds_only_when_the_file_holds_it() {
    patch::a_kept_patch_succeeds_only_when_the_file_holds_it();
}

#[test]
fn a_text_relax_held_back_counts_once_its_verdict_says_it_landed() {
    patch::a_text_relax_held_back_counts_once_its_verdict_says_it_landed();
}

#[test]
fn a_verdict_written_before_the_text_was_sent_is_not_its_verdict() {
    patch::a_verdict_written_before_the_text_was_sent_is_not_its_verdict();
}

#[test]
fn a_saves_record_is_not_a_patchs_verdict() {
    patch::a_saves_record_is_not_a_patchs_verdict();
}

#[test]
fn a_text_equal_to_what_runs_counts_as_running() {
    patch::a_text_equal_to_what_runs_counts_as_running();
}

#[test]
fn a_patch_that_landed_does_not_wait_for_a_verdict() {
    patch::a_patch_that_landed_does_not_wait_for_a_verdict();
}

#[test]
fn a_revert_and_a_kept_patch_say_where_the_text_is() {
    patch::a_revert_and_a_kept_patch_say_where_the_text_is();
}
