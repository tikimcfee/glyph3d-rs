//! Unit tests for `list`, `enable`/`disable`, `eval`, `send`, `keep`/`drop`/`unload`,
//! `call`, output sanitization, and source size bounds in `stagectl live`.

use glyph_port::{LiveCommand, MAX_LIVE_SOURCE_BYTES};
use serde_json::json;

use crate::{EXIT_ERR, EXIT_OK};

use super::super::format::describe;
use super::super::parse::{EvalInput, LiveAction};
use super::{run_fake, Fake};

pub(super) fn list_shows_loaded_kept_and_faulted() {
    let result = json!({
        "live": true,
        "dir": "/cfg/glyph3d/live",
        "owners": {"world": null, "arrange": "arc"},
        "modules": [
            {
                "name": "arc",
                "gen": 4,
                "enabled": true,
                "hooks": ["arrange", "hud"],
                "muted_hooks": ["hud"],
                "priority": 10,
                "world_owner": false,
                "arrange_owner": true,
                "has_state": true,
                "kept": true,
                "kept_current": true,
                "faulted": false,
                "hook_stats": {
                    "arrange": {"calls": 120, "last_fuel": 3100, "last_alloc_bytes": 0}
                }
            },
            {
                "name": "band",
                "gen": 2,
                "enabled": false,
                "hooks": ["hud"],
                "muted_hooks": [],
                "priority": 0,
                "world_owner": false,
                "arrange_owner": false,
                "has_state": false,
                "kept": true,
                "kept_current": false,
                "faulted": false,
                "hook_stats": {}
            },
            {
                "name": "clock",
                "gen": 1,
                "enabled": true,
                "hooks": ["hud"],
                "muted_hooks": [],
                "priority": 0,
                "world_owner": false,
                "arrange_owner": false,
                "has_state": false,
                "kept": false,
                "faulted": true,
                "last_error": "fuel exhausted\nmore",
                "hook_stats": {}
            },
        ],
        "kept_not_loaded": [{"name": "old", "error": "memory/old.rs:1:1: E0432\nmore"}],
        "tree": null,
    });
    let rendered = describe(&LiveCommand::List, &result);
    assert!(
        rendered.starts_with(
            "live: yes\nkept in: /cfg/glyph3d/live\nowners: world=none  arrange=arc\nloaded:\n"
        ),
        "{rendered}"
    );
    assert!(rendered.contains("NAME"), "{rendered}");
    assert!(rendered.contains("STATE"), "{rendered}");
    assert!(rendered.contains("PRI"), "{rendered}");
    assert!(rendered.contains("STATEFUL"), "{rendered}");
    assert!(rendered.contains("OWNER"), "{rendered}");
    assert!(rendered.contains("MUTED"), "{rendered}");
    assert!(rendered.contains("arc"), "{rendered}");
    assert!(rendered.contains("running"), "{rendered}");
    assert!(rendered.contains("arrange,hud"), "{rendered}");
    assert!(
        rendered.contains("stats: arrange(calls=120, fuel=3100, alloc=0B)"),
        "{rendered}"
    );
    assert!(rendered.contains("paused"), "{rendered}");
    assert!(rendered.contains("behind"), "{rendered}");
    assert!(rendered.contains("faulted"), "{rendered}");
    assert!(rendered.contains("FAULTED: fuel exhausted"), "{rendered}");
    assert!(
        rendered.contains("kept, not loaded:\n  old: memory/old.rs:1:1: E0432"),
        "{rendered}"
    );
    let not_live = json!({"live": false, "dir": "/cfg/glyph3d/live", "modules": []});
    assert_eq!(
        describe(&LiveCommand::List, &not_live),
        "live: no (this Stage is not a Relax live session)\n\
         kept in: /cfg/glyph3d/live\nloaded: none"
    );
}

pub(super) fn enable_disable_eval_and_send_format_and_exit_codes() {
    // enable / disable program & hook
    let mut fake = Fake::new(vec![
        Ok(json!({
            "ok": true, "name": "arc_stage", "action": "disabled", "hook": null,
            "gen": 2, "hooks": ["arrange", "hud"], "persisted": true,
        })),
        Ok(json!({
            "ok": true, "name": "arc_stage", "action": "hook_unmuted", "hook": "hud",
            "gen": 2, "hooks": ["arrange", "hud"], "persisted": false,
        })),
        Ok(json!({
            "ok": false, "name": "ghost", "action": "enabled",
            "error": "live program 'ghost' is not loaded",
        })),
    ]);
    let mut input: &[u8] = b"";
    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Send(LiveCommand::Disable {
            name: "arc_stage".to_owned(),
            hook: None,
        }),
        false,
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "disabled arc_stage (gen 2; hooks: arrange, hud), persisted\n"
    );

    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Send(LiveCommand::Enable {
            name: "arc_stage".to_owned(),
            hook: Some("hud".to_owned()),
        }),
        false,
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "unmuted hook hud on arc_stage (gen 2; hooks: arrange, hud)\n"
    );

    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Send(LiveCommand::Enable {
            name: "ghost".to_owned(),
            hook: None,
        }),
        false,
    );
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "enable ghost failed: live program 'ghost' is not loaded\n"
    );

    // eval (inline, stdin, and file on disk, plus compile failure)
    let mut fake = Fake::new(vec![
        Ok(json!({
            "ok": true, "reply": "42", "effects_count": 2, "applied_effects": 2,
            "ipc_delivered": 1, "fuel": 310, "alloc_bytes": 64,
            "compile_ms": 14.5, "run_ms": 0.12, "error": null,
        })),
        Ok(json!({
            "ok": false, "reply": null, "effects_count": 0, "applied_effects": 0,
            "ipc_delivered": 0, "fuel": 0, "alloc_bytes": 0,
            "compile_ms": 9.0, "run_ms": 0.0, "error": "<eval>.rs:1:1: E0425",
        })),
    ]);
    let mut stdin_buf: &[u8] = b"live::reply(h, \"42\");";
    let (code, out, _) = run_fake(
        &mut fake,
        &mut stdin_buf,
        LiveAction::Eval {
            input: EvalInput::Stdin,
        },
        false,
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "eval: 42 [2 effect(s) applied, 1 ipc; compile 14.50 ms, run 0.12 ms, 310 fuel]\n"
    );
    assert_eq!(
        fake.sent[0],
        LiveCommand::Eval {
            source: "live::reply(h, \"42\");".to_owned(),
        }
    );

    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Eval {
            input: EvalInput::CodeOrFile("missing_ident".to_owned()),
        },
        false,
    );
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "eval failed (compile 9.00 ms, run 0.00 ms):\n<eval>.rs:1:1: E0425\n"
    );

    // eval from an existing file on disk via CodeOrFile
    let tmp_file =
        std::env::temp_dir().join(format!("stagectl-live-eval-test-{}.rs", std::process::id()));
    std::fs::write(&tmp_file, "live::redraw(h);\n").expect("write tmp eval file");
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": true, "reply": null, "effects_count": 1, "applied_effects": 1,
        "ipc_delivered": 0, "fuel": 90, "alloc_bytes": 0,
        "compile_ms": 11.2, "run_ms": 0.05, "error": null,
    }))]);
    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Eval {
            input: EvalInput::CodeOrFile(tmp_file.display().to_string()),
        },
        false,
    );
    let _ = std::fs::remove_file(&tmp_file);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "eval ok [1 effect(s) applied; compile 11.20 ms, run 0.05 ms, 90 fuel]\n"
    );
    assert_eq!(
        fake.sent[0],
        LiveCommand::Eval {
            source: "live::redraw(h);\n".to_owned(),
        }
    );

    // send (ok + fail)
    let mut fake = Fake::new(vec![
        Ok(json!({
            "ok": true, "name": "os_procman", "topic": "ping", "reply": "pong",
            "effects": 2, "applied_effects": 2, "ipc_delivered": 1, "passes": 2,
        })),
        Ok(json!({
            "ok": false, "name": "os_procman", "topic": "ping",
            "error": "live program 'os_procman' is disabled",
        })),
    ]);
    let send_cmd = LiveCommand::Send {
        name: "os_procman".to_owned(),
        topic: "ping".to_owned(),
        payload: "hello".to_owned(),
    };
    let (code, out, _) = run_fake(
        &mut fake,
        &mut input,
        LiveAction::Send(send_cmd.clone()),
        false,
    );
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "os_procman (ping): pong [2 effect(s) applied, 1 ipc]\n"
    );
    let (code, out, _) = run_fake(&mut fake, &mut input, LiveAction::Send(send_cmd), false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "send os_procman (ping) failed:\nlive program 'os_procman' is disabled\n"
    );
}

pub(super) fn keep_drop_and_unload_say_what_happened() {
    let keep = LiveCommand::Keep {
        name: "a".to_owned(),
    };
    assert_eq!(
        describe(
            &keep,
            &json!({"name": "a", "kept": true, "path": "/d/a.rs"})
        ),
        "kept a at /d/a.rs"
    );
    let drop = LiveCommand::Drop {
        name: "a".to_owned(),
    };
    assert_eq!(
        describe(&drop, &json!({"removed": true, "loaded": true})),
        "dropped a (it keeps running until unload or restart)"
    );
    assert_eq!(
        describe(&drop, &json!({"removed": false, "loaded": false})),
        "a was not kept"
    );
    let unload = LiveCommand::Unload {
        name: "a".to_owned(),
    };
    assert_eq!(
        describe(&unload, &json!({"unloaded": false})),
        "a was not loaded"
    );
}

pub(super) fn a_call_prints_the_guests_reply_and_fails_when_the_guest_does() {
    let call = LiveCommand::Call {
        name: "arc".to_owned(),
        payload: "widen".to_owned(),
    };
    assert_eq!(
        describe(
            &call,
            &json!({"ok": true, "name": "arc", "reply": "arc=0.40", "effects": 2})
        ),
        "arc: arc=0.40 [2 effect(s) applied]"
    );
    assert_eq!(
        describe(
            &call,
            &json!({"ok": true, "name": "arc", "reply": null, "effects": 0})
        ),
        "called arc"
    );
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": false, "name": "arc", "error": "module 'arc' has no on_event hook",
    }))]);
    let mut input: &[u8] = b"";
    let (code, out, _) = run_fake(&mut fake, &mut input, LiveAction::Send(call), false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "call to arc failed:\nmodule 'arc' has no on_event hook\n"
    );
}

pub(super) fn printed_text_carries_no_terminal_control_bytes() {
    let mut fake = Fake::new(vec![Ok(json!({
        "ok": false, "action": "refused", "gen": 0,
        "error": "memory/a.rs:1:1: unknown token \u{1b}[2J\n\tnote",
    }))]);
    let action = LiveAction::Load {
        name: "a".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let mut input: &[u8] = b"x";
    let (_, out, _) = run_fake(&mut fake, &mut input, action, false);
    assert!(!out.contains('\u{1b}'), "{out:?}");
    assert!(out.contains("?[2J\n\tnote"), "{out:?}");
    assert!(out.starts_with("refused a (nothing is loaded under that name):\n"));
}

pub(super) fn an_oversized_source_is_refused_before_it_is_sent() {
    let mut fake = Fake::new(Vec::new());
    let big = vec![b'x'; MAX_LIVE_SOURCE_BYTES + 1];
    let mut input: &[u8] = &big;
    let action = LiveAction::Load {
        name: "a".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let (code, _, err) = run_fake(&mut fake, &mut input, action, false);
    assert_eq!(code, EXIT_ERR);
    assert!(err.contains("limit"), "{err}");
    assert!(fake.sent.is_empty());
}
