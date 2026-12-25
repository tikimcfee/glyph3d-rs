//! Unit tests for `stagectl live patch`, `live revert`, and Relax tree-edit verdict settlement.

use std::time::Duration;

use glyph_port::LiveCommand;
use serde_json::{json, Value};

use crate::{EXIT_ERR, EXIT_OK};

use super::super::format::describe;
use super::super::parse::LiveAction;
use super::super::verdict::{await_tree_verdict, is_interim, is_of_a_fed_text, runs_the_text};
use super::{run_fake, run_fake_with_events, Fake, Queue};

pub(super) fn a_patch_takes_only_when_stage_runs_the_new_text() {
    let patch = || LiveAction::Patch {
        path: "crates/glyph-ui/src/theme.rs".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "applied", "path": "/src/crates/glyph-ui/src/theme.rs", "kept": false,
        "note": null,
    }))]);
    let mut input: &[u8] = b"pub fn accent() {}";
    let (code, out, err) = run_fake(&mut fake, &mut input, patch(), false);
    assert_eq!(code, EXIT_OK, "{err}");
    assert_eq!(
        out,
        "patched /src/crates/glyph-ui/src/theme.rs in memory: Stage runs the new text, the file is untouched\n"
    );
    assert_eq!(
        fake.sent,
        vec![LiveCommand::Patch {
            path: "crates/glyph-ui/src/theme.rs".to_owned(),
            text: "pub fn accent() {}".to_owned(),
            keep: false,
        }]
    );

    let mut fake = Fake::new(vec![Ok(json!({
        "status": "not_applied", "path": "/src/crates/glyph-ui/src/theme.rs", "kept": false,
        "note": null,
    }))]);
    let mut input: &[u8] = b"pub fn accent() { 1 + true }";
    let (code, out, _) = run_fake(&mut fake, &mut input, patch(), false);
    assert_eq!(code, EXIT_ERR, "a text that did not land is not a success");
    assert_eq!(
        out,
        "not applied: /src/crates/glyph-ui/src/theme.rs (Stage runs what it ran)\n\
         (no tree verdict arrived within 4 s; 'stagectl live list' shows it when it does)\n"
    );

    let mut fake = Fake::new(vec![Ok(json!({
        "status": "refused", "path": "../outside.rs", "kept": false,
        "note": "not a source file of the running Stage",
    }))]);
    let mut input: &[u8] = b"x";
    let (code, out, _) = run_fake(&mut fake, &mut input, patch(), false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "refused: ../outside.rs\nnot a source file of the running Stage\n"
    );
}

pub(super) fn a_patch_that_did_not_land_prints_the_compilers_reasons() {
    let reply = || {
        Ok(json!({
            "status": "not_applied", "path": "/src/crates/glyph-ui/src/theme.rs",
            "kept": false, "note": null,
        }))
    };
    let events = vec![
        // Not a tree verdict, and a tree verdict about another file: both are passed over.
        json!({"event": "live_changed", "name": "clock", "what": "loaded", "gen": 1}),
        json!({"event": "live_tree_edit", "files": ["/src/other.rs"], "reasons": ["no"]}),
        json!({
            "event": "live_tree_edit", "rung": "refuse", "applied": false,
            "files": ["/src/crates/glyph-ui/src/theme.rs"],
            "reasons": [
                "/src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types",
                "/src/crates/glyph-ui/src/theme.rs:9:1: E0425: cannot find value `y`",
            ],
        }),
    ];
    let action = || LiveAction::Patch {
        path: "crates/glyph-ui/src/theme.rs".to_owned(),
        file: "-".to_owned(),
        keep: true,
    };
    let mut fake = Fake::new(vec![reply()]);
    let mut input: &[u8] = b"pub fn accent() { 1 + true }";
    let (code, out, err) =
        run_fake_with_events(&mut fake, events.clone(), &mut input, action(), false);
    assert_eq!(code, EXIT_ERR, "{err}");
    assert_eq!(
        out,
        "not applied: /src/crates/glyph-ui/src/theme.rs (Stage runs what it ran)\n\
         /src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types\n\
         /src/crates/glyph-ui/src/theme.rs:9:1: E0425: cannot find value `y`\n"
    );

    // --json: the reply, then the verdict event, one line each.
    let mut fake = Fake::new(vec![reply()]);
    let mut input: &[u8] = b"pub fn accent() { 1 + true }";
    let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, action(), true);
    assert_eq!(code, EXIT_ERR);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].contains("\"status\":\"not_applied\""), "{out}");
    assert!(lines[1].contains("\"event\":\"live_tree_edit\""), "{out}");
    assert!(lines[1].contains("E0425"), "{out}");
}

pub(super) fn the_wait_is_for_the_refusal_not_the_interim_record() {
    let file = "/src/crates/glyph-ui/src/theme.rs";
    let interim = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": false, "files": [file],
        "reasons": ["incomplete: 1 item(s) kept at their running version"],
        "interim": true,
    });
    let refusal = json!({
        "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
        "reasons": ["/src/crates/glyph-ui/src/theme.rs:7:5: E0308: mismatched types"],
    });
    let mut both = Queue(vec![interim.clone(), refusal.clone()]);
    assert_eq!(
        await_tree_verdict(&mut both, file, 0, Duration::from_secs(1)),
        Ok(Some(refusal.clone()))
    );
    // Stage's flag decides, whatever the rung or the reasons say.
    let early = json!({
        "event": "live_tree_edit", "rung": "incomplete", "applied": false, "files": [file],
        "reasons": ["incomplete: no item applied"], "interim": true,
    });
    let mut stream = Queue(vec![early, refusal.clone()]);
    assert_eq!(
        await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
        Ok(Some(refusal.clone()))
    );
    assert!(!is_interim(&refusal));
    // A text that landed whole reads "incomplete: 0 item(s) kept": final, not interim.
    let landed = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
        "reasons": ["incomplete: 0 item(s) kept at their running version"],
        "interim": false,
    });
    assert!(!is_interim(&landed));
    let mut stream = Queue(vec![landed.clone(), refusal.clone()]);
    assert_eq!(
        await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
        Ok(Some(landed))
    );
    // When the refusal never comes, the interim record is still an answer.
    let mut only_interim = Queue(vec![interim.clone()]);
    assert_eq!(
        await_tree_verdict(&mut only_interim, file, 0, Duration::from_secs(1)),
        Ok(Some(interim))
    );
    let mut nothing = Queue(Vec::new());
    assert_eq!(
        await_tree_verdict(&mut nothing, file, 0, Duration::from_secs(1)),
        Ok(None)
    );
}

pub(super) fn a_kept_patch_succeeds_only_when_the_file_holds_it() {
    let keep = || LiveAction::Patch {
        path: "a.rs".to_owned(),
        file: "-".to_owned(),
        keep: true,
    };
    // Stage runs the text but the write failed: half of what was asked.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "applied", "path": "/src/a.rs", "kept": false,
        "note": "applied, but not written to the file: Permission denied",
    }))]);
    let mut input: &[u8] = b"pub fn a() {}";
    let (code, out, _) = run_fake(&mut fake, &mut input, keep(), false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "patched /src/a.rs in memory: Stage runs the new text, but it was NOT written to the file\n\
         applied, but not written to the file: Permission denied\n"
    );
    // Written and running.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "applied", "path": "/src/a.rs", "kept": true, "note": null,
    }))]);
    let mut input: &[u8] = b"pub fn a() {}";
    let (code, _, _) = run_fake(&mut fake, &mut input, keep(), false);
    assert_eq!(code, EXIT_OK);
    // Written, and Stage restarts into it.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "needs_restart", "path": "/src/a.rs", "kept": true, "note": null,
    }))]);
    let mut input: &[u8] = b"pub struct A { b: u8 }";
    let (code, out, _) = run_fake(&mut fake, &mut input, keep(), false);
    assert_eq!(code, EXIT_OK);
    assert!(
        out.starts_with("kept /src/a.rs: the text needs a fresh process"),
        "{out}"
    );
    // Not kept, a text that needs a restart is dropped.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "needs_restart", "path": "/src/a.rs", "kept": false, "note": null,
    }))]);
    let mut input: &[u8] = b"pub struct A { b: u8 }";
    let unkept = LiveAction::Patch {
        path: "a.rs".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let (code, out, _) = run_fake(&mut fake, &mut input, unkept, false);
    assert_eq!(code, EXIT_ERR);
    assert_eq!(
        out,
        "needs a restart: /src/a.rs (not kept, so it was dropped)\n"
    );
}

pub(super) fn a_text_relax_held_back_counts_once_its_verdict_says_it_landed() {
    let reply =
        || Ok(json!({"status": "pending", "path": "/src/a.rs", "kept": false, "note": null}));
    // As seen from a live Stage: the queued text's own record reads "incomplete: 0 item(s)
    // kept", applied, not interim.
    let events = vec![
        json!({
            "event": "live_tree_edit", "rung": "partial", "applied": false,
            "files": ["/src/a.rs"], "interim": true,
            "reasons": ["incomplete: 1 item(s) kept at their running version"],
        }),
        json!({
            "event": "live_tree_edit", "rung": "partial", "applied": true,
            "files": ["/src/a.rs"], "fns": 1, "interim": false,
            "reasons": ["incomplete: 0 item(s) kept at their running version"],
        }),
    ];
    let mut fake = Fake::new(vec![reply()]);
    let mut input: &[u8] = b"";
    let revert = LiveAction::Send(LiveCommand::Revert {
        path: "a.rs".to_owned(),
    });
    let (code, out, _) = run_fake_with_events(&mut fake, events.clone(), &mut input, revert, false);
    assert_eq!(code, EXIT_OK, "the verdict says the text runs");
    assert_eq!(
        out,
        "queued: /src/a.rs (Relax holds it behind another text for this file)\n\
         it landed a moment later: Relax had held it behind the feed before it\n"
    );
    assert_eq!(fake.sent.len(), 1, "without --keep nothing more is asked");

    // With --keep, Stage writes the queued text when its verdict lands: the file is asked
    // about afterwards, and it holds the text when it is not listed as in memory only.
    let keep = || LiveAction::Patch {
        path: "a.rs".to_owned(),
        file: "-".to_owned(),
        keep: true,
    };
    let list = |in_memory: Value| Ok(json!({"live": true, "tree": {"in_memory": in_memory}}));
    let mut fake = Fake::new(vec![reply(), list(json!([]))]);
    let mut input: &[u8] = b"pub fn a() {}";
    let (code, out, _) = run_fake_with_events(&mut fake, events.clone(), &mut input, keep(), false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(
        out,
        "queued: /src/a.rs (Relax holds it behind another text for this file)\n\
         it landed a moment later, and it is in the file\n"
    );
    assert_eq!(fake.sent.last(), Some(&LiveCommand::List));

    // Still in memory only: it runs, it was not written, and that is not what was asked.
    let mut fake = Fake::new(vec![reply(), list(json!(["/src/other.rs", "/src/a.rs"]))]);
    let mut input: &[u8] = b"pub fn a() {}";
    let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, keep(), false);
    assert_eq!(code, EXIT_ERR);
    assert!(
        out.ends_with("not kept: the file was not written; send it again with --keep\n"),
        "{out}"
    );

    // A queued text whose verdict is a refusal is a failure with the compiler's line.
    let mut fake = Fake::new(vec![reply()]);
    let mut input: &[u8] = b"";
    let refused = vec![json!({
        "event": "live_tree_edit", "rung": "refuse", "applied": false,
        "files": ["/src/a.rs"], "interim": false,
        "reasons": ["/src/a.rs:3:1: E0425: cannot find value `y`"],
    })];
    let revert = LiveAction::Send(LiveCommand::Revert {
        path: "a.rs".to_owned(),
    });
    let (code, out, _) = run_fake_with_events(&mut fake, refused, &mut input, revert, false);
    assert_eq!(code, EXIT_ERR);
    assert!(
        out.ends_with("/src/a.rs:3:1: E0425: cannot find value `y`\n"),
        "{out}"
    );
}

pub(super) fn a_verdict_written_before_the_text_was_sent_is_not_its_verdict() {
    // Seen on a live Stage: the applied verdict of the patch before arrived on the next
    // command's stream, and a text that did not compile was reported as landed.
    let file = "/src/a.rs";
    let earlier = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
        "reasons": ["incomplete: 0 item(s) kept at their running version"],
        "interim": false, "at_ms": 1_000,
    });
    let held = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": false, "files": [file],
        "reasons": ["incomplete: 1 item(s) kept at their running version"],
        "interim": true, "at_ms": 2_010,
    });
    let refusal = json!({
        "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
        "reasons": ["/src/a.rs:3:1: E0308: mismatched types"], "interim": false,
        "at_ms": 3_020,
    });
    let mut stream = Queue(vec![earlier.clone(), held, refusal.clone()]);
    assert_eq!(
        await_tree_verdict(&mut stream, file, 2_000, Duration::from_secs(1)),
        Ok(Some(refusal))
    );
    // Sent before that record was written, it is this text's own.
    let mut stream = Queue(vec![earlier.clone()]);
    assert_eq!(
        await_tree_verdict(&mut stream, file, 1_000, Duration::from_secs(1)),
        Ok(Some(earlier))
    );

    // End to end: the stale verdict carries a time long past, the reply says not applied.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "not_applied", "path": file, "kept": false, "note": null,
    }))]);
    let stale = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": true, "files": [file],
        "reasons": ["incomplete: 0 item(s) kept at their running version"],
        "interim": false, "at_ms": 1,
    });
    let mut input: &[u8] = b"pub fn a() { 1 + true }";
    let action = LiveAction::Patch {
        path: "a.rs".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let (code, out, _) = run_fake_with_events(&mut fake, vec![stale], &mut input, action, false);
    assert_eq!(
        code, EXIT_ERR,
        "a stale verdict must not turn a failure into a success"
    );
    assert!(out.contains("no tree verdict arrived"), "{out}");
}

pub(super) fn a_saves_record_is_not_a_patchs_verdict() {
    // Seen on a live Stage: after a kept patch Stage writes the file, Relax's watcher
    // reads it and logs that save as `unchanged`. The record is about the same file,
    // written after the next text was sent, and says nothing about that text.
    let file = "/src/a.rs";
    let save = json!({
        "event": "live_tree_edit", "rung": "unchanged", "applied": true, "files": [file],
        "reasons": [], "interim": false, "fns": 0,
    });
    let saved_edit = json!({
        "event": "live_tree_edit", "rung": "patch", "applied": true, "files": [file],
        "reasons": [], "interim": false, "fns": 2,
    });
    assert!(!is_of_a_fed_text(&save));
    assert!(!is_of_a_fed_text(&saved_edit));
    let refusal = json!({
        "event": "live_tree_edit", "rung": "refuse", "applied": false, "files": [file],
        "reasons": ["/src/a.rs:3:1: E0308: mismatched types"], "interim": false,
    });
    let mut stream = Queue(vec![save.clone(), saved_edit, refusal.clone()]);
    assert_eq!(
        await_tree_verdict(&mut stream, file, 0, Duration::from_secs(1)),
        Ok(Some(refusal))
    );

    // End to end: a text that does not compile, sent right after a kept patch.
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "not_applied", "path": file, "kept": false, "note": null,
    }))]);
    let mut input: &[u8] = b"pub fn a() { 1 + true }";
    let action = LiveAction::Patch {
        path: "a.rs".to_owned(),
        file: "-".to_owned(),
        keep: false,
    };
    let (code, out, _) = run_fake_with_events(&mut fake, vec![save], &mut input, action, false);
    assert_eq!(
        code, EXIT_ERR,
        "a save's record must not read as this text landing"
    );
    assert!(out.contains("no tree verdict arrived"), "{out}");
}

pub(super) fn a_text_equal_to_what_runs_counts_as_running() {
    // A revert when the file's text already runs: Relax installs nothing, and Stage's
    // verdict says the running code is the text all the same.
    let verdict = json!({
        "event": "live_tree_edit", "rung": "partial", "applied": true, "fns": 0,
        "files": ["/src/a.rs"], "interim": false,
        "reasons": ["incomplete: 0 item(s) kept at their running version"],
    });
    assert!(runs_the_text(&verdict));
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "pending", "path": "/src/a.rs", "kept": false, "note": null,
    }))]);
    let mut input: &[u8] = b"";
    let revert = LiveAction::Send(LiveCommand::Revert {
        path: "a.rs".to_owned(),
    });
    let (code, _, _) = run_fake_with_events(&mut fake, vec![verdict], &mut input, revert, false);
    assert_eq!(code, EXIT_OK);
    // Held back, or refused, it does not run.
    assert!(!runs_the_text(
        &json!({"rung": "partial", "interim": true, "applied": false})
    ));
    assert!(!runs_the_text(
        &json!({"rung": "refuse", "interim": false, "applied": false})
    ));
}

pub(super) fn a_patch_that_landed_does_not_wait_for_a_verdict() {
    // The stream holds a verdict about this very file: an applied patch must not read it.
    let events = vec![json!({
        "event": "live_tree_edit", "files": ["/src/a.rs"], "reasons": ["stale reason"],
    })];
    let mut fake = Fake::new(vec![Ok(json!({
        "status": "applied", "path": "/src/a.rs", "kept": false, "note": null,
    }))]);
    let mut input: &[u8] = b"";
    let action = LiveAction::Send(LiveCommand::Revert {
        path: "a.rs".to_owned(),
    });
    let (code, out, _) = run_fake_with_events(&mut fake, events, &mut input, action, false);
    assert_eq!(code, EXIT_OK);
    assert_eq!(out, "reverted /src/a.rs: Stage runs the file's own text\n");
}

pub(super) fn a_revert_and_a_kept_patch_say_where_the_text_is() {
    let revert = LiveCommand::Revert {
        path: "a.rs".to_owned(),
    };
    assert_eq!(
        describe(
            &revert,
            &json!({"status": "applied", "path": "/src/a.rs", "kept": false})
        ),
        "reverted /src/a.rs: Stage runs the file's own text"
    );
    let patch = LiveCommand::Patch {
        path: "a.rs".to_owned(),
        text: String::new(),
        keep: true,
    };
    assert_eq!(
        describe(
            &patch,
            &json!({"status": "applied", "path": "/src/a.rs", "kept": true})
        ),
        "patched /src/a.rs: Stage runs the new text, and it is in the file"
    );
    assert_eq!(
        describe(
            &patch,
            &json!({"status": "needs_restart", "path": "/src/a.rs"})
        ),
        "needs a restart: /src/a.rs (not kept, so it was dropped)"
    );
    assert_eq!(
        describe(
            &patch,
            &json!({"status": "needs_restart", "path": "/src/a.rs", "kept": true})
        ),
        "kept /src/a.rs: the text needs a fresh process, and Stage restarts into it"
    );
}
