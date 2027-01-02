//! Unit tests for `decide_control_flow`, per-output commit/meta/Wayland damage routing,
//! hidden Scene3D suspension, and multi-output DPI scale isolation, plus shared two-output
//! frame-test fixtures.

use glyph_wm::{OutputId, SplitPlacement, SurfaceId, WindowId, WmAction, WorkspaceId};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use term_session::TermInfo;
use winit::event_loop::ControlFlow;

use super::decide_control_flow;
use crate::app::StageApp;
use crate::providers::terminal::TerminalProvider;
use crate::providers::HostProvider;

pub(super) fn two_output_app(
    dir: &Path,
) -> (StageApp, OutputId, WorkspaceId, OutputId, WorkspaceId) {
    let mut app = crate::app::control::tests::test_app(dir);
    // Disable spawn/camera animations so layout settles immediately on the settle tick
    // without needing multi-frame easing.
    app.live_config.anim.enabled = false;
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let (out_b, ws_b1) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));
    app.drain_wm_effects();
    (app, out_a, ws_a1, out_b, ws_b1)
}

pub(super) fn open_waiting_terminal_on(
    app: &mut StageApp,
    ws: WorkspaceId,
    id: &str,
    title: &str,
    split: SplitPlacement,
    focus: bool,
) -> (WindowId, SurfaceId) {
    let sid = app.alloc_surface_id();
    let target = app.terms.local.clone();
    let mut provider = TerminalProvider::waiting(
        sid,
        target,
        id.to_owned(),
        Some(title.to_owned()),
        "ready",
        crate::providers::terminal::DEFAULT_CELL_SIZE,
    );
    provider.set_home_namespace(true);
    app.register_provider_window_split(
        HostProvider::Terminal(Box::new(provider)),
        Some(ws),
        split,
        focus,
    )
    .expect("open terminal window")
}

pub(super) fn settle_and_clear_redraws(
    app: &mut StageApp,
    out_a: OutputId,
    out_b: OutputId,
    t: Instant,
) {
    app.drain_wm_effects();
    let _ = app.tick_frame(t);
    let _ = app.tick_frame(t + Duration::from_millis(1));
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);
}

#[test]
fn control_flow_uses_wait_until_only_for_timers_and_never_enters_poll() {
    let now = Instant::now();
    let slot = now + Duration::from_nanos(8_333_333); // 120 Hz TimerPaced slot

    let flow = decide_control_flow(now, 0, Some(slot));
    assert_eq!(flow, ControlFlow::WaitUntil(slot));
    assert_ne!(flow, ControlFlow::Poll);

    // 2 ms GPU callback drain preempts a later timer slot.
    assert_eq!(
        decide_control_flow(now, 1, Some(slot)),
        ControlFlow::WaitUntil(now + Duration::from_millis(2))
    );

    // No timer pending (WaylandFrame, DisplayLink, or idle) -> ControlFlow::Wait (0 Hz).
    assert_eq!(decide_control_flow(now, 0, None), ControlFlow::Wait);
}

#[test]
fn per_output_terminal_commit_damages_only_owning_output_and_hidden_commits_damage_none() {
    let dir = crate::app::control::tests::private_dir("per-output-damage");
    let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("second workspace on output A");

    // Visible terminal + stacked sibling turned into tabbed column on Output A (WS A1).
    let (win_a_vis, sid_a_vis) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "term-a-vis",
        "a-vis",
        SplitPlacement::Default,
        true,
    );
    let (win_a_tab, sid_a_tab) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "term-a-tab",
        "a-tab",
        SplitPlacement::Horizontal,
        false,
    );
    // Make the column tabbed with `win_a_vis` active and `win_a_tab` an inactive tab.
    app.wm.dispatch(WmAction::FocusWindow(win_a_vis));
    app.wm.dispatch(WmAction::ToggleTabbed);
    assert!(
        app.wm.window_shown(win_a_vis) && !app.wm.window_shown(win_a_tab),
        "win_a_vis must be shown and win_a_tab must be hidden behind the active tab"
    );

    // Hidden terminal on inactive workspace WS A2 of Output A.
    let (win_a_hidden_ws, sid_a_hidden_ws) = open_waiting_terminal_on(
        &mut app,
        ws_a2,
        "term-a-ws2",
        "a-ws2",
        SplitPlacement::Default,
        false,
    );
    assert!(!app.wm.window_shown(win_a_hidden_ws));

    // Visible terminal on Output B (WS B1).
    let (win_b_vis, sid_b_vis) = open_waiting_terminal_on(
        &mut app,
        ws_b1,
        "term-b-vis",
        "b-vis",
        SplitPlacement::Default,
        false,
    );
    assert!(app.wm.window_shown(win_b_vis));

    let t0 = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, t0);
    assert!(!app.screens.needs_redraw(out_a) && !app.screens.needs_redraw(out_b));

    // 1. Content commit on Output A's visible terminal marks ONLY Output A dirty.
    let req_a0 = app.screens.redraw_requests(out_a);
    let req_b0 = app.screens.redraw_requests(out_b);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.wait("frame-1");
    }
    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(5));
    assert_eq!(
        flow,
        ControlFlow::Wait,
        "terminal commit must stay idle 0Hz"
    );
    assert!(
        app.screens.needs_redraw(out_a),
        "Output A must be marked dirty for its visible terminal commit"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_a0 + 1);
    assert!(
        !app.screens.needs_redraw(out_b),
        "Output B must stay clean when only Output A's terminal commits"
    );
    assert_eq!(app.screens.redraw_requests(out_b), req_b0);
    app.screens.clear_redraw(out_a);

    // 2. Content commit on inactive-workspace terminal marks ZERO outputs dirty.
    let req_a1 = app.screens.redraw_requests(out_a);
    let req_b1 = app.screens.redraw_requests(out_b);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_hidden_ws) {
        t.wait("ws2-output");
    }
    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(10));
    assert_eq!(flow, ControlFlow::Wait);
    assert!(
        !app.screens.needs_redraw(out_a),
        "inactive-workspace terminal commit must not wake Output A"
    );
    assert!(
        !app.screens.needs_redraw(out_b),
        "inactive-workspace terminal commit must not wake Output B"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_a1);
    assert_eq!(app.screens.redraw_requests(out_b), req_b1);

    // 3. Content commit on inactive-tab terminal marks ZERO outputs dirty.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_tab) {
        t.wait("inactive-tab-output");
    }
    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(15));
    assert_eq!(flow, ControlFlow::Wait);
    assert!(
        !app.screens.needs_redraw(out_a),
        "inactive-tab terminal commit must not wake Output A"
    );
    assert!(
        !app.screens.needs_redraw(out_b),
        "inactive-tab terminal commit must not wake Output B"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_a1);
    assert_eq!(app.screens.redraw_requests(out_b), req_b1);

    // 4. Content commit on Output B's visible terminal marks ONLY Output B dirty.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_vis) {
        t.wait("out-b-frame");
    }
    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(20));
    assert_eq!(flow, ControlFlow::Wait);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(app.screens.needs_redraw(out_b));
    assert_eq!(app.screens.redraw_requests(out_a), req_a1);
    assert_eq!(app.screens.redraw_requests(out_b), req_b1 + 1);
}

#[test]
fn update_meta_marks_only_outputs_displaying_title_or_urgency() {
    use crate::providers::WaylandSurfaceProvider;
    use glyph_wayland::{ClientId, SurfaceKey, WaylandEvent};

    let dir = crate::app::control::tests::private_dir("update-meta-per-output");
    let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("second workspace on A");

    // Tabbed column on Output A: active tab + inactive sibling tab.
    let (win_a_vis, sid_a_vis) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "term-a-vis",
        "alpha",
        SplitPlacement::Default,
        true,
    );
    let (win_a_tab, sid_a_tab) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "term-a-tab",
        "beta",
        SplitPlacement::Horizontal,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a_vis));
    app.wm.dispatch(WmAction::ToggleTabbed);

    // Unlisted terminal on Output A's inactive workspace WS A2.
    let (_win_a_ws2, sid_a_ws2) = open_waiting_terminal_on(
        &mut app,
        ws_a2,
        "term-a-ws2",
        "ws2",
        SplitPlacement::Default,
        false,
    );

    // Non-terminal (Wayland) window on Output A (WS A1).
    let wl_sid = app.alloc_surface_id();
    let wl_key = SurfaceKey {
        client: ClientId(9),
        object_id: 1,
    };
    let wl_provider = WaylandSurfaceProvider::new(
        wl_sid,
        wl_key,
        99,
        "Browser".into(),
        "browser".into(),
        Instant::now(),
    );
    let (_wl_win, _) = app
        .register_provider_window_split(
            HostProvider::Wayland(Box::new(wl_provider)),
            Some(ws_a1),
            SplitPlacement::Default,
            false,
        )
        .expect("wayland window on A");

    // Focused terminal on Output B.
    let (win_b_foc, sid_b_foc) = open_waiting_terminal_on(
        &mut app,
        ws_b1,
        "term-b-foc",
        "b-shell",
        SplitPlacement::Default,
        true,
    );
    assert_eq!(app.wm.seat.keyboard_focus, Some(win_b_foc));
    assert!(app.wm.window_shown(win_a_vis) && !app.wm.window_shown(win_a_tab));

    let mut now = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, now);

    // === Case 1: Dock collapsed (no dock footer or lists on either output) ===
    app.dock_for_mut(out_a).unwrap().toggle_collapsed();
    app.dock_for_mut(out_b).unwrap().toggle_collapsed();
    assert!(app.dock_config_for(out_a).collapsed);
    assert!(app.dock_config_for(out_b).collapsed);
    app.sync_dock_layers_all();
    now += Duration::from_millis(5);
    settle_and_clear_redraws(&mut app, out_a, out_b, now);

    // 1a. Unfocused visible terminal on A changes title -> ONLY Output A redraws.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.push_meta_update_for_test(Some("alpha-2".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        !app.screens.needs_redraw(out_b),
        "collapsed dock on B must not wake for A's title change"
    );
    app.screens.clear_redraw(out_a);

    // 1b. Inactive-workspace terminal on A changes title -> ZERO outputs redraw.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_ws2) {
        t.push_meta_update_for_test(Some("ws2-renamed".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!app.screens.needs_redraw(out_b));

    // 1c. Inactive tab sibling on A changes title -> Output A DOES redraw (active tab's
    //     titlebar tab-strip displays sibling titles!), Output B stays clean.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_tab) {
        t.push_meta_update_for_test(Some("beta-2".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(
        app.screens.needs_redraw(out_a),
        "active tab strip on A must redraw when an inactive sibling tab renames"
    );
    assert!(!app.screens.needs_redraw(out_b));
    app.screens.clear_redraw(out_a);

    // 1d. Focused terminal on B changes title while dock collapsed -> ONLY Output B redraws.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
        t.push_meta_update_for_test(Some("b-shell-2".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(app.screens.needs_redraw(out_b));
    app.screens.clear_redraw(out_b);

    // === Case 2: Dock expanded on Workspace tab ===
    app.dock_for_mut(out_a).unwrap().toggle_collapsed();
    app.dock_for_mut(out_b).unwrap().toggle_collapsed();
    assert!(!app.dock_config_for(out_a).collapsed);
    assert!(!app.dock_config_for(out_b).collapsed);
    app.sync_dock_layers_all();
    now += Duration::from_millis(5);
    settle_and_clear_redraws(&mut app, out_a, out_b, now);

    // 2a. Focused terminal on B changes title -> BOTH A and B redraw (expanded dock footer
    //     on every output renders `focused_title`).
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
        t.push_meta_update_for_test(Some("b-shell-3".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(
        app.screens.needs_redraw(out_a),
        "expanded dock footer on A shows focused window's title"
    );
    assert!(app.screens.needs_redraw(out_b));
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);

    // 2b. Unfocused non-terminal (Wayland) window on A changes title -> ONLY Output A
    //     redraws (`OTHER WINDOWS` lists per-output non-terminal windows only).
    if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&wl_sid) {
        w.handle_wayland_event(WaylandEvent::ToplevelTitle {
            surface: wl_key,
            title: "Browser — Docs".into(),
        });
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        !app.screens.needs_redraw(out_b),
        "Output B's dock does not list Output A's non-terminal windows"
    );
    app.screens.clear_redraw(out_a);

    // 2c. Unfocused unlisted terminal on A changes title -> BOTH A and B redraw because
    //     cross-output dock `GROUPS` falls back to `win.title` when not in `terms.snapshot`.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.push_meta_update_for_test(Some("alpha-unlisted".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        app.screens.needs_redraw(out_b),
        "unlisted terminal row in B's expanded GROUPS dock displays win.title"
    );
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);

    // 2d. Once `term-a-vis` IS listed in `terms.snapshot` (the steady-state live case),
    //     its `GROUPS` row renders `TermInfo.label/title`, NOT `win.title`, so an OSC title
    //     change on unfocused `term-a-vis` redraws ONLY Output A (titlebar), NOT Output B!
    let mut snap = term_session::Snapshot {
        version: app.terms.dir.snapshot_version(),
        ..Default::default()
    };
    let listed_info: TermInfo = serde_json::from_value(serde_json::json!({
        "id": "term-a-vis",
        "handle": 1,
        "pid": 42,
        "argv": ["zsh"],
        "cwd": "/tmp",
        "cols": 80,
        "rows": 24,
        "title": "listed-title",
        "label": "",
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 1, "attach": 0, "watch": 0 }
    }))
    .expect("TermInfo JSON");
    snap.namespaces.insert(
        app.terms.local.clone(),
        term_session::NsState::Live(vec![listed_info]),
    );
    app.terms.set_snapshot_for_test(snap);
    // Keep `sync_terminals` quiet on the waiting test providers during this check.
    for &sid in &[sid_a_vis, sid_a_tab, sid_a_ws2, sid_b_foc] {
        app.terms.pending_agent_spawns.insert(sid);
    }
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.push_meta_update_for_test(Some("alpha-listed-osc".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        !app.screens.needs_redraw(out_b),
        "listed unfocused terminal OSC title does not change B's dock GROUPS row"
    );
    app.screens.clear_redraw(out_a);

    // 2e. Urgent flag change on unfocused terminal on A -> BOTH A and B redraw (`GROUPS`
    //     highlights `window.urgent` on expanded Workspace docks).
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.push_meta_update_for_test(None, Some(true));
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        app.screens.needs_redraw(out_b),
        "expanded GROUPS dock on B renders terminal urgency border"
    );
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);

    // 2f. Collapse the terminal's machine section in dock -> urgent toggle on A redraws
    //     ONLY Output A (titlebar / minimap / A's workspace pill), leaving B clean.
    let term_host = match &app.terms.local {
        term_session::Target::BusStream { host, .. } => host.clone(),
        _ => app
            .local_host_name()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "local".to_owned()),
    };
    app.dock_for_mut(out_b)
        .unwrap()
        .toggle_machine_collapsed(&term_host);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a_vis) {
        t.push_meta_update_for_test(None, Some(false));
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(
        !app.screens.needs_redraw(out_b),
        "folded machine in B's GROUPS dock hides terminal urgency row"
    );
    app.screens.clear_redraw(out_a);
    app.dock_for_mut(out_b)
        .unwrap()
        .toggle_machine_collapsed(&term_host);

    // 2g. Focused terminal title change on B MUST still redraw A for the dock footer.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_b_foc) {
        t.push_meta_update_for_test(Some("b-shell-footer".into()), None);
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(
        app.screens.needs_redraw(out_a),
        "expanded dock footer on A must redraw for focused title on B"
    );
    assert!(app.screens.needs_redraw(out_b));
}

#[test]
fn wayland_frame_request_damages_only_owning_visible_output() {
    use crate::providers::WaylandSurfaceProvider;
    use glyph_wayland::{ClientId, SurfaceKey, WaylandEvent};

    let dir = crate::app::control::tests::private_dir("wl-per-output");
    let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("second workspace on A");

    let sid_vis = app.alloc_surface_id();
    let key_vis = SurfaceKey {
        client: ClientId(1),
        object_id: 10,
    };
    let p_vis = WaylandSurfaceProvider::new(
        sid_vis,
        key_vis,
        101,
        "wl-vis".into(),
        "app".into(),
        Instant::now(),
    );
    app.register_provider_window_split(
        HostProvider::Wayland(Box::new(p_vis)),
        Some(ws_a1),
        SplitPlacement::Default,
        true,
    )
    .expect("visible wayland");

    let sid_hid = app.alloc_surface_id();
    let key_hid = SurfaceKey {
        client: ClientId(1),
        object_id: 11,
    };
    let p_hid = WaylandSurfaceProvider::new(
        sid_hid,
        key_hid,
        102,
        "wl-hid".into(),
        "app".into(),
        Instant::now(),
    );
    app.register_provider_window_split(
        HostProvider::Wayland(Box::new(p_hid)),
        Some(ws_a2),
        SplitPlacement::Default,
        false,
    )
    .expect("hidden wayland");

    let mut now = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, now);

    // Visible Wayland surface requests a frame -> ONLY Output A marked dirty.
    if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&sid_vis) {
        w.handle_wayland_event(WaylandEvent::FrameRequested { surface: key_vis });
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(app.screens.needs_redraw(out_a));
    assert!(!app.screens.needs_redraw(out_b));
    app.screens.clear_redraw(out_a);

    // Hidden-workspace Wayland surface requests a frame -> ZERO outputs marked dirty.
    if let Some(HostProvider::Wayland(w)) = app.providers.get_mut(&sid_hid) {
        w.handle_wayland_event(WaylandEvent::FrameRequested { surface: key_hid });
    }
    now += Duration::from_millis(5);
    let _ = app.tick_frame(now);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!app.screens.needs_redraw(out_b));
}

#[test]
fn hidden_scene3d_workspace_switch_suspends_and_reveal_redraws() {
    let dir = crate::app::control::tests::private_dir("scene3d-vis-sync");
    let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("second workspace on out_a");

    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let (scene, counts) =
        crate::providers::Scene3DProvider::new_spy_for_test(sid, tex, "Spy3D", (640, 480));
    app.register_provider_window_split(
        HostProvider::Scene3D(Box::new(scene)),
        Some(ws_a1),
        SplitPlacement::Default,
        true,
    )
    .expect("register Scene3D window");

    let mut clock = Instant::now();
    let _ = app.tick_frame(clock);
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    let before_hide = *counts.lock().unwrap();
    assert!(
        before_hide.0 >= 1 && before_hide.1 >= 1,
        "visible Scene3D must tick and animate: {before_hide:?}"
    );

    // Switch away to ws_a2: Scene3D receives Visibility(false) and stops ticking/animating.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    if let Some(HostProvider::Scene3D(s)) = app.providers.get(&sid) {
        assert!(
            !s.is_visible(),
            "Scene3D on inactive workspace must be hidden"
        );
    }
    let at_hide = *counts.lock().unwrap();
    for _ in 0..4 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
    }
    assert_eq!(
        *counts.lock().unwrap(),
        at_hide,
        "hidden Scene3D must not run tick/animate across subsequent frames"
    );

    // Switch back to ws_a1: Scene3D receives Visibility(true), resumes ticking, and marks redraw.
    app.screens.clear_redraw(out_a);
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
    app.drain_wm_effects();
    if let Some(HostProvider::Scene3D(s)) = app.providers.get(&sid) {
        assert!(s.is_visible(), "revealed Scene3D must be visible again");
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    let after_reveal = *counts.lock().unwrap();
    assert!(
        after_reveal.0 > at_hide.0 && after_reveal.1 > at_hide.1,
        "revealed Scene3D must resume tick/animate: before={at_hide:?} after={after_reveal:?}"
    );
    assert!(
        app.screens.needs_redraw(out_a),
        "revealed Scene3D commit must mark owning output for redraw"
    );
}

#[test]
fn multi_output_resize_isolates_dpi_and_window_move_updates_scale() {
    let dir = crate::app::control::tests::private_dir("multi-output-dpi");
    let (mut app, out_a, ws_a1, _out_b, ws_b1) = two_output_app(&dir.0);

    // Mount one Scene3D on Output A and one Scene3D on Output B.
    let sid_a = app.alloc_surface_id();
    let tex_a = app.alloc_texture_id();
    let (scene_a, _) =
        crate::providers::Scene3DProvider::new_spy_for_test(sid_a, tex_a, "SceneA", (640, 480));
    let (win_a, _) = app
        .register_provider_window_split(
            HostProvider::Scene3D(Box::new(scene_a)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register SceneA on out_a");

    let sid_b = app.alloc_surface_id();
    let tex_b = app.alloc_texture_id();
    let (scene_b, _) =
        crate::providers::Scene3DProvider::new_spy_for_test(sid_b, tex_b, "SceneB", (640, 480));
    let _win_b = app
        .register_provider_window_split(
            HostProvider::Scene3D(Box::new(scene_b)),
            Some(ws_b1),
            SplitPlacement::Default,
            true,
        )
        .expect("register SceneB on out_b");

    let scale_of = |app: &StageApp, sid: SurfaceId| -> f32 {
        match app.providers.get(&sid) {
            Some(HostProvider::Scene3D(s)) => s.scale_factor(),
            _ => panic!("expected Scene3D provider for {sid:?}"),
        }
    };
    let desired_of = |app: &StageApp, sid: SurfaceId| -> (u32, u32) {
        match app.providers.get(&sid) {
            Some(HostProvider::Scene3D(s)) => s.desired_px(),
            _ => panic!("expected Scene3D provider for {sid:?}"),
        }
    };

    // 1. Resize Output A to 2.0x Retina (physical 2560x1600 -> logical 1280x800, scale-only
    //    branch with unchanged logical size): ONLY Provider A gets 2.0; Provider B stays 1.0!
    app.on_output_resized_for_test(out_a, (2560, 1600), Some(2.0));
    assert_eq!(scale_of(&app, sid_a), 2.0);
    assert_eq!(
        scale_of(&app, sid_b),
        1.0,
        "scale change on output A must NEVER overwrite provider scale on output B"
    );
    let desired_a_at_2x = desired_of(&app, sid_a);

    // 2. Full logical+scale resize on Output A (physical 2800x1800 @ 2.0x): Provider B still 1.0!
    app.on_output_resized_for_test(out_a, (2800, 1800), Some(2.0));
    assert_eq!(scale_of(&app, sid_a), 2.0);
    assert_eq!(
        scale_of(&app, sid_b),
        1.0,
        "full resize on output A must NEVER overwrite provider scale on output B"
    );

    // 3. Move Window A from Output A (2.0x) to Output B (1.0x): Provider A's scale updates to 1.0!
    app.wm.dispatch(WmAction::DropWindow {
        window: win_a,
        workspace: ws_b1,
        local_x: 100.0,
        local_y: 100.0,
    });
    app.drain_wm_effects();
    assert_eq!(
        scale_of(&app, sid_a),
        1.0,
        "moving window from 2x output A to 1x output B must update its provider scale to 1.0"
    );
    assert_eq!(scale_of(&app, sid_b), 1.0);
    assert!(
        desired_of(&app, sid_a).0 < desired_a_at_2x.0,
        "moving 2x Scene3D to 1x output must downscale desired_px"
    );

    // 4. Move Window A back to Output A (2.0x): Provider A's scale returns to 2.0!
    app.wm.dispatch(WmAction::DropWindow {
        window: win_a,
        workspace: ws_a1,
        local_x: 100.0,
        local_y: 100.0,
    });
    app.drain_wm_effects();
    assert_eq!(
        scale_of(&app, sid_a),
        2.0,
        "moving window back to 2x output A must restore its provider scale to 2.0"
    );
    assert_eq!(scale_of(&app, sid_b), 1.0);
}

#[test]
fn update_meta_app_id_updates_wm_window_and_marks_output_for_desk_stream() {
    use std::os::unix::net::UnixStream;

    let dir = crate::app::control::tests::private_dir("update-meta-app-id");
    let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);

    let (ctrl_client, _ctrl_peer) = UnixStream::pair().expect("ctrl socket pair");
    let (data_client, _data_peer) = UnixStream::pair().expect("data socket pair");
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let media = crate::media::RemoteMediaProvider::from_split_streams(
        sid,
        tex,
        ctrl_client,
        data_client,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.v1".to_owned(),
        Some("Remote Desk".to_owned()),
        Arc::new(|| {}),
    )
    .expect("create RemoteMediaProvider");
    let (win_id, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register RemoteMediaProvider window");

    assert_eq!(
        app.wm.windows[&win_id].app_id, "glyph.remote-media",
        "initial app_id starts as glyph.remote-media before Hello"
    );

    // Drain initial Register and clear redraw so we observe the Hello app_id update cleanly.
    let clock = Instant::now();
    let _ = app.tick_frame(clock);
    app.screens.clear_redraw(out_a);

    // Simulate PairedControlMsg::Hello promoting app_id -> "glyph.desk".
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_meta_app_id_for_test("glyph.desk".to_owned());
    }
    let _ = app.tick_frame(clock + Duration::from_millis(16));

    assert_eq!(
        app.wm.windows[&win_id].app_id, "glyph.desk",
        "UpdateMeta.app_id must update WmState::Window.app_id so stagectl tree and DockCacheKey stay in sync"
    );
    assert!(
        app.screens.needs_redraw(out_a),
        "app_id promotion on shown window must mark owning output dirty for titlebar/dock redraw"
    );
}

/// A desk stream whose peer hangs up keeps its pane open in-place showing a disconnected card;
/// the HUD notice and the diagnostics ring must also say why. A pane Stage closes itself must
/// disappear quietly without recording an error.
#[test]
fn desk_stream_that_ends_on_its_own_says_why_and_a_user_close_does_not() {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    let dir = crate::app::control::tests::private_dir("desk-close-reason");
    let (mut app, _out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);
    let open = |app: &mut StageApp, cap: &str| {
        let (ctrl, ctrl_peer) = UnixStream::pair().expect("ctrl socket pair");
        let (data, data_peer) = UnixStream::pair().expect("data socket pair");
        let (woke_tx, woke_rx) = mpsc::channel();
        let (sid, tex) = (app.alloc_surface_id(), app.alloc_texture_id());
        let media = crate::media::RemoteMediaProvider::from_split_streams(
            sid,
            tex,
            ctrl,
            data,
            Box::new(glyph_media::RawBgraCodec::new()),
            format!("media:peer/{cap}"),
            None,
            Arc::new(move || {
                let _ = woke_tx.send(());
            }),
        )
        .expect("create RemoteMediaProvider");
        let (win, _) = app
            .register_provider_window_split(
                HostProvider::RemoteMedia(Box::new(media)),
                Some(ws_a1),
                SplitPlacement::Default,
                true,
            )
            .expect("register window");
        (win, sid, ctrl_peer, data_peer, woke_rx)
    };

    // Stage closes the pane: nothing to report.
    let (win, sid, _ctrl_peer, _data_peer, _woke) = open(&mut app, "stage.desk.screen/v1");
    assert!(app.wm.close_window(win));
    app.drain_wm_effects();
    assert!(!app.providers.contains_key(&sid), "the pane is gone");
    let _ = app.drain_remote_stream_events();
    assert_eq!(app.diagnostics.notice(), None);

    // The peer goes away before a frame: the reader threads wake Stage, which reports it and keeps
    // the pane open in-place in disconnected state instead of silently closing it.
    let (win2, sid2, ctrl_peer, data_peer, woke) = open(&mut app, "stage.desk.virtual/v1");
    drop(ctrl_peer);
    drop(data_peer);
    woke.recv_timeout(Duration::from_secs(5))
        .expect("a hangup must wake Stage");
    let _ = app.drain_remote_stream_events();
    let _ = app.poll_providers(0.016);
    assert!(
        app.wm.windows.contains_key(&win2),
        "unexpected disconnect must keep the pane open in-place"
    );
    match app.providers.get(&sid2) {
        Some(HostProvider::RemoteMedia(m)) => {
            assert!(m.is_disconnected());
            assert!(!m.is_open());
        }
        _ => panic!("expected disconnected RemoteMediaProvider at {sid2:?}"),
    }
    let (label, _) = app
        .diagnostics
        .notice()
        .expect("a notice names the failure");
    assert_eq!(label, "VIRT ERR");
    let why = app.diagnostics.last_error().expect("recorded error");
    assert!(
        why.starts_with("media:peer/stage.desk.virtual/v1 closed: ")
            && why.contains("channel lost")
            && why.ends_with("(before the first frame)"),
        "unhelpful reason: {why}"
    );
}

#[test]
fn desk_stream_host_close_reason_keeps_pane_in_place_and_supports_reconnect_and_close() {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use agent_dp_wire::{write_data_frame, DataFrame};
    use glyph_media::wire::{
        encode_gop_stream_new, read_ctrl_msg, write_ctrl_msg, GopStreamHeader, PairedControlMsg,
    };
    use glyph_media::{
        CodecId, EncodedUnit, MediaColorInfo, UnitFlags, MEDIA_STREAM_KIND_GOP, MEDIA_WIRE_VERSION,
    };
    use glyph_port::{Modifiers, MouseButton, SurfaceInput, SurfaceProvider as _};

    use crate::media::disconnected_ui::{MEDIA_CLOSE_HIT_ID, MEDIA_RECONNECT_HIT_ID};

    let dir = crate::app::control::tests::private_dir("desk-disconnected-reconnect");
    let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);

    let (ctrl, mut ctrl_peer) = UnixStream::pair().expect("ctrl pair");
    let (data, mut data_peer) = UnixStream::pair().expect("data pair");
    let (woke_tx, woke_rx) = mpsc::channel();
    let (sid, tex) = (app.alloc_surface_id(), app.alloc_texture_id());
    let mut media = crate::media::RemoteMediaProvider::from_split_streams(
        sid,
        tex,
        ctrl,
        data,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.screen/v1".to_owned(),
        Some("peer desktop".to_owned()),
        Arc::new(move || {
            let _ = woke_tx.send(());
        }),
    )
    .expect("create RemoteMediaProvider");
    media.set_remote_host("peer".to_owned());
    media.set_reconnect_target("peer".to_owned(), "stage.desk.screen/v1".to_owned());
    let (win_id, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register window");

    let clock = Instant::now();
    let _ = app.tick_frame(clock);

    // Deliver one valid raw frame so `last_good_gop > 0` and a presented texture exists.
    let mut raw_payload = Vec::with_capacity(4 + 4 * 4 * 4);
    raw_payload.extend_from_slice(&4u16.to_le_bytes());
    raw_payload.extend_from_slice(&4u16.to_le_bytes());
    raw_payload.extend_from_slice(&[0x80u8; 4 * 4 * 4]);
    let gop_frame = encode_gop_stream_new(
        GopStreamHeader {
            version: MEDIA_WIRE_VERSION,
            kind: MEDIA_STREAM_KIND_GOP,
            session_id: 1,
            gop_id: 1,
            codec_id: CodecId::Raw,
            color_info: MediaColorInfo::Srgb,
            width: 4,
            height: 4,
        },
        &EncodedUnit {
            codec_id: CodecId::Raw,
            gop_id: 1,
            frame_seq: 1,
            pts_us: 1,
            flags: UnitFlags::IDR,
            payload: raw_payload,
        },
    )
    .expect("encode gop");
    write_data_frame(&mut data_peer, &DataFrame::StreamNew(gop_frame)).expect("write frame");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let _ = app.drain_remote_stream_events();
        if let Some(HostProvider::RemoteMedia(m)) = app.providers.get_mut(&sid) {
            if let Some(frame) = m.take_pixel_frame() {
                m.mark_cpu_presented(&frame);
                break;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if woke_rx.recv_timeout(remaining).is_err() {
            break;
        }
    }
    assert!(
        app.providers[&sid]
            .as_provider()
            .external_texture()
            .is_some(),
        "live stream must present a video texture before disconnect"
    );

    // Host sends structured Close reason (PipeWire output drop) and closes sockets.
    let host_err = "PipeWire capture error (monitor 0): no more input formats";
    write_ctrl_msg(
        &mut ctrl_peer,
        &PairedControlMsg::close_with_reason(Some(host_err.to_owned())),
    )
    .expect("write Close");
    drop(ctrl_peer);
    drop(data_peer);

    let deadline2 = Instant::now() + Duration::from_secs(2);
    let mut disconnected = false;
    while Instant::now() < deadline2 {
        let _ = app.tick_frame(clock + Duration::from_millis(16));
        if matches!(
            app.providers.get(&sid),
            Some(HostProvider::RemoteMedia(m))
                if m.is_disconnected()
                    && m.disconnected_reason().is_some_and(|r| r.contains(host_err))
        ) {
            disconnected = true;
            break;
        }
        let remaining = deadline2.saturating_duration_since(Instant::now());
        if woke_rx.recv_timeout(remaining).is_err() {
            break;
        }
    }
    assert!(
        disconnected,
        "pane must enter disconnected state with host error"
    );
    assert_eq!(app.wm.window_workspace.get(&win_id), Some(&ws_a1));
    assert!(
        app.providers[&sid]
            .as_provider()
            .external_texture()
            .is_none(),
        "disconnected pane must clear stale video texture"
    );
    let (notice_tag, _) = app.diagnostics.notice().expect("DESK ERR notice");
    assert_eq!(notice_tag, "DESK ERR");
    assert!(
        app.diagnostics
            .last_error()
            .is_some_and(|e| e.contains(host_err)),
        "diagnostics must retain the host's structured close reason"
    );

    // Preparing base windows renders the native glyph-ui disconnected card in-place.
    let prepared = app.prepare_base_windows(out_a);
    let pw = prepared
        .iter()
        .find(|p| p.id == win_id)
        .expect("disconnected window stays prepared on out_a");
    assert!(pw.texture.is_none());
    let dl = pw
        .ui_draw_list
        .as_ref()
        .expect("disconnected window must render UiDrawList card");
    let card_text: String = dl
        .texts
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(card_text.contains("DISCONNECTED"));
    assert!(card_text.contains(host_err));
    assert!(dl.hit_boxes.iter().any(|h| h.id == MEDIA_RECONNECT_HIT_ID));
    let close_hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == MEDIA_CLOSE_HIT_ID)
        .expect("Close hitbox")
        .clone();

    // In-place reconnect replaces the provider on the EXACT same WindowId + SurfaceId + workspace
    // and immediately sends Configure with the pane's preserved geometry to the new peer.
    let (new_ctrl, mut new_ctrl_peer) = UnixStream::pair().expect("new ctrl pair");
    let (new_data, _new_data_peer) = UnixStream::pair().expect("new data pair");
    new_ctrl_peer
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    assert!(app.reconnect_remote_media_surface_with_opener(sid, move || Ok((new_ctrl, new_data))));
    assert_eq!(app.wm.window_workspace.get(&win_id), Some(&ws_a1));
    assert_eq!(app.wm.surface_window.get(&sid), Some(&win_id));
    match app.providers.get(&sid) {
        Some(HostProvider::RemoteMedia(m)) => {
            assert!(m.is_open());
            assert!(!m.is_disconnected());
            assert!(m.disconnected_ui_draw_list().is_none());
        }
        _ => panic!("expected live RemoteMediaProvider after reconnect"),
    }
    let first_ctrl = read_ctrl_msg(&mut new_ctrl_peer).expect("reconnected Configure");
    assert!(
        matches!(first_ctrl, PairedControlMsg::Configure { width, height, .. } if width > 0 && height > 0),
        "reconnected peer must receive preserved Configure, got {first_ctrl:?}"
    );
    // Replacement provider must not emit a duplicate Register.
    let poll_msgs = app
        .providers
        .get_mut(&sid)
        .expect("provider")
        .as_provider_mut()
        .poll(0.016);
    assert!(
        poll_msgs
            .iter()
            .all(|m| !matches!(m, glyph_port::SurfaceMessage::Register { .. })),
        "in-place reconnect must not emit duplicate SurfaceMessage::Register"
    );

    // Focused in-place reconnect must replay Focus(true) so RemoteModifiers synthesizes held
    // modifiers on Scroll (e.g. Ctrl+wheel) immediately without cycling focus away and back.
    assert_eq!(app.wm.seat.keyboard_focus, Some(win_id));
    let _ = app.route_surface_events(vec![(
        sid,
        SurfaceInput::Scroll {
            dx: 0.0,
            dy: 1.0,
            x: 100.0,
            y: 100.0,
            mods: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        },
    )]);
    let mut saw_ctrl_press_before_scroll = false;
    for _ in 0..6 {
        match read_ctrl_msg(&mut new_ctrl_peer) {
            Ok(PairedControlMsg::Input {
                event:
                    SurfaceInput::Key {
                        key, pressed: true, ..
                    },
            }) if key == "Control" => {
                saw_ctrl_press_before_scroll = true;
            }
            Ok(PairedControlMsg::Input {
                event: SurfaceInput::Scroll { .. },
            }) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        saw_ctrl_press_before_scroll,
        "reconnected focused pane must carry Focus(true) so RemoteModifiers syncs Ctrl on Scroll"
    );

    // Disconnect again, render the card, and click the Close pill to destroy the pane cleanly.
    write_ctrl_msg(&mut new_ctrl_peer, &PairedControlMsg::close()).expect("close 2");
    drop(new_ctrl_peer);
    let deadline3 = Instant::now() + Duration::from_secs(2);
    let mut disconnected2 = false;
    while Instant::now() < deadline3 {
        let _ = app.tick_frame(clock + Duration::from_millis(32));
        if matches!(
            app.providers.get(&sid),
            Some(HostProvider::RemoteMedia(m)) if m.is_disconnected()
        ) {
            disconnected2 = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        disconnected2,
        "second disconnect must enter disconnected state before clicking Close"
    );
    let _ = app.prepare_base_windows(out_a);
    let close_x = close_hb.rect[0] + close_hb.rect[2] * 0.5;
    let close_y = close_hb.rect[1] + close_hb.rect[3] * 0.5;
    assert!(app.route_surface_events(vec![(
        sid,
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: close_x,
            y: close_y,
            mods: Modifiers::default(),
        },
    )]));
    assert!(!app.wm.windows.contains_key(&win_id));
    assert!(!app.providers.contains_key(&sid));
}

#[test]
fn disconnected_desk_pane_enter_reconnect_error_and_ephemeral_sibling_behavior() {
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    use glyph_media::wire::{write_ctrl_msg, PairedControlMsg};
    use glyph_port::{Modifiers, SurfaceInput};

    use crate::media::disconnected_ui::{MEDIA_CLOSE_HIT_ID, MEDIA_RECONNECT_HIT_ID};

    let dir = crate::app::control::tests::private_dir("desk-enter-and-sibling");
    let (mut app, out_a, ws_a1, _out_b, _ws_b1) = two_output_app(&dir.0);

    // 1. Primary reconnectable pane: pressing Enter with no data.sock updates card error in-place.
    let (ctrl, mut ctrl_peer) = UnixStream::pair().expect("ctrl pair");
    let (data, data_peer) = UnixStream::pair().expect("data pair");
    let (woke_tx, woke_rx) = mpsc::channel();
    let (sid, tex) = (app.alloc_surface_id(), app.alloc_texture_id());
    let mut primary = crate::media::RemoteMediaProvider::from_split_streams(
        sid,
        tex,
        ctrl,
        data,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.screen/v1".to_owned(),
        Some("peer desktop".to_owned()),
        Arc::new(move || {
            let _ = woke_tx.send(());
        }),
    )
    .expect("primary");
    primary.set_remote_host("peer".to_owned());
    primary.set_reconnect_target("peer".to_owned(), "stage.desk.screen/v1".to_owned());
    let (win_id, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(primary)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register primary");

    let clock = Instant::now();
    let _ = app.tick_frame(clock);
    write_ctrl_msg(&mut ctrl_peer, &PairedControlMsg::close()).expect("close primary");
    drop(ctrl_peer);
    drop(data_peer);
    woke_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("disconnect wake");
    let _ = app.tick_frame(clock + Duration::from_millis(16));
    let _ = app.prepare_base_windows(out_a);

    assert_eq!(app.wm.seat.keyboard_focus, Some(win_id));
    assert!(app.route_focused_key_input(
        out_a,
        SurfaceInput::Key {
            key: "Enter".to_owned(),
            code: Some("Enter".to_owned()),
            text: None,
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        },
    ));
    assert!(
        app.wm.windows.contains_key(&win_id),
        "failed reconnect setup must keep pane open in-place"
    );
    match app.providers.get(&sid) {
        Some(HostProvider::RemoteMedia(m)) => {
            assert!(
                m.disconnected_reason()
                    .is_some_and(|r| r.contains("data_socket")),
                "card must surface reconnect failure reason, got {:?}",
                m.disconnected_reason()
            );
        }
        _ => panic!("expected primary provider"),
    }

    // 2. Ephemeral sibling monitor pane (no reconnect_target): omits Reconnect, keeps Close.
    let (s_ctrl, mut s_ctrl_peer) = UnixStream::pair().expect("sibling ctrl");
    let (s_data, s_data_peer) = UnixStream::pair().expect("sibling data");
    let (s_tx, s_rx) = mpsc::channel();
    let (s_sid, s_tex) = (app.alloc_surface_id(), app.alloc_texture_id());
    let mut sibling = crate::media::RemoteMediaProvider::from_split_streams(
        s_sid,
        s_tex,
        s_ctrl,
        s_data,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:peer/stage.desk.mon.42.1/v1".to_owned(),
        Some("peer monitor 2".to_owned()),
        Arc::new(move || {
            let _ = s_tx.send(());
        }),
    )
    .expect("sibling");
    sibling.set_remote_host("peer".to_owned());
    let (s_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(sibling)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register sibling");
    let _ = app.tick_frame(clock + Duration::from_millis(32));
    write_ctrl_msg(&mut s_ctrl_peer, &PairedControlMsg::close()).expect("close sibling");
    drop(s_ctrl_peer);
    drop(s_data_peer);
    s_rx.recv_timeout(Duration::from_secs(2))
        .expect("sibling disconnect wake");
    let _ = app.tick_frame(clock + Duration::from_millis(48));

    let prepared = app.prepare_base_windows(out_a);
    let spw = prepared
        .iter()
        .find(|p| p.id == s_win)
        .expect("sibling prepared");
    let sdl = spw.ui_draw_list.as_ref().expect("sibling card");
    assert!(
        !sdl.hit_boxes.iter().any(|h| h.id == MEDIA_RECONNECT_HIT_ID),
        "ephemeral sibling monitor must omit Reconnect button"
    );
    assert!(sdl.hit_boxes.iter().any(|h| h.id == MEDIA_CLOSE_HIT_ID));

    // 3. A disconnected sibling belonging to a different host must survive when `"peer"` reconnects.
    let (o_ctrl, mut o_ctrl_peer) = UnixStream::pair().expect("other sibling ctrl");
    let (o_data, o_data_peer) = UnixStream::pair().expect("other sibling data");
    let (o_tx, o_rx) = mpsc::channel();
    let (o_sid, o_tex) = (app.alloc_surface_id(), app.alloc_texture_id());
    let mut other_sibling = crate::media::RemoteMediaProvider::from_split_streams(
        o_sid,
        o_tex,
        o_ctrl,
        o_data,
        Box::new(glyph_media::RawBgraCodec::new()),
        "media:other-host/stage.desk.mon.77.1/v1".to_owned(),
        Some("other-host monitor 2".to_owned()),
        Arc::new(move || {
            let _ = o_tx.send(());
        }),
    )
    .expect("other sibling");
    other_sibling.set_remote_host("other-host".to_owned());
    let (o_win, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(other_sibling)),
            Some(ws_a1),
            SplitPlacement::Default,
            false,
        )
        .expect("register other sibling");
    let _ = app.tick_frame(clock + Duration::from_millis(64));
    write_ctrl_msg(&mut o_ctrl_peer, &PairedControlMsg::close()).expect("close other sibling");
    drop(o_ctrl_peer);
    drop(o_data_peer);
    o_rx.recv_timeout(Duration::from_secs(2))
        .expect("other sibling disconnect wake");
    let _ = app.tick_frame(clock + Duration::from_millis(80));
    assert!(app.wm.windows.contains_key(&o_win));

    // Reconnecting `"peer"`'s primary desk pane must close `"peer"`'s dead sibling card so
    // siblings never pile up across reconnects, while leaving `"other-host"`'s pane untouched.
    let (rec_ctrl, _rec_ctrl_peer) = UnixStream::pair().expect("rec ctrl");
    let (rec_data, _rec_data_peer) = UnixStream::pair().expect("rec data");
    assert!(app.reconnect_remote_media_surface_with_opener(sid, move || Ok((rec_ctrl, rec_data))));
    assert!(
        !app.wm.windows.contains_key(&s_win) && !app.providers.contains_key(&s_sid),
        "primary reconnect must clean up disconnected sibling monitor panes for the same host"
    );
    assert!(
        app.wm.windows.contains_key(&o_win) && app.providers.contains_key(&o_sid),
        "primary reconnect must not close sibling panes belonging to other hosts"
    );
}
