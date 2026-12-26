//! Unit tests for live guest HUD hit-testing, [`glyph_live_api::HostSnapshot`] population,
//! Phase 2 micro-drain IPC/caps, Phase 3 deferred effects, and terminal/agent live syscalls.

use glyph_live_api::LiveEffect;
use term_session::{NsState, Snapshot, Target};

use super::live_reconcile::MAX_SPAWN_TERMINALS_PER_RECONCILE;
use super::tests_dock::fake_term;
use super::*;
use crate::app::control::tests::{private_dir, test_app};
use crate::app::output::{OutputState, RenderedLiveHudCard};
use crate::fleet_spawn::{
    validate_local_cwd as validate_safe_cwd, validate_spawn_agent_args, PendingAgentSpawn,
};

#[test]
fn live_hud_hit_resolves_card_local_hit_boxes_and_applies_effects() {
    let dir = private_dir("live-hud-hit");
    let mut app = test_app(&dir.0);
    let out_id = *app
        .wm
        .outputs
        .keys()
        .next()
        .expect("test_app has one output");
    let mut dl = UiDrawList::new(240.0, 100.0);
    dl.hit_boxes.push(glyph_ui::UiHitBox {
        id: "widen".to_owned(),
        rect: [10.0, 50.0, 100.0, 30.0],
    });
    let hud_ids = OutputHudIds {
        dock: LayerSurfaceId(1),
        minimap: LayerSurfaceId(2),
    };
    let mut out_state = OutputState::new(hud_ids);
    out_state.live_hud_cards.push(RenderedLiveHudCard {
        name: "arc_stage".to_owned(),
        layer_id: LayerSurfaceId(0x4C49_5645_0000_0001),
        rect: Rect2D::new(100.0, 20.0, 240.0, 100.0),
        draw_list: Arc::new(dl),
    });
    app.outputs.insert(out_id, out_state);

    // Inside button -> returns (module_name, hit_id).
    assert_eq!(
        app.live_hud_hit(out_id, Vec2::new(140.0, 85.0)),
        Some(("arc_stage".to_owned(), "widen".to_owned()))
    );
    // Inside card body outside buttons -> empty hit_id (still captures click over world).
    assert_eq!(
        app.live_hud_hit(out_id, Vec2::new(105.0, 25.0)),
        Some(("arc_stage".to_owned(), String::new()))
    );
    // Outside card -> None.
    assert_eq!(app.live_hud_hit(out_id, Vec2::new(50.0, 50.0)), None);

    // Applying bounded LiveEffects mutates notice, dock & projection cleanly.
    let before_proj = app.wm.projection;
    let before_dock = app.dock_config_for(out_id).collapsed;
    let summary = app.apply_live_effects(vec![
        LiveEffect::Notice {
            label: "arc widened".to_owned(),
            color: [0.3, 0.8, 0.9, 1.0],
        },
        LiveEffect::TogglePerspective,
        LiveEffect::ToggleDock,
    ]);
    assert_eq!(summary.applied_effects, 3);
    assert_eq!(summary.passes, 1);
    assert!(!summary.capped);
    assert_eq!(
        app.status_bar_notice(),
        Some(("arc widened".to_owned(), [0.3, 0.8, 0.9, 1.0]))
    );
    assert_ne!(app.wm.projection, before_proj);
    assert_ne!(app.dock_config_for(out_id).collapsed, before_dock);

    // Live guest HUD layer IDs are tagged so render_output excludes them from WM hit regions
    // (preventing guest hit IDs such as `close:7` from reaching `parse_hud_hit_action`).
    assert!(StageApp::is_live_hud_layer(LayerSurfaceId(
        StageApp::LIVE_HUD_LAYER_BASE | 1
    )));
    assert!(!StageApp::is_live_hud_layer(LayerSurfaceId(1)));
    assert!(!StageApp::is_live_hud_layer(LayerSurfaceId(u64::MAX - 1)));
}

#[test]
fn spawn_agent_validation_enforces_strict_identifier_and_path_rules() {
    let dir = private_dir("spawn-agent-val");
    let dir_str = dir.0.to_string_lossy().into_owned();

    // Valid name + optional fields (cwd is canonicalized).
    let canonical_dir = std::fs::canonicalize(&dir.0).expect("canonical dir");
    let ok = validate_spawn_agent_args("worker-1", Some("agy"), Some("gemini-2.5"), Some(&dir_str))
        .expect("valid agent args");
    assert_eq!(ok.name, "worker-1");
    assert_eq!(ok.backend.as_deref(), Some("agy"));
    assert_eq!(ok.model.as_deref(), Some("gemini-2.5"));
    assert_eq!(ok.cwd.as_deref(), Some(canonical_dir.as_path()));

    // Reject shell metacharacters, uppercase, spaces, leading dashes, oversize names.
    for bad in [
        "",
        "-evil",
        "--flag",
        "BadUpper",
        "foo;rm -rf /",
        "foo$(id)",
        "foo`id`",
        "foo|bar",
        "foo&bar",
        "foo/bar",
        "foo bar",
        &"a".repeat(49),
    ] {
        assert!(
            validate_spawn_agent_args(bad, None, None, None).is_err(),
            "must reject agent name {bad:?}"
        );
    }

    // Reject bad backend, model, or nonexistent cwd.
    assert!(validate_spawn_agent_args("ok-1", Some("--evil"), None, None).is_err());
    assert!(validate_spawn_agent_args("ok-1", Some("agy;sh"), None, None).is_err());
    assert!(validate_spawn_agent_args("ok-1", None, Some("-flag"), None).is_err());
    assert!(validate_spawn_agent_args("ok-1", None, Some("m;sh"), None).is_err());
    assert!(validate_spawn_agent_args("ok-1", None, None, Some("/nonexistent/dir/xyz")).is_err());
    assert!(validate_spawn_agent_args("ok-1", None, None, Some("/tmp\0evil")).is_err());
}

#[test]
fn live_snapshot_exposes_termd_terminals_and_fleet_agents() {
    let dir = private_dir("live-snap-os");
    let mut app = test_app(&dir.0);
    let local = app.terms.local.clone();
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(local.clone(), NsState::Live(vec![fake_term("term-a")]))]
            .into_iter()
            .collect(),
    });
    let snap = app.build_live_snapshot(None, 0.016);
    assert_eq!(
        snap.local_terminal_group.as_str(),
        terminals::group_key(&local)
    );
    assert_eq!(snap.terminals.len(), 1);
    assert_eq!(snap.terminals[0].termd_id.as_str(), "term-a");
    assert!(snap.terminals[0].local);
    assert!(!snap.terminals[0].open);

    // SpawnTerminal effect opens a window immediately in WM (0-frame visibility in snapshot!).
    let before_wins = app.wm.windows.len();
    let sum = app.apply_live_effects(vec![LiveEffect::SpawnTerminal {
        title: Some("Studio Term".to_owned()),
        cwd: None,
        group: None,
    }]);
    assert_eq!(sum.applied_effects, 1);
    assert_eq!(app.wm.windows.len(), before_wins + 1);
    let post_snap = app.build_live_snapshot(None, 0.016);
    assert_eq!(post_snap.windows.len(), before_wins + 1);
    assert!(
        post_snap
            .terminals
            .iter()
            .any(|t| t.open && t.title.as_str() == "Studio Term"),
        "spawned terminal must be visible immediately in post-effect HostSnapshot"
    );
}

#[cfg(relax)]
#[test]
fn phase2_micro_drain_delivers_zero_frame_ipc_and_caps_ping_pong_cycles() {
    use super::live_reconcile::MAX_LIVE_RECONCILE_PASSES;
    use glyph_live_api::EVENT_HIT;

    let _guard = crate::live::runtime::lock_relax_test();
    let dir = private_dir("phase2-ipc");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    let _ = app.live.warm_up();

    // Program A sends IPC to Program B and toggles dock in the same event.
    let prog_a = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub fn on_event(h: Host<LiveCtx>) {
    if live::event_kind(h) == EVENT_IPC {
        let top = live::event_topic(h);
        if top.as_str() == "bounce" {
            live::send_message(h, "prog_b", "bounce", "from_a");
        }
        return;
    }
    live::toggle_dock(h);
    live::send_message(h, "prog_b", "greet", "from_a_same_frame");
}
"#;
    // Program B receives IPC, observes post-effect dock_collapsed immediately, stores message!
    let prog_b = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_IPC};
pub struct State { pub seen: String, pub saw_dock_collapsed: bool, pub bounces: u32 }
pub fn init() -> Box<State> {
    Box::new(State { seen: String::new(), saw_dock_collapsed: false, bounces: 0 })
}
pub fn on_event(st: &mut State, h: Host<LiveCtx>) {
    if live::event_kind(h) != EVENT_IPC { return; }
    let top = live::event_topic(h);
    let pay = live::event_payload(h);
    let snd = live::event_sender(h);
    if top.as_str() == "bounce" {
        st.bounces += 1;
        live::send_message(h, "prog_a", "bounce", "from_b");
        return;
    }
    st.seen = format!("{}:{}:{}", snd.as_str(), top.as_str(), pay.as_str());
    st.saw_dock_collapsed = live::dock_collapsed(h);
    live::reply(h, &format!("{}|dock={}", st.seen, st.saw_dock_collapsed));
}
pub fn hud(st: &State, h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 220.0, 48.0);
    live::canvas_text(h, 8.0, 10.0, &format!("{}|b={}", st.seen, st.bounces), 13.0, [1.0; 4]);
}
"#;
    assert!(app.live.load_or_replace("prog_a", prog_a).ok);
    assert!(app.live.load_or_replace("prog_b", prog_b).ok);
    assert!(!app.dock_config_for(out_id).collapsed);

    // Trigger prog_a -> Phase 2 toggles dock AND delivers IPC to prog_b in the SAME frame!
    let snap = app.build_live_snapshot(None, 0.0);
    let (fx, _) = app
        .live
        .dispatch_event("prog_a", EVENT_HIT, "host", "hit", "go", snap)
        .expect("prog_a hit");
    let sum = app.reconcile_live_effects(vec![("prog_a".to_owned(), fx)]);
    assert!(!sum.capped);
    assert_eq!(sum.ipc_delivered, 1);
    assert!(app.dock_config_for(out_id).collapsed);
    assert_eq!(
        sum.last_reply.as_deref(),
        Some("prog_a:greet:from_a_same_frame|dock=true"),
        "IPC recipient must observe post-effect dock state in the exact same reconcile!"
    );

    // Immediately check Phase 3 HUD output — 0-frame latency!
    let post_hud = app.live.run_huds(app.build_live_snapshot(None, 0.0));
    assert_eq!(
        post_hud.cards[0].draw_list.texts[0].text,
        "prog_a:greet:from_a_same_frame|b=0"
    );

    // Ping-pong cycle (A <-> B) MUST terminate cleanly at MAX_LIVE_RECONCILE_PASSES!
    let cycle_sum = app.reconcile_live_effects(vec![(
        "test".to_owned(),
        vec![LiveEffect::SendMessage {
            target: "prog_b".to_owned(),
            topic: "bounce".to_owned(),
            payload: "start".to_owned(),
        }],
    )]);
    assert!(
        cycle_sum.capped,
        "ping-pong IPC must hit the bounded pass cap"
    );
    assert_eq!(cycle_sum.passes, MAX_LIVE_RECONCILE_PASSES);
    assert!(cycle_sum.ipc_delivered <= MAX_LIVE_RECONCILE_PASSES);

    // SetProgramEnabled(false) withdraws prog_b's HUD immediately (automatic teardown),
    // and SetProgramEnabled(true) brings it back with preserved Inst state!
    let off = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
        name: "prog_b".to_owned(),
        enabled: false,
    }]);
    assert!(off.need_redraw);
    assert!(app
        .live
        .run_huds(app.build_live_snapshot(None, 0.0))
        .cards
        .is_empty());

    let on = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
        name: "prog_b".to_owned(),
        enabled: true,
    }]);
    assert!(on.need_redraw);
    let resumed = app.live.run_huds(app.build_live_snapshot(None, 0.0));
    assert_eq!(resumed.cards.len(), 1);
    assert!(
        resumed.cards[0].draw_list.texts[0]
            .text
            .starts_with("prog_a:greet:from_a_same_frame|b="),
        "Inst memory must survive disable/enable cycle: {}",
        resumed.cards[0].draw_list.texts[0].text
    );
}

#[cfg(relax)]
#[test]
fn phase3_render_effects_defer_safely_and_reconcile_on_next_tick() {
    let _guard = crate::live::runtime::lock_relax_test();
    let dir = private_dir("phase3-defer");
    let mut app = test_app(&dir.0);
    let _ = app.live.warm_up();
    let out_id = *app.wm.outputs.keys().next().expect("output");

    let defer_hud = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 160.0, 40.0);
    live::canvas_text(h, 8.0, 10.0, "DEFERRER", 13.0, [1.0; 4]);
    live::notice(h, "from-hud", [0.4, 0.9, 0.5, 1.0]);
}
"#;
    assert!(app.live.load_or_replace("defer_hud", defer_hud).ok);
    assert!(app.status_bar_notice().is_none());

    // Phase 3 presentation forward pass runs hud -> effect is queued, NOT applied mid-render!
    let _ = app.run_presentation_forward_pass(out_id);
    assert!(
        app.status_bar_notice().is_none(),
        "render-phase effect must defer instead of mutating mid-render"
    );
    assert!(
        !app.deferred_live_effects.is_empty(),
        "render-phase effect must be queued in deferred_live_effects"
    );
    assert!(app.live_wants_tick());

    // Next tick's Phase 2 drains and reconciles it cleanly!
    let batch = std::mem::take(&mut app.deferred_live_effects);
    let sum = app.reconcile_live_effects(batch);
    assert_eq!(sum.applied_effects, 1);
    assert_eq!(
        app.status_bar_notice(),
        Some(("from-hud".to_owned(), [0.4, 0.9, 0.5, 1.0]))
    );
}

#[test]
fn spawn_agent_degrades_when_fleet_disabled_and_enforces_caps() {
    let dir = private_dir("spawn-agent-caps");
    let mut app = test_app(&dir.0);
    assert!(!app.fleet.is_enabled());

    // With `FleetBridge::disabled()`, `SpawnAgent` degrades cleanly to a notice without
    // invoking the host `agent` binary, even when `GLYPH_NO_FLEET` is unset.
    let sum = app.apply_live_effects(vec![LiveEffect::SpawnAgent {
        name: "helper-one".to_owned(),
        backend: Some("agy".to_owned()),
        model: None,
        cwd: None,
    }]);
    assert_eq!(sum.applied_effects, 1);
    let (notice, _) = app.status_bar_notice().expect("fleet disabled notice");
    assert!(
        notice.contains("fleet off") && notice.contains("helper-one"),
        "unexpected notice: {notice}"
    );

    // Per-reconcile flood cap: submitting 4 `SpawnAgent` effects caps at 2.
    let burst = app.apply_live_effects(
        (0..4)
            .map(|i| LiveEffect::SpawnAgent {
                name: format!("burst-{i}"),
                backend: None,
                model: None,
                cwd: None,
            })
            .collect(),
    );
    assert_eq!(burst.applied_effects, 4);
    let (cap_notice, _) = app.status_bar_notice().expect("cap notice");
    assert!(
        cap_notice.contains("spawn_agent cap"),
        "expected spawn_agent cap notice, got: {cap_notice}"
    );

    // Per-app guest cap ignores user modal spawns and refuses a third concurrent guest spawn.
    app.pending_agent_spawns.insert(
        99,
        PendingAgentSpawn {
            surface_id: None,
            target: None,
            term_id: "agent-user-modal".into(),
            name: "user-modal".into(),
            host_label: "local".into(),
            is_live_guest: false,
        },
    );
    for ticket in 1..=2u64 {
        app.pending_agent_spawns.insert(
            ticket,
            PendingAgentSpawn {
                surface_id: None,
                target: None,
                term_id: format!("agent-busy-{ticket}"),
                name: format!("busy-{ticket}"),
                host_label: "local".into(),
                is_live_guest: true,
            },
        );
    }
    app.apply_live_spawn_agent("third-worker", Some("claude"), None, None);
    let (inflight_notice, _) = app.status_bar_notice().expect("in-flight cap notice");
    assert!(
        inflight_notice.contains("spawn_agent in-flight cap"),
        "expected in-flight cap notice, got: {inflight_notice}"
    );
    app.pending_agent_spawns.clear();
}

#[test]
fn terminal_syscalls_enforce_group_existence_local_only_cwd_parentdir_and_caps() {
    let dir = private_dir("term-syscall-hardening");
    let sub = dir.0.join("nested");
    std::fs::create_dir_all(&sub).expect("create nested dir");

    // `validate_safe_cwd` rejects `..` traversal even when it resolves to an existing dir.
    let traversal = format!("{}/..", sub.display());
    assert!(
        validate_safe_cwd(&traversal).is_err(),
        "must reject '..' parent-dir traversal"
    );
    assert_eq!(
        validate_safe_cwd(&sub.to_string_lossy()).expect("valid cwd"),
        std::fs::canonicalize(&sub).expect("canonical sub")
    );

    let mut app = test_app(&dir.0);
    let local = app.terms.local.clone();
    let sidecar = Target::namespace("sidecar");
    let remote = Target::bus_stream(dir.0.join("stream.sock"), "peer-box", "agents");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [
            (local.clone(), NsState::Live(vec![fake_term("real-1")])),
            (sidecar, NsState::Live(vec![fake_term("side-1")])),
            (remote, NsState::Live(vec![fake_term("rem-1")])),
        ]
        .into_iter()
        .collect(),
    });

    let baseline_wins = app.wm.windows.len();

    // FocusTerminal refuses bogus IDs, `/` injection, control chars, and unknown groups
    // WITHOUT creating orphan `"attaching"` windows!
    for (group, tid) in [
        ("", "nonexistent-id"),
        ("", "a/b"),
        ("", "bad\nid"),
        ("ghost-ns", "real-1"),
    ] {
        let _ = app.apply_live_effects(vec![LiveEffect::FocusTerminal {
            group: group.to_owned(),
            termd_id: tid.to_owned(),
        }]);
        assert_eq!(
            app.wm.windows.len(),
            baseline_wins,
            "FocusTerminal({group:?}, {tid:?}) must not open an orphan window"
        );
        let (msg, _) = app.status_bar_notice().expect("rejection notice");
        assert!(
            msg.starts_with("focus terminal rejected:"),
            "unexpected focus notice for ({group:?}, {tid:?}): {msg}"
        );
    }

    // FocusTerminal succeeds for an actually-listed hidden terminal.
    let _ = app.apply_live_effects(vec![LiveEffect::FocusTerminal {
        group: String::new(),
        termd_id: "real-1".to_owned(),
    }]);
    assert_eq!(app.wm.windows.len(), baseline_wins + 1);

    // SetTerminalLabel refuses bogus IDs, `/` injection, control chars, and unknown groups.
    for (group, tid) in [
        ("", "bogus-id"),
        ("", "grp/id"),
        ("", "id\0bad"),
        ("ghost-ns", "real-1"),
    ] {
        let _ = app.apply_live_effects(vec![LiveEffect::SetTerminalLabel {
            group: group.to_owned(),
            termd_id: tid.to_owned(),
            label: "Renamed".to_owned(),
        }]);
        let (msg, _) = app.status_bar_notice().expect("label rejection notice");
        assert!(
            msg.starts_with("label rejected:"),
            "unexpected label notice for ({group:?}, {tid:?}): {msg}"
        );
    }

    // SpawnTerminal refuses invented namespaces, remote `ns@host` groups, and `..` cwds.
    let before_spawn_refusals = app.wm.windows.len();
    for effect in [
        LiveEffect::SpawnTerminal {
            title: Some("Ghost".to_owned()),
            cwd: None,
            group: Some("ghost-ns".to_owned()),
        },
        LiveEffect::SpawnTerminal {
            title: Some("Remote".to_owned()),
            cwd: None,
            group: Some("agents@peer-box".to_owned()),
        },
        LiveEffect::SpawnTerminal {
            title: Some("Traversal".to_owned()),
            cwd: Some(traversal),
            group: None,
        },
    ] {
        let _ = app.apply_live_effects(vec![effect]);
        assert_eq!(
            app.wm.windows.len(),
            before_spawn_refusals,
            "disallowed SpawnTerminal must not open a window"
        );
    }

    // SpawnTerminal into an already-known local namespace + empty termd_id SetTerminalLabel
    // (the `os_launcher` idiom) still works seamlessly.
    let _ = app.apply_live_effects(vec![
        LiveEffect::SpawnTerminal {
            title: None,
            cwd: Some(sub.to_string_lossy().into_owned()),
            group: Some("sidecar".to_owned()),
        },
        LiveEffect::SetTerminalLabel {
            group: String::new(),
            termd_id: String::new(),
            label: "Sidecar Shell".to_owned(),
        },
    ]);
    assert_eq!(app.wm.windows.len(), before_spawn_refusals + 1);
    let focused = app.wm.seat.keyboard_focus.expect("focused spawned window");
    assert!(
        app.wm.windows[&focused].title.contains("Sidecar Shell"),
        "focused terminal title was {:?}",
        app.wm.windows[&focused].title
    );

    // Per-reconcile SpawnTerminal flood cap: 6 spawns in one reconcile open at most 4 windows!
    let before_burst = app.wm.windows.len();
    let _ = app.apply_live_effects(
        (0..6)
            .map(|i| LiveEffect::SpawnTerminal {
                title: Some(format!("Burst {i}")),
                cwd: None,
                group: None,
            })
            .collect(),
    );
    assert_eq!(
        app.wm.windows.len(),
        before_burst + MAX_SPAWN_TERMINALS_PER_RECONCILE,
        "SpawnTerminal must be capped at {MAX_SPAWN_TERMINALS_PER_RECONCILE} per reconcile"
    );
    let (cap_msg, _) = app.status_bar_notice().expect("spawn cap notice");
    assert!(
        cap_msg.contains("spawn_terminal cap"),
        "expected spawn_terminal cap notice, got: {cap_msg}"
    );
}

#[cfg(relax)]
#[test]
fn suspended_programs_skip_phase3_snapshot_and_teardown_cleanly() {
    use glyph_live_api::HookKind;

    let _guard = crate::live::runtime::lock_relax_test();
    let dir = private_dir("zero-cost-suspend");
    let mut app = test_app(&dir.0);
    let _ = app.live.warm_up();
    let out_id = *app.wm.outputs.keys().next().expect("output");

    let prog = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn arrange(h: Host<LiveCtx>) {
    live::request_tick(h);
}
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 12.0, 12.0, 180.0, 44.0);
    live::canvas_text(h, 8.0, 12.0, "ACTIVE", 13.0, [1.0; 4]);
    live::request_tick(h);
}
"#;
    let loaded = app.live.load_or_replace("suspend_me", prog);
    assert!(loaded.ok, "suspend_me load failed: {:?}", loaded.error);
    assert!(app.has_live_render_work());

    let (_, world_active, huds_active) = app.run_presentation_forward_pass(out_id);
    assert!(!world_active);
    assert!(
        huds_active
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)),
        "enabled program must emit a live HUD layer"
    );
    assert!(app.live_wants_tick());

    // Disable the program: `has_live_render_work()` becomes false (Phase 3 skips snapshot),
    // and automatic teardown clears HUD layers & tick requests cleanly in O(1).
    let _ = app.apply_live_effects(vec![LiveEffect::SetProgramEnabled {
        name: "suspend_me".to_owned(),
        enabled: false,
    }]);
    assert!(
        !app.has_live_render_work(),
        "disabled program must not trigger Phase 3 snapshot"
    );
    let (_, _, huds_disabled) = app.run_presentation_forward_pass(out_id);
    assert!(
        !huds_disabled
            .iter()
            .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)),
        "disabled program HUD must be torn down automatically"
    );
    assert!(!app.live_wants_tick());

    // Re-enable, then mute both render hooks (`arrange` + `hud`): still 0-cost suspended!
    let _ = app.apply_live_effects(vec![
        LiveEffect::SetProgramEnabled {
            name: "suspend_me".to_owned(),
            enabled: true,
        },
        LiveEffect::SetHookMuted {
            name: "suspend_me".to_owned(),
            hook: HookKind::Arrange,
            muted: true,
        },
        LiveEffect::SetHookMuted {
            name: "suspend_me".to_owned(),
            hook: HookKind::Hud,
            muted: true,
        },
    ]);
    assert!(
        !app.has_live_render_work(),
        "all render hooks muted must also skip Phase 3 snapshot"
    );
    let (_, _, huds_muted) = app.run_presentation_forward_pass(out_id);
    assert!(!huds_muted
        .iter()
        .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));
    assert!(!app.live_wants_tick());
}
