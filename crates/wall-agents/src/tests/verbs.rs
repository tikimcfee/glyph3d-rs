//! Fleet verbs and actions: the CLI each runs, validation, wallctl, and mutations.

use super::*;
use crate::exec::child_exited_without_reaping;
use crate::exec::other_live_in_process_group;
use crate::exec::terminate_and_reap_mutation_child;
use crate::exec::trim_trailing_incomplete_utf8;
use crate::exec::MutationCaptureFile;
use crate::exec::MAX_PRUNE_PREVIEW_BYTES;
use crate::worker::ControlReplyGuard;
use agent_feed::AgentCli;
use agent_feed::Slice;
use std::process::Command as Process;
use std::process::Stdio;
use wall_core::router::CommandReply;

/// The menu's management rows run `agent <action> <target>` off the window
/// thread and say what `agent` answered as a notice; a verb `agent` would
/// not take is refused before anything runs.
#[test]
fn managing_an_agent_runs_agent_and_says_what_it_answered() {
    let scratch = Scratch::new("manage");
    let calls_file = scratch.0.join("calls.log");
    let stub = scratch.0.join("agent");
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
             case \"$1\" in cleanup) echo \"removed $2\" ;; revive) echo \"no handoff\" >&2; exit 1 ;; esac\n\
             exit 0\n",
            calls_file.display()
        ),
    );
    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    let view: View = serde_json::from_value(serde_json::json!({
        "at": "2026-12-05T09:00:00Z",
        "host": "laptop-2",
        "hosts": [{
            "host": "laptop-2",
            "local": true,
            "reachable": true,
            "agents": [
                {
                    "name": "lead",
                    "backend": "claude",
                    "live": true,
                    "status": "idle",
                    "session": "lead"
                },
                {
                    "name": "old-helper",
                    "backend": "claude",
                    "live": true,
                    "status": "ended",
                    "session_id": "sess-old"
                }
            ]
        }]
    }))
    .unwrap();
    seed_test_view(&agents, view, true, false, &[Slice::Agents]);

    for bad in [
        "wall.agent.manage",
        "wall.agent.manage cleanup lead@laptop-2",
        "wall.agent.cleanup --all",
        "wall.agent.revive",
    ] {
        assert!(agents.run_verb(&mut wall, bad).is_err(), "{bad}");
    }
    // `cleanup` and `revive` are local-only and pass the bare agent name (not `name@host`).
    let asked = agents.run_verb(&mut wall, "wall.agent.cleanup lead@laptop-2");
    assert!(!asked.is_err(), "{asked:?}");
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.notice() == Some("agent cleanup lead@laptop-2: removed lead")
        }),
        "notice: {:?}",
        wall.notice()
    );
    let _ = agents.run_verb(&mut wall, "wall agent revive old-helper");
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.notice().is_some_and(|n| {
                n.starts_with("agent revive old-helper failed:") && n.contains("no handoff")
            })
        }),
        "notice: {:?}",
        wall.notice()
    );
    let calls = fs::read_to_string(&calls_file).unwrap_or_default();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["cleanup lead", "revive old-helper"]
    );
    agents.shutdown();
}

/// Every first-class fleet/agent/task/decision/friction verb runs the expected `agent` CLI
/// arguments validated against the live `Model` view, `wall.decision.answer` stages the exact
/// `agent decide answer` command through `agent stage -- ...` (never directly), and retired
/// `wall.agent.manage` is refused (zero aliases).
#[test]
fn first_class_fleet_verbs_invoke_expected_cli_and_refuse_retired_alias() {
    let scratch = Scratch::new("fleet-verbs");
    let calls_file = scratch.0.join("calls.log");
    let stub = scratch.0.join("agent");
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             first=1\n\
             for a in \"$@\"; do\n\
               if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
             done\n\
             printf '\\n' >> '{log}'\n\
             echo \"ok: $*\"\n",
            log = calls_file.display()
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);

    // Retired alias and malformed forms must fail without invoking the CLI.
    for bad in [
        "wall.agent.manage approve coder@laptop-2",
        "wall.agent.approve",
        "wall.agent.deny --all",
        "wall.task.claim",
        "wall.task.update monolith1-t8",
        "wall.decision.answer monolith1-d17",
        "wall.decision.answer monolith1-d17 --option A missing-double-dash",
        "wall.friction.resolve 14",
        "wall.friction.resolve 0 zero-id",
        "wall.friction.resolve -5 negative-id",
        "wall.fleet.prune 0",
        "wall.fleet.untrack",
        "wall.fleet.track",
    ] {
        assert!(
            agents.run_verb(&mut wall, bad).is_err(),
            "should fail: {bad}"
        );
    }

    let cases: &[(&str, &str)] = &[
        (
            "wall.agent.approve coder@laptop-2 --expect Bash",
            "approve\tcoder\t--expect\tBash",
        ),
        (
            "wall.agent.deny remote-coder@monolith1 --expect Edit",
            "deny\tremote-coder@monolith1\t--expect\tEdit",
        ),
        (
            "wall.agent.resume remote-old@monolith1",
            "resume\tremote-old@monolith1",
        ),
        ("wall.agent.revive old-coder@laptop-2", "revive\told-coder"),
        ("wall.agent.cleanup coder@laptop-2", "cleanup\tcoder"),
        (
            "wall.task.claim monolith1-t-open",
            "task\tclaim\t--\tmonolith1-t-open",
        ),
        (
            "wall.task.update monolith1-t8 --state review --note \"ready\"",
            "task\tupdate\t--state=review\t--note=ready\t--\tmonolith1-t8",
        ),
        (
            "wall.task.done monolith1-t8 --note \"landed\"",
            "task\tdone\t--note=landed\t--\tmonolith1-t8",
        ),
        (
            "wall.decision.answer monolith1-d17 --option A -- Option A stands",
            "stage\t--\tagent decide answer --option=A -- monolith1-d17 'Option A stands'",
        ),
        (
            "wall.friction.resolve 14 \"-leading dash note\"",
            "friction\tresolve\t14\t--note=-leading dash note",
        ),
        ("wall.fleet.backup", "manage\tbackup"),
        ("wall.fleet.prune 14", "manage\tprune\t--older-than\t14d"),
        (
            "wall.fleet.untrack agy:sess-stopped",
            "manage\tuntrack\tagy:sess-stopped",
        ),
        (
            "wall.fleet.untrack --force agy:sess-running",
            "manage\tuntrack\t--force\tagy:sess-running",
        ),
        (
            "wall.fleet.track agy:sess-untracked",
            "manage\ttrack\tagy:sess-untracked",
        ),
    ];

    for (i, (verb, expected_tab_argv)) in cases.iter().enumerate() {
        let reply = agents.run_verb(&mut wall, verb);
        assert!(!reply.is_err(), "verb {verb} failed: {reply:?}");
        let expected_count = i + 1;
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                fs::read_to_string(&calls_file)
                    .unwrap_or_default()
                    .lines()
                    .count()
                    >= expected_count
            }),
            "verb {verb} never ran stub"
        );
        let logged = fs::read_to_string(&calls_file).unwrap_or_default();
        let last_line = logged.lines().last().unwrap_or_default();
        assert_eq!(
            last_line, *expected_tab_argv,
            "verb {verb}: exact argv mismatch"
        );
        assert!(
            !last_line.starts_with("decide\tanswer"),
            "wall.decision.answer must stage via `agent stage -- ...`, never run directly"
        );
    }
    assert!(
        wall.fleet_data().last_action_output.is_some(),
        "last action output should be surfaced on wall.fleet_data()"
    );
    agents.shutdown();
}

/// Round-2 + Round-3 review regression suite (F1-F5, L2, L4, V2, V3, LOWs):
/// - F1 + V2: `--expect` mismatch fails loud without running `agent`; unknown/empty waiting
///   tool refuses bare approve/deny without `--expect`, and allows explicit `--expect`.
/// - F2 + V3 + LOW: plain `wall.fleet.prune 14 --dry-run` does NOT pop UI confirm
///   (`prune_preview` stays `None`); `wall.fleet.prune 14 --dry-run --preview` populates
///   `prune_preview`, caps oversized output to `MAX_PRUNE_PREVIEW_BYTES`, and expires after
///   `PRUNE_PREVIEW_TTL_MS`.
/// - F3: `agent-manager-core` state-machine / blocking-decision / answered-decision /
///   unknown-option / `stage_display == Some(false)` / running-untrack violations fail loud
///   and spawn zero subprocesses.
/// - F4 + LOW: `call <b64>` bundles decode cleanly at one level; nested `call`-in-`call` is
///   rejected matching `CommandRouter`; multi-item tails after `--` in `call` bundles are
///   rejected for `decision.answer` and `friction.resolve`.
/// - F5 + LOW: `--option` after `--` stays verbatim; friction notes preserve double spaces
///   and quotes verbatim via `--` and single-arg `call` bundles.
/// - L4: Remote `cleanup` and `revive` are rejected loudly (`this host only`).
#[test]
fn fleet_verbs_validate_against_live_model_decode_call_bundles_and_preserve_verbatim_answers() {
    let scratch = Scratch::new("fleet-r2-validation");
    let calls_file = scratch.0.join("calls.log");
    let stub = scratch.0.join("agent");
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             first=1\n\
             for a in \"$@\"; do\n\
               if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
             done\n\
             printf '\\n' >> '{log}'\n\
             case \"$1 $2 $4\" in\n\
               'manage prune 99d')\n\
                 i=0\n\
                 while [ $i -lt 300 ]; do\n\
                   echo 'would delete /var/tmp/very-long-old-session-log-file-number-'$i'.jsonl'\n\
                   i=$((i + 1))\n\
                 done\n\
                 ;;\n\
               'manage prune '*) echo 'would delete 3 old logs (14 MB)' ;;\n\
               *) echo 'ok' ;;\n\
             esac\n",
            log = calls_file.display()
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    // 1. Seed a healthy live view and verify every F1/F3/L4 rejection fails loud.
    seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
    for (verb, expected_err_substr) in [
        (
            "wall.agent.approve coder@laptop-2 --expect Edit",
            "waiting on 'Bash', not 'Edit'",
        ),
        (
            "wall.agent.cleanup remote-coder@monolith1",
            "this host only",
        ),
        ("wall.agent.revive remote-old@monolith1", "this host only"),
        (
            "wall.task.claim monolith1-t8",
            "only open tasks can be claimed",
        ),
        (
            "wall.task.update monolith1-t-blocked --unblock",
            "blocked by open decision",
        ),
        (
            "wall.decision.answer monolith1-d10 -- too late",
            "already answered",
        ),
        (
            "wall.decision.answer monolith1-d17 --option Z -- unknown opt",
            "unknown option",
        ),
        ("wall.fleet.untrack agy:sess-running", "requires --force"),
    ] {
        let reply = agents.run_verb(&mut wall, verb);
        assert!(reply.is_err(), "expected `{verb}` to fail, got {reply:?}");
        assert!(
            reply
                .text
                .to_lowercase()
                .contains(&expected_err_substr.to_lowercase()),
            "verb `{verb}` error `{}` should mention `{expected_err_substr}`",
            reply.text
        );
    }

    // V2: Waiting agent with unknown/empty `tool` refuses bare approve/deny without `--expect`.
    let mut unknown_tool_view = rich_action_test_view();
    unknown_tool_view.hosts[0].agents[0].tool.clear();
    seed_test_view(&agents, unknown_tool_view, true, false, &Slice::ALL);
    let no_tool_reply = agents.run_verb(&mut wall, "wall.agent.approve coder@laptop-2");
    assert!(no_tool_reply.is_err());
    assert!(
        no_tool_reply.text.contains("tool is unknown"),
        "got: {}",
        no_tool_reply.text
    );
    let no_tool_deny = agents.run_verb(&mut wall, "wall.agent.deny coder@laptop-2");
    assert!(no_tool_deny.is_err());

    // `stage_display == Some(false)` must refuse staging a decision answer loudly.
    let mut headless_view = rich_action_test_view();
    headless_view.stage_display = Some(false);
    seed_test_view(&agents, headless_view, true, false, &Slice::ALL);
    let no_disp = agents.run_verb(&mut wall, "wall.decision.answer monolith1-d17 -- yes");
    assert!(no_disp.is_err());
    assert!(no_disp.text.contains("no_display"), "got: {}", no_disp.text);

    // LOW: Nested `call`-in-`call` bundle must be rejected matching `CommandRouter`.
    seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
    let inner_call = wall_core::router::encode_call_invocation(&[
        "wall.task.claim".to_string(),
        "monolith1-t-open".to_string(),
    ]);
    let inner_parts: Vec<String> = inner_call
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    let nested_call = wall_core::router::encode_call_invocation(&inner_parts);
    let nested_reply = agents.run_verb(&mut wall, &nested_call);
    assert!(nested_reply.is_err());
    assert!(
        nested_reply.text.contains("call cannot wrap call"),
        "got: {}",
        nested_reply.text
    );

    // LOW: Multi-item tails in `call` bundles are rejected for decision.answer and
    // friction.resolve instead of being silently dropped or rejoined.
    let bad_dec_call = wall_core::router::encode_call_invocation(&[
        "wall.decision.answer".to_string(),
        "monolith1-d17".to_string(),
        "--".to_string(),
        "first".to_string(),
        "second".to_string(),
    ]);
    assert!(agents.run_verb(&mut wall, &bad_dec_call).is_err());
    let bad_fric_call = wall_core::router::encode_call_invocation(&[
        "wall.friction.resolve".to_string(),
        "14".to_string(),
        "--".to_string(),
        "first".to_string(),
        "second".to_string(),
    ]);
    assert!(agents.run_verb(&mut wall, &bad_fric_call).is_err());

    // Zero subprocesses should have run across all rejections above.
    assert!(
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .trim()
            .is_empty(),
        "rejected actions must never spawn `agent`"
    );

    // 2. Restore healthy view with display: test F5 verbatim raw line (`--option` after `--`,
    //    quotes, backslashes, leading `-`).
    seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
    let verbatim_line =
        r#"wall.decision.answer monolith1-d17 --option A -- -say "hi" \path --option B"#;
    let r1 = agents.run_verb(&mut wall, verbatim_line);
    assert!(!r1.is_err(), "raw verbatim answer failed: {r1:?}");
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 1
    }));
    let logged1 = fs::read_to_string(&calls_file).unwrap();
    let line1 = logged1.lines().next().unwrap();
    assert_eq!(
        line1,
        "stage\t--\tagent decide answer --option=A -- monolith1-d17 '-say \"hi\" \\path --option B'"
    );

    // 3. F4: Send a spaced/quoted decision answer through a `call <b64>` bundle!
    let call_line = wall_core::router::encode_call_invocation(&[
        "wall.decision.answer".to_string(),
        "monolith1-d17".to_string(),
        "--option".to_string(),
        "B".to_string(),
        "--".to_string(),
        "-keep \"spaces\" and \\slash".to_string(),
    ]);
    let r2 = agents.run_verb(&mut wall, &call_line);
    assert!(!r2.is_err(), "call bundle decision answer failed: {r2:?}");
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2
    }));
    let logged2 = fs::read_to_string(&calls_file).unwrap();
    let line2 = logged2.lines().nth(1).unwrap();
    assert_eq!(
        line2,
        "stage\t--\tagent decide answer --option=B -- monolith1-d17 '-keep \"spaces\" and \\slash'"
    );

    // 4. LOW: Friction notes preserve verbatim spacing/quotes via `--` AND single-arg `call`.
    let r_fric1 = agents.run_verb(
        &mut wall,
        r#"wall.friction.resolve 14 -- keep  two  spaces "quoted""#,
    );
    assert!(
        !r_fric1.is_err(),
        "verbatim friction resolve failed: {r_fric1:?}"
    );
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 3
    }));
    assert_eq!(
        fs::read_to_string(&calls_file)
            .unwrap()
            .lines()
            .nth(2)
            .unwrap(),
        "friction\tresolve\t14\t--note=keep  two  spaces \"quoted\""
    );

    let fric_call = wall_core::router::encode_call_invocation(&[
        "wall.friction.resolve".to_string(),
        "14".to_string(),
        "fixed  in  commit  abc".to_string(),
    ]);
    let r_fric2 = agents.run_verb(&mut wall, &fric_call);
    assert!(
        !r_fric2.is_err(),
        "call friction resolve failed: {r_fric2:?}"
    );
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 4
    }));
    assert_eq!(
        fs::read_to_string(&calls_file)
            .unwrap()
            .lines()
            .nth(3)
            .unwrap(),
        "friction\tresolve\t14\t--note=fixed  in  commit  abc"
    );

    // Friction resolve without `--` still preserves a lone quote verbatim in the note.
    let r_fric3 = agents.run_verb(&mut wall, r#"wall.friction.resolve 14 fixed the 5" pipe"#);
    assert!(
        !r_fric3.is_err(),
        "`--`-less friction resolve with lone quote failed: {r_fric3:?}"
    );
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 5
    }));
    assert_eq!(
        fs::read_to_string(&calls_file)
            .unwrap()
            .lines()
            .nth(4)
            .unwrap(),
        "friction\tresolve\t14\t--note=fixed the 5\" pipe"
    );

    // 5. LOW + V3: Plain `wall.fleet.prune 14 --dry-run` (e.g. from wallctl) MUST NOT pop UI
    //    confirm (`prune_preview` stays `None`), whereas `--dry-run --preview` sets
    //    `prune_preview`, caps oversized >8 KiB stdout, and expires after PRUNE_PREVIEW_TTL_MS.
    let r_cli_dry = agents.run_verb(&mut wall, "wall.fleet.prune 14 --dry-run");
    assert!(
        !r_cli_dry.is_err(),
        "cli prune dry-run failed: {r_cli_dry:?}"
    );
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 1_000.0);
        fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count()
            >= 6
    }));
    assert!(
        wall.fleet_data().prune_preview.is_none(),
        "plain `wall.fleet.prune --dry-run` from wallctl must not pop UI confirm preview"
    );

    let r3 = agents.run_verb(&mut wall, "wall.fleet.prune 99 --dry-run --preview");
    assert!(!r3.is_err(), "prune dry-run preview failed: {r3:?}");
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 2_000.0);
        wall.fleet_data().prune_preview.is_some()
    }));
    let preview = wall.fleet_data().prune_preview.as_ref().unwrap();
    assert_eq!(preview.days, 99);
    assert!(preview.body.contains("truncated"));
    assert!(preview.body.len() <= MAX_PRUNE_PREVIEW_BYTES + 256);

    // Advancing past `PRUNE_PREVIEW_TTL_MS` expires `wall.fleet_data().prune_preview`.
    let _ = agents.pump(
        &mut wall,
        2_000.0 + wall_core::fleet::PRUNE_PREVIEW_TTL_MS + 1.0,
    );
    assert!(
        wall.fleet_data().prune_preview.is_none(),
        "pump() must expire stale prune_preview after PRUNE_PREVIEW_TTL_MS"
    );
    agents.shutdown();
}

/// V1 + A2 + A4: CLI / `wallctl` fleet verbs succeed even when EVERY panel is closed and the
/// wall is completely idle: each verb runs ONE bounded `manage view --only <slices>` read
/// (NO `events` follower), validates via `agent-manager-core::commands`, returns the REAL
/// `CommandReply` (`OK` on success, `ERR` on validation refusal like approving a non-waiting
/// agent or CLI exit failure), leaves any existing UI `prune_preview` intact on plain
/// `--dry-run` (`A4`), and returns the wall to zero child processes (`agents.is_idle() == true`).
#[test]
fn wallctl_fleet_verbs_run_on_demand_with_all_panels_closed_and_return_to_idle() {
    let scratch = Scratch::new("fleet-v1-ondemand");
    let calls_file = scratch.0.join("calls.log");
    let view_file = scratch.0.join("view.json");
    let stub = scratch.0.join("agent");
    fs::write(
        &view_file,
        serde_json::to_string(&rich_action_test_view()).unwrap(),
    )
    .unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             first=1\n\
             for a in \"$@\"; do\n\
               if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
             done\n\
             printf '\\n' >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}} ${{2:-}}\" in\n\
               'manage view') cat '{vf}' ;;\n\
               'manage backup') echo 'backup disk full' >&2; exit 1 ;;\n\
               'events '*) echo 'EVENTS_SHOULD_NEVER_RUN' >&2; exit 99 ;;\n\
               *) echo 'ok' ;;\n\
             esac\n",
            log = calls_file.display(),
            vf = view_file.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // Verify completely idle with every panel closed.
    let _ = agents.pump(&mut wall, 0.0);
    assert!(agents.is_idle(), "wall must start idle with panels closed");

    // 1. Task claim, decision answer, and agent approve while every panel is closed:
    //    `wallctl` (control reply path) receives real `OK` after read + validation + action.
    for (verb, expected_slice, expected_action_line) in [
        (
            "wall.task.claim monolith1-t-open",
            "tasks,decisions",
            "task\tclaim\t--\tmonolith1-t-open",
        ),
        (
            "wall.decision.answer monolith1-d17 --option A -- Option A stands",
            "decisions",
            "stage\t--\tagent decide answer --option=A -- monolith1-d17 'Option A stands'",
        ),
        (
            "wall.agent.approve coder@laptop-2 --expect Bash",
            "agents",
            "approve\tcoder\t--expect\tBash",
        ),
    ] {
        let before_lines = fs::read_to_string(&calls_file)
            .unwrap_or_default()
            .lines()
            .count();
        let reply = agents.run_control_verb_blocking(&mut wall, verb);
        assert!(!reply.is_err(), "idle verb `{verb}` failed: {reply:?}");
        let _ = agents.pump(&mut wall, 0.0);
        let logged = fs::read_to_string(&calls_file).unwrap();
        let new_lines: Vec<&str> = logged.lines().skip(before_lines).collect();
        assert_eq!(
            new_lines.len(),
            2,
            "expected view + action for `{verb}`: {new_lines:?}"
        );
        assert!(
            new_lines[0].contains("manage\tview") && new_lines[0].contains(expected_slice),
            "first call for `{verb}` must be bounded `manage view --only {expected_slice}`, got: {}",
            new_lines[0]
        );
        assert_eq!(
            new_lines[1], expected_action_line,
            "second call for `{verb}` mismatch"
        );
        assert!(
            agents.is_idle(),
            "wall must remain idle (zero background processes) after `{verb}`"
        );
    }

    // 2. A2: Idle `wallctl` approve on a non-waiting agent (`old-coder@laptop-2` is ended)
    //    returns `ERR` directly to `wallctl` (NOT `OK: asked`) without spawning `approve`.
    let before_nonwait = fs::read_to_string(&calls_file).unwrap().lines().count();
    let nonwait_reply = agents.run_control_verb_blocking(
        &mut wall,
        "wall.agent.approve old-coder@laptop-2 --expect Bash",
    );
    assert!(
        nonwait_reply.is_err(),
        "idle wallctl approve on non-waiting agent MUST return ERR, got: {nonwait_reply:?}"
    );
    assert!(
        nonwait_reply.text.contains("not waiting on a prompt"),
        "unexpected refusal: {}",
        nonwait_reply.text
    );
    let nonwait_lines: Vec<String> = fs::read_to_string(&calls_file)
        .unwrap()
        .lines()
        .skip(before_nonwait)
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        nonwait_lines.len(),
        1,
        "refused approve must run only the on-demand view read: {nonwait_lines:?}"
    );

    // 3. A2: Disallowed `wall.task.claim monolith1-t8` returns `ERR` directly to `wallctl`.
    let before_bad = fs::read_to_string(&calls_file).unwrap().lines().count();
    let bad_reply = agents.run_control_verb_blocking(&mut wall, "wall.task.claim monolith1-t8");
    assert!(
        bad_reply.is_err(),
        "disallowed idle task claim must return ERR, got: {bad_reply:?}"
    );
    assert!(
        bad_reply.text.contains("only open tasks can be claimed"),
        "got: {}",
        bad_reply.text
    );
    let logged = fs::read_to_string(&calls_file).unwrap();
    let bad_lines: Vec<&str> = logged.lines().skip(before_bad).collect();
    assert_eq!(
        bad_lines.len(),
        1,
        "disallowed verb must run only the on-demand view read, never the mutation: {bad_lines:?}"
    );

    // 4. A2: Action CLI non-zero exit (`manage backup`) returns `ERR` directly to `wallctl`.
    let fail_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.backup");
    assert!(
        fail_reply.is_err(),
        "failed idle backup must return ERR to wallctl, got: {fail_reply:?}"
    );
    assert!(
        fail_reply.text.contains("backup disk full"),
        "got: {}",
        fail_reply.text
    );

    // 5. A4: On the idle path, plain `wall.fleet.prune 14 --dry-run` (no `--preview`) MUST
    //    NOT clear an existing `prune_preview` on `wall`.
    wall.set_fleet_prune_preview(Some(wall_core::fleet::FleetPrunePreview {
        days: 30,
        title: "Existing preview".to_string(),
        body: "keep me".to_string(),
        created_at_ms: 1_000.0,
    }));
    let dry_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 14 --dry-run");
    assert!(!dry_reply.is_err(), "idle dry-run failed: {dry_reply:?}");
    let _ = agents.pump(&mut wall, 1_500.0);
    assert_eq!(
        wall.fleet_data().prune_preview.as_ref().map(|p| p.days),
        Some(30),
        "idle plain `wall.fleet.prune --dry-run` must not clear an existing UI prune_preview"
    );

    let final_log = fs::read_to_string(&calls_file).unwrap();
    assert!(
        !final_log.contains("events"),
        "on-demand CLI verbs must NEVER start the `agent events` follower:\n{final_log}"
    );
    assert!(agents.is_idle());
    agents.shutdown();
}

/// Round-4 + Round-5 + Round-6 regression suite:
/// - Read-only `--dry-run` keeps the 15 s `view_read_timeout` bound.
/// - Mutating actions outlive `view_read_timeout` and cap large stdout (`output truncated`).
/// - An `ssh ControlPersist`-style grandchild holding stderr open still yields the real stderr
///   text immediately (no pipe EOF stall, no dropped error, no leaked reader thread).
/// - A mutation exceeding the safety ceiling prints sub-second ms (not `0s`), sends `SIGTERM`
///   first, and still `SIGKILL`s lingering children in `-pgid` after `term_grace` even when
///   the leader exited on `SIGTERM`.
/// - Closing all wall-side handles while a mutation keeps writing to stdout/stderr never
///   triggers `SIGPIPE`/`EPIPE`, and `agents.shutdown()` leaves a running mutation to finish.
/// - `terminate_and_reap_mutation_child` on an already-reaped child (`ECHILD`) fails cleanly
///   without signalling `-pgid`.
/// - `ControlReplyGuard::drop` distinguishes a panicked action thread from wall shutdown.
#[test]
fn mutations_outlive_view_read_timeout_and_interrupt_with_sigterm_first() {
    let scratch = Scratch::new("fleet-a1-mutation-sigterm");
    let view_file = scratch.0.join("view.json");
    let leader_pid_file = scratch.0.join("prune-leader.pid");
    let child_pid_file = scratch.0.join("prune-child.pid");
    let term_file = scratch.0.join("prune.term");
    let shutdown_pid_file = scratch.0.join("shutdown-mut.pid");
    let shutdown_term_file = scratch.0.join("shutdown-mut.term");
    let shutdown_done_file = scratch.0.join("shutdown-mut.done");
    let stub = scratch.0.join("agent");
    fs::write(
        &view_file,
        serde_json::to_string(&rich_action_test_view()).unwrap(),
    )
    .unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}} ${{2:-}}\" in\n\
               'manage view') cat '{vf}' ;;\n\
               'manage backup')\n\
                 sleep 0.25\n\
                 i=0\n\
                 while [ $i -lt 300 ]; do\n\
                   echo 'backed-up-archive-entry-very-long-line-'$i\n\
                   i=$((i + 1))\n\
                 done\n\
                 ;;\n\
               'manage prune')\n\
                 case \" $* \" in\n\
                   *' --dry-run '*) sleep 0.45; echo 'dry-run too slow' ;;\n\
                   *' 8d '*)\n\
                     i=0\n\
                     while [ $i -lt 260 ]; do\n\
                       echo 'early-ssh-debug-noise-line-0000-'$i >&2\n\
                       i=$((i + 1))\n\
                     done\n\
                     echo 'real ssh error: permission denied' >&2\n\
                     (echo 'late grandchild noise' >&2; sleep 0.35; echo 'very late noise' >&2) &\n\
                     exit 1\n\
                     ;;\n\
                   *' 7d '*)\n\
                     trap 'echo got_sigterm > \"{term}\"; exit 0' TERM\n\
                     echo $$ > '{lpid}'\n\
                     sh -c 'trap \"\" TERM; echo $$ > \"{cpid}\"; sleep 10' &\n\
                     sleep 10 &\n\
                     wait\n\
                     ;;\n\
                   *' 9d '*)\n\
                     trap 'echo got_sigterm > \"{sterm}\"; exit 1' TERM\n\
                     echo $$ > '{spid}'\n\
                     sleep 0.25\n\
                     echo 'progress after shutdown'\n\
                     echo finished_after_shutdown > '{sdone}'\n\
                     exit 0\n\
                     ;;\n\
                   *) echo 'ok' ;;\n\
                 esac\n\
                 ;;\n\
               *) echo 'ok' ;;\n\
             esac\n",
            vf = view_file.display(),
            term = term_file.display(),
            lpid = leader_pid_file.display(),
            cpid = child_pid_file.display(),
            sterm = shutdown_term_file.display(),
            spid = shutdown_pid_file.display(),
            sdone = shutdown_done_file.display(),
        ),
    );

    let mut opts = fast_fleet_options(&stub);
    opts.view_read_timeout = Duration::from_millis(120);
    opts.mutation_timeout = Duration::from_millis(450);
    opts.mutation_term_grace = Duration::from_millis(180);
    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));

    // 1. Read-only dry-run STILL respects `view_read_timeout` (120 ms < 450 ms sleep).
    let dry_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 14 --dry-run");
    assert!(
        dry_reply.is_err() && dry_reply.text.contains("timed out"),
        "read-only prune dry-run must remain bounded by view_read_timeout, got: {dry_reply:?}"
    );

    // 2. Real mutation (`manage backup`) sleeps 250 ms (> 120 ms `view_read_timeout`), finishes
    //    cleanly instead of being SIGKILLed at 120 ms, and caps huge stdout.
    let backup_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.backup");
    assert!(
        !backup_reply.is_err() && backup_reply.text.contains("output truncated"),
        "mutation past view_read_timeout must finish cleanly and cap stdout, got: {backup_reply:?}"
    );
    assert!(backup_reply.text.len() <= MAX_PRUNE_PREVIEW_BYTES + 256);

    // 3. `ssh ControlPersist`-style grandchild holding stderr open and writing AFTER leader
    //    exits with > 8 KiB of stderr: `O_APPEND` + `pread` keeps the final error text intact
    //    (last 8 KiB) and never blocks on EOF.
    let ssh_start = Instant::now();
    let ssh_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 8");
    assert!(
        ssh_reply.is_err()
            && ssh_reply.text.contains("earlier stderr omitted")
            && ssh_reply.text.contains("real ssh error: permission denied"),
        "held-open grandchild writing to >8K stderr must keep final error text intact, got: {ssh_reply:?}"
    );
    assert!(
        ssh_start.elapsed() < Duration::from_millis(350),
        "held-open grandchild stderr must not block waiting for pipe EOF (took {:?})",
        ssh_start.elapsed()
    );

    // 3b. Direct `MutationCaptureFile` invariant (genuinely RED without `O_APPEND`/`pread`):
    //     write > 8 KiB + 1 bytes, call `read_head_capped` (which under seek+take would leave
    //     the shared offset in the middle of the file at byte 8193), write again through the
    //     cloned child fd, and verify the file grew (did not overwrite the middle), head is
    //     untouched, and the late write landed at EOF.
    {
        use std::io::Write as _;
        let cap = MutationCaptureFile::create("pread-append").unwrap();
        let mut child_end = cap.file.try_clone().unwrap();
        writeln!(child_end, "HEAD_SENTINEL").unwrap();
        let pad = "a".repeat(MAX_PRUNE_PREVIEW_BYTES + 2048);
        writeln!(child_end, "{pad}").unwrap();
        writeln!(child_end, "TAIL_BEFORE_READ").unwrap();
        let len_before = cap.file.metadata().unwrap().len();
        assert!(len_before > (MAX_PRUNE_PREVIEW_BYTES + 1) as u64);

        let head_before = cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES);
        assert!(head_before.starts_with("HEAD_SENTINEL\n"));
        assert!(head_before.contains("output truncated"));

        let late = "LATE_APPEND_SENTINEL\n";
        child_end.write_all(late.as_bytes()).unwrap();
        let len_after = cap.file.metadata().unwrap().len();
        assert_eq!(
            len_after,
            len_before + late.len() as u64,
            "late write after read_head_capped on >8K file must append at EOF, not overwrite middle"
        );
        assert_eq!(
            cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES),
            head_before,
            "head must stay intact after late child write"
        );
        let tail_after = cap.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
        assert!(
            tail_after.contains("TAIL_BEFORE_READ\nLATE_APPEND_SENTINEL\n"),
            "late write must appear at EOF right after TAIL_BEFORE_READ, got: {tail_after}"
        );

        let big_err = MutationCaptureFile::create("tail-8k").unwrap();
        let mut big_writer = big_err.file.try_clone().unwrap();
        writeln!(big_writer, "EARLY_STDERR_0").unwrap();
        for i in 0..400 {
            writeln!(big_writer, "intermediate-noise-line-{i:04}-padding-padding").unwrap();
        }
        writeln!(big_writer, "FINAL_FATAL_ERROR").unwrap();
        let tail = big_err.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
        assert!(tail.contains("earlier stderr omitted"), "tail={tail}");
        assert!(tail.contains("FINAL_FATAL_ERROR"), "tail={tail}");
        assert!(
            !tail.contains("EARLY_STDERR_0"),
            "tail should drop earliest bytes"
        );

        // 3c. Multi-byte UTF-8 cut safety: cutting at every alignment (0..4) across 2/3/4-byte
        //     UTF-8 characters must never emit a synthetic U+FFFD in either head or tail.
        for sample in ["🎉", "漢字", "é"] {
            for pad_len in 0..4 {
                let utf8_cap = MutationCaptureFile::create("utf8-cut").unwrap();
                let mut w = utf8_cap.file.try_clone().unwrap();
                let mut payload = "x".repeat(pad_len);
                for _ in 0..24 {
                    payload.push_str(sample);
                }
                w.write_all(payload.as_bytes()).unwrap();
                let head = utf8_cap.read_head_capped(32);
                assert!(
                    head.contains("output truncated") && !head.contains('\u{FFFD}'),
                    "head cut split UTF-8 for {sample:?} (pad={pad_len}): {head:?}"
                );
                let tail = utf8_cap.read_tail_capped(32);
                assert!(
                    tail.contains("earlier stderr omitted") && !tail.contains('\u{FFFD}'),
                    "tail cut split UTF-8 for {sample:?} (pad={pad_len}): {tail:?}"
                );
            }
        }
        // Genuine invalid UTF-8 (0xFF) is preserved as lossy rather than stripped.
        assert_eq!(trim_trailing_incomplete_utf8(b"abc\xff"), b"abc\xff");
    }

    // 3d. Real process-group membership check (`other_live_in_process_group`):
    //     a group with an unreaped zombie leader + one live child MUST report `Some(true)`
    //     (would have falsely returned `Some(false)` under the old `/ sizeof(pid_t)` bug),
    //     and MUST report `Some(false)` once that child exits while the leader is still an
    //     unreaped zombie.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::process::CommandExt as _;
        let grp_child_pid_file = scratch.0.join("grp-child.pid");
        let grp_child_exit_gate = scratch.0.join("grp-child.exit");
        let mut grp_cmd = Process::new("/bin/sh");
        grp_cmd
            .arg("-c")
            .arg(format!(
                "sh -c 'trap \"\" TERM; echo $$ > \"{cpid}\"; while [ ! -f \"{gate}\" ]; do sleep 0.01; done' &\n\
                 exit 0\n",
                cpid = grp_child_pid_file.display(),
                gate = grp_child_exit_gate.display(),
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut grp_leader = grp_cmd.spawn().unwrap();
        let grp_pgid = grp_leader.id();
        assert!(
            wait_until(STUB_WAIT, || {
                grp_child_pid_file.exists()
                    && child_exited_without_reaping(grp_pgid).unwrap_or(false)
            }),
            "group leader must become an unreaped zombie while child runs"
        );
        let grp_child_pid = fs::read_to_string(&grp_child_pid_file)
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(
            other_live_in_process_group(grp_pgid),
            Some(true),
            "zombie leader + 1 live descendant must report Some(true)"
        );
        fs::write(&grp_child_exit_gate, "go").unwrap();
        assert!(
            wait_until(STUB_WAIT, || !pid_is_alive(&grp_child_pid)),
            "group child must exit after gate"
        );
        assert!(
            wait_until(Duration::from_secs(2), || {
                other_live_in_process_group(grp_pgid) == Some(false)
            }),
            "once live child exits with only unreaped zombie leader remaining, must report Some(false), got: {:?}",
            other_live_in_process_group(grp_pgid)
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            other_live_in_process_group(u32::MAX / 2),
            None,
            "proc_listpgrppids returning 0 must map to None (unknown)"
        );
        let _ = grp_leader.wait();
    }

    // 4. Mutation exceeding `mutation_timeout` (450 ms safety ceiling):
    //    - Worker stays unblocked for concurrent control verbs while it runs.
    //    - Sub-second ceiling prints `450ms` (not `0s`).
    //    - SIGTERM hits leader first (`got_sigterm`), AND even though leader exits on SIGTERM,
    //      the lingering child ignoring SIGTERM is STILL SIGKILLed after `term_grace`.
    let (prune_tx, prune_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
    let lookup = wall_core::wall::screen_lookup(|_| None);
    agents.run_control_verb_with_screens(&mut wall, "wall.fleet.prune 7", &lookup, move |r| {
        let _ = prune_tx.send(r);
    });
    assert!(
        wait_until(STUB_WAIT, || leader_pid_file.exists()
            && child_pid_file.exists()),
        "real prune mutation and child never started"
    );
    let leader_pid = fs::read_to_string(&leader_pid_file)
        .unwrap()
        .trim()
        .to_string();
    let child_pid = fs::read_to_string(&child_pid_file)
        .unwrap()
        .trim()
        .to_string();

    let concurrent_reply = agents.run_control_verb_blocking(
        &mut wall,
        "wall.agent.approve old-coder@laptop-2 --expect Bash",
    );
    assert!(
        concurrent_reply.is_err() && concurrent_reply.text.contains("not waiting on a prompt"),
        "worker must stay unblocked during long mutations: {concurrent_reply:?}"
    );

    let prune_reply = prune_rx
        .recv_timeout(STUB_WAIT)
        .expect("ceiling-timed-out mutation must answer control reply");
    assert!(
        prune_reply.is_err()
            && prune_reply.text.contains("timed out after 450ms")
            && prune_reply.text.contains("interrupted, state unknown"),
        "expected sub-second ms timeout + unknown state, got: {prune_reply:?}"
    );
    assert_eq!(
        fs::read_to_string(&term_file).unwrap_or_default().trim(),
        "got_sigterm",
        "ceiling timeout must send SIGTERM first, never SIGKILL first"
    );
    assert!(
        wait_until(Duration::from_secs(2), || !pid_is_alive(&leader_pid)
            && !pid_is_alive(&child_pid)),
        "both leader ({leader_pid}) and lingering child ({child_pid}) must be terminated and reaped"
    );

    // 5a. Simulate wall exit closing EVERY fd the wall holds while the child keeps writing
    //     progress to both stdout and stderr: with unlinked temp files (not pipes), the child
    //     never receives SIGPIPE/EPIPE and completes with status 0.
    let gate_file = scratch.0.join("wall-closed.gate");
    let write_done_file = scratch.0.join("write-after-close.done");
    let out_cap = MutationCaptureFile::create("test-out").unwrap();
    let err_cap = MutationCaptureFile::create("test-err").unwrap();
    let mut writer_cmd = Process::new("/bin/sh");
    writer_cmd
        .arg("-c")
        .arg(format!(
            "while [ ! -f '{gate}' ]; do sleep 0.01; done\n\
             i=0\n\
             while [ $i -lt 100 ]; do\n\
               echo \"stdout-progress-$i\" || exit 41\n\
               echo \"stderr-progress-$i\" >&2 || exit 42\n\
               i=$((i + 1))\n\
             done\n\
             echo survived_wall_exit > '{done}'\n",
            gate = gate_file.display(),
            done = write_done_file.display(),
        ))
        .stdin(Stdio::null())
        .stdout(out_cap.stdio_for_child().unwrap())
        .stderr(err_cap.stdio_for_child().unwrap());
    let mut writer_child = writer_cmd.spawn().unwrap();
    // Drop both wall-side handles before letting the child write (simulating wall exit).
    drop(out_cap);
    drop(err_cap);
    fs::write(&gate_file, "closed").unwrap();
    let writer_status = writer_child.wait().unwrap();
    assert!(
        writer_status.success(),
        "child writing to stdout/stderr after wall drops its fds must not hit SIGPIPE/EPIPE: {writer_status:?}"
    );
    assert_eq!(
        fs::read_to_string(&write_done_file).unwrap().trim(),
        "survived_wall_exit"
    );

    // 5b. Closing the wall (`agents.shutdown()`) does NOT signal an in-flight mutation — it
    //     finishes cleanly in its own process group.
    let (sd_tx, sd_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
    agents.run_control_verb_with_screens(&mut wall, "wall.fleet.prune 9", &lookup, move |r| {
        let _ = sd_tx.send(r);
    });
    assert!(
        wait_until(STUB_WAIT, || shutdown_pid_file.exists()),
        "shutdown-test mutation never started"
    );
    agents.shutdown();
    assert!(
        wait_until(STUB_WAIT, || shutdown_done_file.exists()),
        "closing the wall must leave a running mutation to finish cleanly"
    );
    assert_eq!(
        fs::read_to_string(&shutdown_done_file).unwrap().trim(),
        "finished_after_shutdown"
    );
    assert!(
        !shutdown_term_file.exists(),
        "wall shutdown must NOT send SIGTERM to an in-flight mutation"
    );
    let _ = sd_rx.recv_timeout(Duration::from_secs(2));

    // 6. ECHILD safety + early grace exit:
    //    - Once a child has been reaped, `terminate_and_reap_mutation_child` returns
    //      `Err(ECHILD)` without signalling `-pgid`.
    //    - When a leader catches SIGTERM and its process group exits cleanly, the grace wait
    //      ends early (well under the 3 s grace ceiling).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let mut short_child = Process::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let reaped_pid = short_child.id();
        let _ = short_child.wait().unwrap();
        let res = terminate_and_reap_mutation_child(
            &mut short_child,
            reaped_pid,
            Duration::from_millis(50),
        );
        assert!(
            res.as_ref().err().and_then(std::io::Error::raw_os_error) == Some(libc::ECHILD),
            "reaped child must return ECHILD without signalling -pgid, got: {res:?}"
        );

        let ready_file = scratch.0.join("early-exit.ready");
        let mut clean_cmd = Process::new("/bin/sh");
        clean_cmd
            .arg("-c")
            .arg(format!(
                "trap 'exit 0' TERM; echo ready > '{}'; sleep 10 & wait $!",
                ready_file.display()
            ))
            .process_group(0);
        let mut clean_child = clean_cmd.spawn().unwrap();
        let clean_pid = clean_child.id();
        assert!(wait_until(STUB_WAIT, || ready_file.exists()));
        let t0 = Instant::now();
        terminate_and_reap_mutation_child(&mut clean_child, clean_pid, Duration::from_secs(3))
            .unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(800),
            "grace wait should end early once process group exits (took {:?})",
            t0.elapsed()
        );
    }

    // 7. ControlReplyGuard::drop distinguishes a panicked thread from wall shutdown.
    let (panic_tx, panic_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
    let guard = ControlReplyGuard::new(move |r| {
        let _ = panic_tx.send(r);
    });
    let _ = thread::spawn(move || {
        let _g = guard;
        panic!("simulated action thread panic");
    })
    .join();
    let panic_reply = panic_rx.recv().unwrap();
    assert!(
        panic_reply.is_err() && panic_reply.text.contains("panicked"),
        "panicked action thread drop must report panic, got: {panic_reply:?}"
    );

    let (drop_tx, drop_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
    drop(ControlReplyGuard::new(move |r| {
        let _ = drop_tx.send(r);
    }));
    let drop_reply = drop_rx.recv().unwrap();
    assert!(
        drop_reply.is_err() && drop_reply.text.contains("wall shutting down"),
        "normal drop must report wall shutting down, got: {drop_reply:?}"
    );
}
