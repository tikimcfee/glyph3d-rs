//! Host-side tests for `agent_cli` (rmuxai CLI invocation, subagent nesting,
//! dirs reporting, RFC 3339 parsing) and `staging` (Carrel `LayoutController`
//! staging and Derived-field transcode parity).

use serde_json::json;

use agent_scene::agent_transcript::agent_cli::{
    describe_dirs, nest_subagents, parse_rfc3339, AgentCli, SessionDir,
};
use agent_scene::agent_transcript::events::{AgentSession, PromptOrigin, ToolStatus};
use agent_scene::agent_transcript::test_stream::Stream;
use agent_scene::agent_transcript::types::TranscriptEventKind;
use agent_scene::revision::RevisionEngine;

macro_rules! corpus {
    ($($case:literal),* $(,)?) => {
        [$(($case, include_str!(concat!("../../../tools/vendor/rmuxai/crates/agent-transcript/testdata/corpus/", $case, ".events.jsonl")))),*]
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

/// A subagent is a session of its own, linked both ways: `parent_session`
/// on it, `sub_sessions` on the call that started it; a listing puts it
/// under its parent.
#[test]
fn a_subagent_is_a_session_of_its_own() {
    let parent = read("claude/subagent");
    let sub = read("claude/subagent/subagents/agent-a3f9c2e17b4d5e608");
    let link = sub
        .info
        .parent_session
        .as_ref()
        .expect("a subagent names its parent");
    assert_eq!(link.session_id, parent.session_id());
    let call = parent
        .linearize_events(None)
        .into_iter()
        .find(|b| b.id == link.tool_id)
        .expect("the call that started it");
    match call.kind {
        TranscriptEventKind::ToolInvocation {
            sub_sessions,
            status,
            ..
        } => {
            assert_eq!(sub_sessions, [sub.session_id().to_string()]);
            assert_eq!(status, ToolStatus::Ok);
        }
        k => panic!("{k:?}"),
    }
    assert!(
        sub.events.iter().all(|e| !e.agent.is_empty()),
        "a subagent's events carry its id"
    );
    assert!(matches!(
        sub.linearize_events(None)[0].kind,
        TranscriptEventKind::UserPrompt {
            origin: PromptOrigin::Peer,
            ..
        }
    ));

    let mut ghost = parent.info.clone();
    ghost.session_id = "no-transcript".into();
    ghost.path.clear();
    let listed = vec![sub.info.clone(), parent.info.clone(), ghost];
    let nested = nest_subagents(&listed);
    assert_eq!(
        nested.len(),
        1,
        "the subagent sits under its parent; a session with no transcript isn't listed"
    );
    assert_eq!(nested[0].0.session_id, parent.session_id());
    assert_eq!(nested[0].1.len(), 1);
}

/// No `agent` to run, or a run that fails, is an error naming the command
/// (and what it printed), never an empty list.
#[test]
fn a_missing_agent_binary_fails_loud() {
    let missing = AgentCli::new("/nonexistent/glyph3d-test-agent");
    let e = missing.sessions().unwrap_err();
    assert!(
        e.contains("could not run `/nonexistent/glyph3d-test-agent sessions --json`"),
        "{e}"
    );
    let e = missing.dirs().unwrap_err();
    assert!(
        e.contains("glyph3d-test-agent sessions --dirs --json"),
        "{e}"
    );
    let e = missing.transcript("abc").unwrap_err();
    assert!(e.contains("glyph3d-test-agent transcript abc"), "{e}");

    // `sh sessions --json` runs and fails: sh can't open a script named `sessions`.
    let e = AgentCli::new("sh").sessions().unwrap_err();
    assert!(
        e.contains("`sh sessions --json` failed") && e.contains("sessions"),
        "{e}"
    );
    assert!(
        AgentCli::default().transcript(" ").is_err(),
        "an empty session name is refused"
    );
}

/// `agent sessions --dirs --json` as rmuxai prints it, in one line.
#[test]
fn the_dirs_report_reads_rmuxais_scan_list() {
    let dirs: Vec<SessionDir> = serde_json::from_str(
        r#"[{"harness":"claude","path":"/nowhere/.claude/projects","origin":"default","exists":true},
            {"harness":"kimi","path":"/nowhere/k","origin":"config","exists":false}]"#,
    )
    .unwrap();
    assert_eq!(
        describe_dirs(&dirs),
        "claude /nowhere/.claude/projects (default); kimi /nowhere/k (config, missing)"
    );
    assert!(describe_dirs(&[]).contains("no session directories"));
}

#[test]
fn rfc3339_times_read_as_system_times() {
    let t = parse_rfc3339("2026-10-26T16:38:34.551436199Z").unwrap();
    let d = t.duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap();
    assert_eq!(
        (d.as_secs(), d.subsec_nanos()),
        (1_793_032_714, 551_436_199)
    );
    assert_eq!(
        parse_rfc3339("2026-10-26T09:38:34.551436199-07:00"),
        Some(t)
    );
    assert_eq!(
        parse_rfc3339("2026-10-26 16:38:34Z").unwrap(),
        t - std::time::Duration::new(0, 551_436_199)
    );
    assert_eq!(parse_rfc3339("2026-10-26"), None);
    assert_eq!(parse_rfc3339("2026-13-26T16:38:34Z"), None);
}

/// Every corpus session stages: each beat kind formats into card text.
#[test]
fn every_corpus_session_stages() {
    for (case, _) in CORPUS {
        let session = read(case);
        let engine = RevisionEngine::for_session(&session);
        let beats = session.linearize_events(Some(&engine)).len();
        let staged = crate::staging::stage_agent_session(None, &[], session, engine);
        let ctrl = staged.controller.expect("a carrel controller");
        let carrel = ctrl
            .scene
            .world
            .get::<agent_scene::spatial_scene::AgentCarrel>(ctrl.active_carrel.unwrap())
            .unwrap();
        assert_eq!(carrel.beat_count, beats, "{case}");
    }
}

/// Two turns: a write, then an edit of the written file.
fn two_turn_session() -> AgentSession {
    let mut s = Stream::new("staged_sess", "/work");
    s.prompt("p0", 1, "Turn 0 prompt")
        .write("t1", 1, "a.rs", "hello\n")
        .prompt("p1", 2, "Turn 1 prompt")
        .edit("t2", 2, "a.rs", ("hello", "world"), "world\n", json!({
            "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-hello", "+world"]
        }));
    s.session()
}

#[test]
fn test_stage_agent_session_creates_controller_and_navigates() {
    let session = two_turn_session();
    let rev_engine = RevisionEngine::for_session(&session);
    let staged = crate::staging::stage_agent_session(None, &[], session, rev_engine);
    let mut ctrl = staged.controller.expect("a controller");
    assert!(ctrl.active_carrel.is_some());

    // Navigation checks: carrel starts at latest beat (4/4)
    let prev_msg = ctrl.carrel_prev().unwrap();
    assert!(prev_msg.contains("beat 3/4"), "{prev_msg}");
    let next_msg = ctrl.carrel_next().unwrap();
    assert!(next_msg.contains("beat 4/4"), "{next_msg}");
    let jump_msg = ctrl.carrel_set_turn(1).unwrap();
    assert!(jump_msg.contains("jump to turn 2/2"), "{jump_msg}");
}

#[test]
fn test_stage_agent_session_formats_and_populates_text() {
    let mut s = Stream::new("text_sess", "/work");
    s.prompt("p0", 1, "Plan refactor for rendering")
        .think(
            "k0",
            1,
            "We should first inspect the scene graph and then apply deltas.",
        )
        .say(
            "s0",
            1,
            "I will inspect the workspace and begin the refactor.",
        )
        .write(
            "t1",
            1,
            "main.rs",
            "fn main() {\n    println!(\"hello\");\n}\n",
        )
        .prompt("p1", 2, "Change greeting to hello world")
        .edit(
            "t2",
            2,
            "main.rs",
            ("hello", "hello world"),
            "fn main() {\n    println!(\"hello world\");\n}\n",
            json!({
                "oldStart": 2, "oldLines": 1, "newStart": 2, "newLines": 1,
                "lines": ["-    println!(\"hello\");", "+    println!(\"hello world\");"]
            }),
        );
    let session = s.session();
    let rev_engine = RevisionEngine::for_session(&session);
    let staged = crate::staging::stage_agent_session(None, &[], session, rev_engine);
    // Groups allocated for: identity(0) + Turn0(1) + Turn1(2) + Rev0(3) + Rev1(4)
    assert!(staged.groups.len() >= 5);
}

/// The Carrel stages one item per text block, so the Derived field (the
/// default) derives each glyph's y/z from its item where the staged
/// (absolute) positions put it: the card blocks (each at its group's origin)
/// and the stack labels (each at its stack's position, in its own group
/// since that day; they shared group 0 before, which no single item can
/// describe).
#[test]
fn derived_positions_match_the_staged_ones() {
    use glyph_field::Transcode;

    let mut s = Stream::new("derived_sess", "/work");
    s.prompt("p0", 1, "Create two files")
        .say("s1", 1, "Writing src/main.rs.")
        .write(
            "t1",
            1,
            "src/main.rs",
            "fn main() {\n    println!(\"hello\");\n}\n",
        )
        .say("s2", 1, "Writing README.md.")
        .write("t2", 1, "README.md", "# Title\n\nSome prose, é and ✓.\n");
    let session = s.session();
    let rev_engine = RevisionEngine::for_session(&session);

    let staged = crate::staging::stage_agent_session(
        Some(glyph_text::atlas::default_trie_ref()),
        &[],
        session,
        rev_engine,
    );
    // The item table and the group → item map, as the scene builds them from
    // the view registry (`GlyphScene::new`).
    let items = &staged.views.item_table();
    let item_of_group = staged.views.item_of_group_rows(staged.groups.len());
    let instances = staged.instances.instances();
    assert!(!instances.is_empty(), "the session staged glyphs");
    // One item per block, no padding (until the view registry, 2026-10-11,
    // the table had one row per GROUP, so a group id could be read as an
    // item): row 0 and every group that holds no block have none.
    assert_eq!(items.len(), staged.views.len(), "one item per view");
    assert!(
        items.len() < staged.groups.len(),
        "{} items for {} group rows: the table is padded again",
        items.len(),
        staged.groups.len()
    );
    let item_groups: Vec<u32> = items.iter().map(|p| p.group).collect();
    let transcode = glyph_field_derived::upload::DerivedTranscode {
        item_params: items,
        item_of_group: &item_of_group,
        no_items: false,
    };

    let mut off_origin_groups = std::collections::BTreeSet::new();
    let mut rows_below_origin = 0usize;
    for (i, inst) in instances.iter().enumerate() {
        let mut slot = std::mem::MaybeUninit::<glyph_field_derived::DerivedSlot>::uninit();
        // SAFETY: `slot` is valid for one write of a DerivedSlot.
        let slot = unsafe {
            transcode.transcode(inst, slot.as_mut_ptr());
            slot.assume_init()
        };
        let item = glyph_field_derived::item_of(slot.item_and_group) as usize;
        let [y, z] =
            glyph_field_derived::derive_yz(slot.row, slot.wrap_segment() as u32, &items[item]);
        assert_eq!(
            slot.x.to_bits(),
            inst.pos[0].to_bits(),
            "glyph {i}: x is stored as staged"
        );
        assert_eq!(
            (y.to_bits(), z.to_bits()),
            (inst.pos[1].to_bits(), inst.pos[2].to_bits()),
            "glyph {i} (group {}, row {}): derived y/z ({y}, {z}) vs staged ({}, {})",
            inst.group_id,
            inst.row,
            inst.pos[1],
            inst.pos[2]
        );
        assert_eq!(
            glyph_field_derived::resolve_group(slot.item_and_group, &item_groups, &[0]),
            inst.group_id,
            "glyph {i}: drawn with the group its block was staged in"
        );
        if items[item].origin_y != 0.0 || items[item].origin_z != 0.0 {
            off_origin_groups.insert(inst.group_id);
        }
        rows_below_origin += usize::from(inst.pos[1] < 0.0 && items[item].origin_y == 0.0);
    }
    // Not vacuous: the card blocks have rows below their origin, and both
    // stack labels sit off it, each in a group (and item) of its own.
    assert!(
        rows_below_origin > 0,
        "no card glyph below its block's first row"
    );
    assert_eq!(
        off_origin_groups.len(),
        2,
        "one off-origin group per stack label: {off_origin_groups:?}"
    );
}
