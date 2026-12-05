//! The reader held to rmuxai's conformance corpus (the event streams it
//! promises for every harness, vendored at a pinned commit under
//! `tools/vendor/rmuxai/`), and the staging of what it reads.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::events::{AgentSession, Applied, PromptOrigin, ToolStatus};
use super::test_stream::Stream;
use super::types::{truncate_chars, truncate_with_ellipsis, TranscriptEventKind};
use crate::revision::RevisionEngine;

macro_rules! corpus {
    ($($case:literal),* $(,)?) => {
        [$(($case, include_str!(concat!("../../../../tools/vendor/rmuxai/crates/agent-transcript/testdata/corpus/", $case, ".events.jsonl")))),*]
    };
}

/// Every expected stream in the vendored corpus. Pinned by count below, so
/// a stream dropped from the vendor dir (or this list) is seen.
const CORPUS: [(&str, &str); 14] = corpus![
    "agy/conversation",
    "claude/basic-turn",
    "claude/derived-turns",
    "claude/held-delivery",
    "claude/mid-turn-queued",
    "claude/notification-and-commands",
    "claude/requests",
    "claude/rewind",
    "claude/session-meta",
    "claude/subagent",
    "claude/subagent/subagents/agent-a3f9c2e17b4d5e608",
    "claude/system-records",
    "claude/tool-results",
    "kimi/interleaved",
];

fn corpus(case: &str) -> &'static str {
    CORPUS
        .iter()
        .find(|(c, _)| *c == case)
        .unwrap_or_else(|| panic!("no corpus case {case}"))
        .1
}

fn read(case: &str) -> AgentSession {
    AgentSession::from_stream_str(corpus(case)).unwrap_or_else(|e| panic!("{case}: {e}"))
}

/// A beat's kind, as a word.
fn kind_name(kind: &TranscriptEventKind) -> &'static str {
    match kind {
        TranscriptEventKind::UserPrompt { .. } => "prompt",
        TranscriptEventKind::Thinking { .. } => "think",
        TranscriptEventKind::FileRead { .. } => "read",
        TranscriptEventKind::FileEdit { .. } => "edit",
        TranscriptEventKind::FileWrite { .. } => "write",
        TranscriptEventKind::Command { .. } => "command",
        TranscriptEventKind::ToolInvocation { .. } => "tool",
        TranscriptEventKind::AssistantResponse { .. } => "say",
        TranscriptEventKind::System { .. } => "system",
    }
}

/// The stream's event lines, parsed apart from the reader: the test's own
/// account of what the fold must hold.
fn event_lines(case: &str) -> Vec<Value> {
    corpus(case)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("corpus lines are JSON"))
        .filter(|v| v["type"] == "event")
        .collect()
}

/// One beat per event id, in the order the adds came, each holding its
/// event's LAST line: for every stream of the corpus.
#[test]
fn every_corpus_stream_folds_to_one_beat_per_event() {
    assert_eq!(CORPUS.len(), 14, "the vendored corpus is 14 streams");
    for (case, text) in CORPUS {
        let session = read(case);
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(
            session.session_id(),
            first["session_id"],
            "{case}: the session line"
        );
        let lines = event_lines(case);
        let mut ids: Vec<&str> = Vec::new();
        for l in &lines {
            let id = l["id"].as_str().unwrap();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let beats = session.linearize_events(None);
        assert_eq!(beats.len(), ids.len(), "{case}: one beat per event id");
        for (i, (beat, id)) in beats.iter().zip(&ids).enumerate() {
            assert_eq!(
                (beat.index, beat.id.as_str()),
                (i, *id),
                "{case}: beat {i} is the {i}th event added"
            );
            let last = lines.iter().rev().find(|l| l["id"] == *id).unwrap();
            assert_eq!(
                session.events[i].seq,
                last["seq"].as_u64().unwrap(),
                "{case}: {id} holds its last line"
            );
            let expected = match last["kind"].as_str().unwrap() {
                "tool" => {
                    let tool = &last["tool"];
                    let returned = tool["result"]["status"] == "ok"
                        && tool["target"].as_str().is_some_and(|t| !t.is_empty());
                    match tool["action"].as_str().unwrap() {
                        a @ ("read" | "edit" | "write") if returned => a,
                        "bash" => "command",
                        _ => "tool",
                    }
                }
                other => other,
            };
            assert_eq!(kind_name(&beat.kind), expected, "{case}: {id}'s beat kind");
        }
    }
}

/// Kimi's thinking, text and tool calls interleave across a turn; the beats
/// keep that order (a grouped order, all thinking then all tools then all
/// text, is the bug `kimi/interleaved` exists for).
#[test]
fn kimi_beats_keep_the_wire_order() {
    let beats = read("kimi/interleaved").linearize_events(None);
    let kinds: Vec<&str> = beats.iter().map(|b| kind_name(&b.kind)).collect();
    assert_eq!(
        kinds,
        ["prompt", "think", "read", "say", "think", "command", "say"]
    );
}

/// agy's three calls in one step each get their own result (positional
/// pairing gave only the last one a result).
#[test]
fn agy_calls_in_one_step_each_hold_their_result() {
    let beats = read("agy/conversation").linearize_events(None);
    let by_id = |id: &str| &beats.iter().find(|b| b.id == id).unwrap().kind;
    match by_id("step_1_tool_0") {
        TranscriptEventKind::Command { status, output, .. } => {
            assert_eq!(*status, ToolStatus::Ok);
            assert!(output.as_deref().is_some_and(|o| !o.is_empty()));
        }
        k => panic!("run_command is a command beat, got {k:?}"),
    }
    for (id, target) in [("step_1_tool_1", "main.go"), ("step_1_tool_2", "spin.go")] {
        match by_id(id) {
            TranscriptEventKind::FileRead {
                file_path,
                action_record,
                ..
            } => {
                assert_eq!(
                    (file_path.as_str(), action_record.tool_id.as_str()),
                    (target, id)
                );
            }
            k => panic!("{id} is a read that returned, got {k:?}"),
        }
    }
}

/// A tool's result is an update of its event: applied line by line (as a
/// live feed would apply them), the call's beat stays where its add put it
/// and changes from pending to its result.
#[test]
fn a_tool_result_updates_its_beat_in_place() {
    let text = corpus("claude/tool-results");
    let mut lines = text.lines();
    let mut session = AgentSession::default();
    assert_eq!(
        session.apply_line(lines.next().unwrap()),
        Ok(Applied::Session)
    );
    let bash = "toolu_011tw69VnI2pYtiPQnqaknd1";
    let multi = "toolu_01zwI74ek5gSV6soBvRy3h61";
    let mut bash_at = None;
    let mut multi_updated = None;
    for line in lines {
        let applied = session.apply_line(line).unwrap();
        let id = serde_json::from_str::<Value>(line).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        match applied {
            Applied::Added(i) if id == bash => {
                bash_at = Some(i);
                let beats = session.linearize_events(None);
                assert!(matches!(
                    beats[i].kind,
                    TranscriptEventKind::Command {
                        status: ToolStatus::Pending,
                        ..
                    }
                ));
            }
            Applied::Updated(i) if id == bash => {
                assert_eq!(Some(i), bash_at, "the update replaces the add's beat")
            }
            Applied::Updated(i) if id == multi => multi_updated = Some(i),
            _ => {}
        }
    }
    let beats = session.linearize_events(None);
    assert_eq!(beats.len(), 11);
    let i = bash_at.expect("the Bash call was added");
    match &beats[i].kind {
        TranscriptEventKind::Command { status, output, .. } => {
            assert_eq!(*status, ToolStatus::Error);
            assert!(output.is_some(), "an error's output lands with it");
        }
        k => panic!("{k:?}"),
    }
    assert_eq!(multi_updated, Some(1), "the MultiEdit is the second event");
    match &beats[1].kind {
        TranscriptEventKind::FileEdit {
            file_path,
            post_edit_content,
            action_record,
        } => {
            assert_eq!(file_path, "spin.go");
            assert!(post_edit_content
                .as_deref()
                .unwrap()
                .contains("func Spin(ctx context.Context, n int) error {"));
            assert_eq!(action_record.hunks.len(), 2, "meta.patch's two hunks");
            assert_eq!(action_record.added_removed, Some((2, 2)));
        }
        k => panic!("the MultiEdit returned: a file edit, got {k:?}"),
    }
}

/// Turns are the events' own: a message queued mid-turn stays in its turn,
/// a later update stays in the turn of the call it completes, and turn
/// numbers are the transcript's (a notification's turn shares its index).
#[test]
fn turns_come_from_the_events() {
    let session = read("claude/mid-turn-queued");
    let beats = session.linearize_events(None);
    assert_eq!(session.turn_count(), 2);
    let turns: Vec<usize> = beats.iter().map(|b| b.turn_index).collect();
    assert_eq!(turns, [0, 0, 0, 0, 0, 0, 1, 1, 1, 1]);
    assert!(
        matches!(
            beats[2].kind,
            TranscriptEventKind::UserPrompt {
                origin: PromptOrigin::Queued,
                ..
            }
        ),
        "the mid-turn message"
    );
    assert!(
        matches!(
            beats[6].kind,
            TranscriptEventKind::UserPrompt {
                origin: PromptOrigin::Queued,
                ..
            }
        ),
        "the message that opened turn 2"
    );
    assert_eq!(beats[6].turn_label(), "Turn 2");

    let session = read("claude/notification-and-commands");
    let beats = session.linearize_events(None);
    assert_eq!(session.turn_count(), 5);
    let labels: Vec<String> = (0..5)
        .map(|t| {
            beats
                .iter()
                .find(|b| b.turn_index == t)
                .unwrap()
                .turn_label()
        })
        .collect();
    assert_eq!(labels, ["Turn 1", "Turn 1", "Turn 1", "Turn 2", "Turn 3"]);
    let bash = beats
        .iter()
        .find(|b| b.id.starts_with("toolu_01AnWev7"))
        .unwrap();
    assert_eq!(
        bash.turn_index, 0,
        "completed by a notification in turn 1, it stays in turn 0"
    );
    assert!(matches!(
        bash.kind,
        TranscriptEventKind::Command {
            status: ToolStatus::Ok,
            ..
        }
    ));

    let session = read("claude/derived-turns");
    assert_eq!(session.turn_count(), 3);
    assert!(session
        .events
        .iter()
        .all(|e| e.turn.as_ref().unwrap().derived));
    assert_eq!(
        session.linearize_events(None)[0].turn_label(),
        "Turn 1 (derived)"
    );
}

/// Every origin a prompt can have reaches its beat, and the minor beats are
/// there too: redacted thinking, noise tools, harness records.
#[test]
fn prompt_origins_and_minor_beats_reach_the_deck() {
    let mut origins = Vec::new();
    for (case, _) in CORPUS {
        for beat in read(case).linearize_events(None) {
            if let TranscriptEventKind::UserPrompt {
                origin, command, ..
            } = &beat.kind
            {
                if !origins.contains(origin) {
                    origins.push(*origin);
                }
                assert_eq!(
                    *origin == PromptOrigin::Command,
                    command.is_some(),
                    "{case}: {}",
                    beat.id
                );
                assert!(
                    beat.summary().starts_with(origin.label()),
                    "{case}: {}",
                    beat.summary()
                );
            }
        }
    }
    for o in [
        PromptOrigin::Human,
        PromptOrigin::Queued,
        PromptOrigin::Delivered,
        PromptOrigin::TaskNotification,
        PromptOrigin::Peer,
        PromptOrigin::Command,
    ] {
        assert!(origins.contains(&o), "no {o:?} prompt in the corpus");
    }
    let beats = read("claude/notification-and-commands").linearize_events(None);
    assert!(beats.iter().any(|b| matches!(&b.kind, TranscriptEventKind::UserPrompt { command: Some(c), .. } if c == "/context")));

    let beats = read("claude/basic-turn").linearize_events(None);
    assert!(matches!(
        beats[1].kind,
        TranscriptEventKind::Thinking { redacted: true, .. }
    ));
    assert_eq!(beats[1].summary(), "Thinking: (redacted)");
    let noise = beats
        .iter()
        .find(|b| b.kind.is_noise())
        .expect("ToolSearch is shown");
    assert_eq!(noise.summary(), "Noise: ToolSearch");
    let command = beats
        .iter()
        .find(|b| kind_name(&b.kind) == "command")
        .unwrap();
    assert_ne!(noise.banner_colors(), command.banner_colors());
    let systems: Vec<String> = read("claude/system-records")
        .linearize_events(None)
        .iter()
        .filter(|b| kind_name(&b.kind) == "system")
        .map(|b| b.summary())
        .collect();
    assert!(
        systems.iter().any(|s| s == "System: compact_boundary")
            && systems.iter().any(|s| s == "System: api_error"),
        "{systems:?}"
    );
}

/// An edit whose event carries the file after it builds its revisions from
/// that text alone: the base is the file with the edit's patch undone, and
/// the disk is never asked (a partial read before it is a window, not a
/// revision).
#[test]
fn an_edit_with_file_text_builds_its_revisions_without_disk() {
    let session = read("claude/tool-results");
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = asked.clone();
    let mut engine = RevisionEngine::new().with_disk_resolver(move |p: &str| {
        log.lock().unwrap().push(p.to_string());
        None
    });
    engine.ingest_session(&session);
    assert!(
        asked.lock().unwrap().is_empty(),
        "asked the disk for {:?}",
        asked.lock().unwrap()
    );

    let lines = event_lines("claude/tool-results");
    let tool_of = |id: &str| lines.iter().rev().find(|l| l["id"] == id).unwrap()["tool"].clone();
    for (path, id, original_key) in [
        (
            "spin.go",
            "toolu_01zwI74ek5gSV6soBvRy3h61",
            "originalFileContents",
        ),
        (
            "spin_test.go",
            "toolu_01rVkaQppDqV2ZGzzkSAkAJw",
            "originalFile",
        ),
    ] {
        let tool = tool_of(id);
        let history = engine
            .history(path)
            .unwrap_or_else(|| panic!("{path} has a history"));
        assert_eq!(
            history.count(),
            2,
            "{path}: the base and the edit: {:#?}",
            history
                .revisions
                .iter()
                .map(|r| (r.action, r.text.as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            history.get(0).unwrap().text.as_str(),
            tool["result"]["structured"][original_key],
            "{path}: the base is the file before the edit"
        );
        assert_eq!(
            history.get(1).unwrap().text.as_str(),
            tool["file"]["text"],
            "{path}: the edit's revision is its file text"
        );
    }
}

/// agy's and Kimi's reads carry the lines they read (rmuxai 7238f18): the
/// read beats show that text, and the revision engine never goes to the disk
/// for them. agy's reads are whole files (their revision); Kimi's says no
/// file length, so it is a window, not a revision.
#[test]
fn agy_and_kimi_reads_use_their_file_text_not_the_disk() {
    for (case, reads) in [
        (
            "agy/conversation",
            &[
                ("step_1_tool_1", "main.go", true),
                ("step_1_tool_2", "spin.go", true),
            ][..],
        ),
        (
            "kimi/interleaved",
            &[("tc-read-1", "config/load.go", false)][..],
        ),
    ] {
        let session = read(case);
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let mut engine = RevisionEngine::new().with_disk_resolver(move |p: &str| {
            log.lock().unwrap().push(p.to_string());
            None
        });
        engine.ingest_session(&session);
        assert!(
            asked.lock().unwrap().is_empty(),
            "{case}: asked the disk for {:?}",
            asked.lock().unwrap()
        );

        let lines = event_lines(case);
        let beats = session.linearize_events(None);
        for &(id, target, whole) in reads {
            let text =
                lines.iter().rev().find(|l| l["id"] == id).unwrap()["tool"]["file"]["text"].clone();
            assert!(text.is_string(), "{case}: {id} carries its file text");
            match &beats.iter().find(|b| b.id == id).unwrap().kind {
                TranscriptEventKind::FileRead {
                    file_path,
                    content,
                    first_line,
                    ..
                } => {
                    assert_eq!((file_path.as_str(), *first_line), (target, 1));
                    assert_eq!(
                        content.as_deref(),
                        text.as_str(),
                        "{case}: {id}'s beat shows the lines it read"
                    );
                }
                k => panic!("{case}: {id} is a read, got {k:?}"),
            }
            match engine.history(target) {
                Some(h) if whole => assert_eq!(
                    h.get(0).unwrap().text.as_str(),
                    text,
                    "{case}: {target}'s revision is the read"
                ),
                None if !whole => {}
                h => panic!("{case}: {target}: whole read {whole}, history {h:?}"),
            }
        }
    }
}

/// An edit whose event has no file text (agy's, or an Edit whose result
/// lacked the file) falls back to the disk: the target, joined to the
/// session's cwd, read now and taken back through the edit.
#[test]
fn an_edit_without_file_text_rebuilds_from_the_disk() {
    let dir = std::env::temp_dir().join(format!("glyph3d-no-file-edit-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(dir.join("pkg/a.go"), "func a() int {\n\treturn 2\n}\n").unwrap();
    let mut stream = Stream::new("agy-like", dir.to_str().unwrap());
    stream.prompt("p", 1, "make a return 2").tool(
        "step_1_tool_0",
        1,
        json!({ "name": "replace_file_content", "action": "edit", "target": "pkg/a.go",
                "input": { "TargetFile": dir.join("pkg/a.go"), "TargetContent": "return 1", "ReplacementContent": "return 2" } }),
        json!({ "status": "ok", "output": "replaced 1 occurrence" }),
        json!({ "meta": { "added": 1, "removed": 1 } }),
    );
    let session = stream.session();
    let engine = RevisionEngine::for_session(&session);
    let history = engine.history("pkg/a.go").expect("the edit has a history");
    assert_eq!(
        history.get(0).unwrap().text.as_str(),
        "func a() int {\n\treturn 1\n}\n",
        "the base, taken back from the disk"
    );
    assert_eq!(
        history.get(1).unwrap().text.as_str(),
        "func a() int {\n\treturn 2\n}\n"
    );
    match &session.linearize_events(Some(&engine))[1].kind {
        TranscriptEventKind::FileEdit {
            post_edit_content, ..
        } => {
            assert_eq!(
                post_edit_content.as_deref(),
                Some("func a() int {\n\treturn 2\n}\n")
            );
        }
        k => panic!("{k:?}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A stream that breaks the contract is refused, naming the line.
#[test]
fn a_stream_off_the_contract_is_refused() {
    let session = r#"{"type":"session","session_id":"s","harness":"claude"}"#.to_string();
    let event = |id: &str, op: &str, kind: &str| {
        format!(
            r#"{{"type":"event","id":"{id}","op":"{op}","seq":0,"at":0,"kind":"{kind}","{kind}":{{"text":"x","origin":"human"}}}}"#
        )
    };
    assert!(AgentSession::from_stream_str("")
        .unwrap_err()
        .contains("no session line"));
    assert!(AgentSession::from_stream_str(&event("a", "add", "prompt"))
        .unwrap_err()
        .contains("before the session line"));
    let e =
        AgentSession::from_stream_str(&[session.clone(), event("a", "add", "request")].join("\n"))
            .unwrap_err();
    assert!(e.contains("line 2") && e.contains("\"request\""), "{e}");
    let twice = [
        session.clone(),
        event("a", "add", "prompt"),
        event("a", "add", "prompt"),
    ]
    .join("\n");
    assert!(AgentSession::from_stream_str(&twice)
        .unwrap_err()
        .contains("added twice"));
    assert!(
        AgentSession::from_stream_str(&[session, "{not json".to_string()].join("\n"))
            .unwrap_err()
            .contains("line 2")
    );
}

#[test]
fn test_utf8_multibyte_truncation_no_panic() {
    // Byte 52 lands in the middle of a 3-byte em-dash: slicing [..52] would panic.
    let prefix = "a".repeat(50);
    let hostile_str = format!("{prefix}—and more text that exceeds the limit");
    assert_eq!(truncate_chars(&hostile_str, 51), format!("{prefix}—"));
    assert!(truncate_with_ellipsis(&hostile_str, 55).ends_with("..."));

    let ev = TranscriptEventKind::AssistantResponse {
        message: hostile_str.clone(),
        is_final: false,
    };
    assert!(ev.summary().starts_with("Assistant: "));
    let ev_user = TranscriptEventKind::UserPrompt {
        prompt: hostile_str.clone(),
        origin: PromptOrigin::Human,
        command: None,
        images: 0,
    };
    assert!(ev_user.summary().starts_with("You: "));
    let ev_cmd = TranscriptEventKind::Command {
        name: "Bash".to_string(),
        command_line: hostile_str.clone(),
        output: None,
        status: ToolStatus::Ok,
    };
    assert!(ev_cmd.summary().starts_with("$ "));
}
