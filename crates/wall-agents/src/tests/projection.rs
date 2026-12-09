//! Projections of the bus's view onto the wall: the snapshot is a straight copy of the bus's
//! facts; work, clocks and offers.

use agent_manager_core::{AgentRow, DecisionRow, SessionRow, TaskRow};

use super::*;
use crate::projection::{
    local_clock_hhmm, local_sessions, project_agent_offers, view_to_bus_snapshot,
    view_to_fleet_work,
};

#[test]
fn local_clock_is_an_hh_mm_of_this_machines_zone() {
    // Every zone's offset from UTC is a multiple of 15 minutes, so the minutes agree
    // with UTC's to that step whatever zone the test runs in.
    for secs in [
        0u64,
        1_795_000_000,
        1_795_000_000 + 59,
        1_795_003_540,
        4_102_444_800,
    ] {
        let got = local_clock_hhmm(secs);
        let (h, m) = got.split_once(':').expect("HH:MM");
        let (h, m): (u64, u64) = (h.parse().unwrap(), m.parse().unwrap());
        assert!(got.len() == 5 && h < 24 && m < 60, "{got}");
        assert_eq!((m + 60 - (secs / 60) % 60) % 15, 0, "{got} at {secs}");
    }
}

#[test]
fn fleet_work_projection_maps_task_and_decision_rows_and_owner_fallback() {
    let view = View {
        at: "2026-12-05T09:00:00Z".to_string(),
        host: "host-a".to_string(),
        tasks_host: "hub".to_string(),
        tasks: vec![
            TaskRow {
                id: "hub-t31".to_string(),
                title: "Shared fleet base".to_string(),
                state: "in_progress".to_string(),
                priority: 2,
                owner: "lead@host-a".to_string(),
                source: "glyph3d-rs".to_string(),
                updated_at: "2026-12-05T08:50:00Z".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "hub-t9".to_string(),
                title: "GPU team chips".to_string(),
                state: "review".to_string(),
                priority: 1,
                owner: String::new(),
                claim_agent: "wall-ui".to_string(),
                claim_host: "host-a".to_string(),
                source: "glyph3d-rs".to_string(),
                blocked_reason: "needs t31".to_string(),
                blocked_by_decision: true,
                updated_at: "2026-12-05T08:55:00Z".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "hub-t7".to_string(),
                title: "Feed swap".to_string(),
                state: "landed".to_string(),
                priority: 2,
                owner: "lead@host-a".to_string(),
                source: "glyph3d-rs".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "hub-t99".to_string(),
                title: "Unclaimed open task".to_string(),
                state: "open".to_string(),
                priority: 3,
                claim_agent: "orphan-without-host".to_string(),
                claim_host: String::new(),
                ..TaskRow::default()
            },
        ],
        decisions: vec![
            DecisionRow {
                id: "hub-d17".to_string(),
                item_id: "hub-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Topbar badge stale rule?".to_string(),
                status: "open".to_string(),
                ..DecisionRow::default()
            },
            DecisionRow {
                id: "hub-d10".to_string(),
                item_id: String::new(),
                kind: "install".to_string(),
                blocking: false,
                question: "Install now?".to_string(),
                status: "answered".to_string(),
                ..DecisionRow::default()
            },
        ],
        ..View::default()
    };

    let work = view_to_fleet_work(&view, true, false);
    assert_eq!(work.tasks_host, "hub");
    assert!(work.known);
    assert!(!work.stale);
    assert_eq!(work.tasks.len(), 4);
    assert_eq!(work.tasks[1].owner, "wall-ui@host-a");
    assert!(work.tasks[1].blocked_by_decision);
    assert_eq!(work.tasks[1].blocked_reason, "needs t31");
    assert_eq!(
        work.tasks[3].owner, "",
        "claim_agent without claim_host must yield \"\", never a bare name"
    );

    let open_ids: Vec<&str> = work
        .open_tasks()
        .into_iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(open_ids, vec!["hub-t31", "hub-t9", "hub-t99"]);

    let by_owner = work.open_tasks_by_owner();
    assert_eq!(by_owner.len(), 2);
    assert_eq!(
        by_owner["lead@host-a"]
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["hub-t31"]
    );
    assert_eq!(
        by_owner["wall-ui@host-a"]
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["hub-t9"]
    );

    let open_dec = work.open_decisions();
    assert_eq!(open_dec.len(), 1);
    assert_eq!(open_dec[0].id, "hub-d17");
    assert_eq!(open_dec[0].item_id, "hub-t8");
    assert!(open_dec[0].blocking);
}

/// The snapshot copies the bus's facts as served (status, end reason, namespace, session,
/// model): the wall no longer normalizes departed rows, namespaces or session ids itself.
/// Agents sort oldest first; hosts the filter drops are gone; unreachable hosts say so.
#[test]
fn the_snapshot_copies_the_bus_facts_and_applies_only_the_host_filter() {
    let mut worker = agent_row("worker", "waiting");
    worker.tool = "Bash".into();
    worker.tool_input = r#"{"command":"cargo test"}"#.into();
    worker.transcript_size = 4096;
    worker.transcript_mtime = "2026-12-04T10:01:02.5Z".into();
    worker.model = "claude-opus-5-5".into();
    worker.created_at = "2026-12-04T10:00:00Z".into();
    let departed = AgentRow {
        name: "old".into(),
        backend: "agy".into(),
        status: "ended".into(),
        end_reason: "gone".into(),
        namespace: "agents".into(),
        live: false,
        ended_at: "2026-12-04T11:00:00Z".into(),
        created_at: "2026-12-04T09:00:00Z".into(),
        ..AgentRow::default()
    };
    let mut local = host_view("laptop-2", vec![worker, departed]);
    local.data.dir = "/s/local".into();
    let mut far_agent = agent_row("far-agent", "idle");
    far_agent.created_at = "2026-12-04T10:30:00Z".into();
    let mut far = host_view("far", vec![far_agent]);
    far.reachable = false;
    far.error = "far didn't answer".into();
    let other = host_view("other", vec![agent_row("nope", "idle")]);
    let view = view_of("laptop-2", vec![local, far, other]);

    let offers = project_agent_offers(&view);
    let snap = view_to_bus_snapshot(&view, &HostFilter::Only(vec!["far".into()]), &offers);
    assert_eq!(snap.host.as_deref(), Some("laptop-2"));
    assert_eq!(snap.dirs, ["/s/local"]);
    let names: Vec<&str> = snap.agents.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        ["old", "worker", "far-agent"],
        "oldest first; `other` filtered"
    );
    let old = &snap.agents[0];
    assert_eq!(
        (old.status.as_deref(), old.end_reason.as_deref(), old.live),
        (Some("ended"), Some("gone"), false),
        "departed rows as the bus resolved them"
    );
    assert_eq!(old.ended_at, "2026-12-04T11:00:00Z");
    let w = &snap.agents[1];
    assert_eq!(w.host.as_deref(), Some("laptop-2"));
    assert_eq!(w.namespace.as_deref(), Some("agents"));
    assert_eq!(w.session_id.as_deref(), Some("sess-worker"));
    assert_eq!(w.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(w.tool_input.as_deref(), Some(r#"{"command":"cargo test"}"#));
    assert_eq!(w.transcript_size, Some(4096));
    assert_eq!(w.transcript_mtime, Some(1_796_378_462_500));
    assert_eq!(w.status_at.as_deref(), Some(STATUS_AT));
    assert!(w.offers.as_ref().is_some_and(|o| o.approve.ready));
    let f = &snap.agents[2];
    assert!(!f.host_reachable);
    assert_eq!(f.host_error.as_deref(), Some("far didn't answer"));
    assert_eq!(
        snap.unreachable_hosts
            .iter()
            .map(|u| u.host.as_str())
            .collect::<Vec<_>>(),
        ["far"]
    );
}

/// This host's tracked sessions become Agent View sessions; untracked ones and other hosts'
/// don't.
#[test]
fn local_sessions_are_this_hosts_tracked_sessions() {
    let mut local = host_view("laptop-2", Vec::new());
    local.sessions = vec![
        SessionRow {
            session_id: "s-1".into(),
            harness: "claude".into(),
            size: 10,
            agent: "coder".into(),
            parent_session: "s-0".into(),
            ..SessionRow::default()
        },
        SessionRow {
            session_id: "s-untracked".into(),
            untracked: true,
            ..SessionRow::default()
        },
    ];
    let mut far = host_view("far", Vec::new());
    far.sessions = vec![SessionRow {
        session_id: "s-far".into(),
        ..SessionRow::default()
    }];
    let sessions = local_sessions(&view_of("laptop-2", vec![local, far]));
    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!((s.session_id.as_str(), s.size), ("s-1", 10));
    assert_eq!(
        s.workgroup
            .as_ref()
            .map(|w| (w.name.as_str(), w.host.as_deref())),
        Some(("coder", Some("laptop-2")))
    );
    assert_eq!(
        s.parent_session.as_ref().map(|p| p.session_id.as_str()),
        Some("s-0")
    );
}
