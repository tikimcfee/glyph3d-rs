//! Headless multi-output isolation, focus memory, modal anchoring, context-menu cross-output
//! move, and multi-output persistence tests for Stage Track C (`t677`).
//!
//! Zero wall-clock sleeps: all tests drive deterministic `StageApp` state directly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use glam::Vec2;
use glyph_port::{SurfaceMeta, SurfacePortResponse};
use glyph_ui::links::{LinkOrigin, LoadedViewerFile};
use glyph_ui::{DockSide, DockTab, DocumentMode};
use glyph_wm::{OutputId, SplitPlacement, SurfaceId, WindowId, WmAction};
use term_session::{NsState, Snapshot, TermInfo};
use winit::dpi::PhysicalPosition;
use winit::event::WindowEvent;

use super::control::tests::{private_dir, test_app};
use super::input::{ZoomAction, ZoomTargetKind};
use super::terminals::group_key;
use super::StageApp;
use crate::context_menu::{MenuAction, MenuTarget};
use crate::dock::DockConfig;
use crate::providers::{ExternalRingProvider, HostProvider};
use crate::state_store::{
    dedup_and_cap_saved_outputs, validate_restored_window_position, MonitorRect, SavedOutputState,
    MAX_RESTORED_OUTPUTS, STAGE_STATE_VERSION,
};

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).expect("read json file")).expect("valid json")
}

fn fake_term_info(id: &str, title: &str) -> TermInfo {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "handle": 1,
        "pid": 42,
        "argv": ["zsh"],
        "cwd": "/tmp",
        "cols": 80,
        "rows": 24,
        "title": title,
        "label": "",
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .expect("TermInfo")
}

fn setup_two_outputs(dir: &Path) -> (StageApp, OutputId, OutputId) {
    let mut app = test_app(dir);
    let out1 = *app.wm.outputs.keys().next().expect("primary output");
    if let Some(o1) = app.wm.outputs.get_mut(&out1) {
        o1.name = "output-1".to_owned();
    }
    app.install_output_hud_layers(out1);
    app.screens.register_test_camera(out1, (1280.0, 800.0));
    app.sync_and_snap_camera(out1);

    let (out2, _) = app.wm.add_output("output-2", (1280.0, 800.0), 1.0);
    app.screens.register_test_output(out2, (1280, 800));
    app.install_output_hud_layers(out2);
    app.screens.register_test_camera(out2, (1280.0, 800.0));
    app.sync_and_snap_camera(out2);
    app.next_output_index = 3;
    app.drain_wm_effects();
    app.booted = true;
    app.autosave.mark_saved();
    (app, out1, out2)
}

fn open_ring_window_on(app: &mut StageApp, out_id: OutputId, title: &str) -> (WindowId, SurfaceId) {
    let ws_id = app.wm.outputs[&out_id].active_workspace;
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let provider = ExternalRingProvider::new(
        sid,
        sid,
        tex,
        SurfaceMeta {
            title: title.to_owned(),
            app_id: "test.ring".to_owned(),
            ..SurfaceMeta::default()
        },
    );
    app.register_provider_window_split(
        HostProvider::ExternalRing(Box::new(provider)),
        Some(ws_id),
        SplitPlacement::Default,
        true,
    )
    .expect("open ring window")
}

fn take_ring_focus_events(app: &mut StageApp, sid: SurfaceId) -> Vec<bool> {
    match app.providers.get_mut(&sid) {
        Some(HostProvider::ExternalRing(r)) => r
            .take_responses()
            .into_iter()
            .filter_map(|resp| match resp {
                SurfacePortResponse::Focus { focused } => Some(focused),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn per_output_dock_isolation_across_config_tab_group_and_machine_folds() {
    let dir = private_dir("trkc-dock-isolation");
    let (mut app, out1, out2) = setup_two_outputs(&dir.0);

    let local = app.terms.local.clone();
    let local_key = group_key(&local);
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: BTreeMap::from([(local, NsState::Live(vec![fake_term_info("t1", "shell")]))]),
    });

    let wa1_before = app.wm.working_area(out1);
    let cfg1_before = app.dock_config_for(out1).clone();

    // Mutate Window 2's dock: flip side, widen, collapse, switch to Apps tab, fold group & machine.
    let mut cfg2 = app.dock_config_for(out2).clone();
    cfg2.side = DockSide::Right;
    cfg2.width = 340.0;
    cfg2.collapsed = true;
    cfg2.minimap_visible = false;
    {
        let dock2 = app.dock_for_mut(out2).expect("out2 dock");
        dock2.set_config(cfg2.clone());
        dock2.set_active_tab(DockTab::Apps);
        dock2.toggle_machine_collapsed("local");
    }
    app.sync_dock_layer_for_output(out2);
    app.toggle_group_fold(out2, &local_key);

    // Window 1 must remain 100% isolated in config, working area, active tab, and folds.
    assert_eq!(app.dock_config_for(out1), &cfg1_before);
    assert_eq!(app.wm.working_area(out1), wa1_before);
    assert_eq!(app.dock_for(out1).unwrap().active_tab(), DockTab::Workspace);
    assert_eq!(app.dock_for(out1).unwrap().group_fold(&local_key), None);
    assert!(!app.dock_for(out1).unwrap().is_machine_collapsed("local"));

    // Window 2 holds every independent customization and its own full working area while collapsed.
    assert_eq!(app.dock_config_for(out2), &cfg2);
    assert!(app.wm.working_area(out2).width > wa1_before.width + 200.0);
    assert_eq!(app.dock_for(out2).unwrap().active_tab(), DockTab::Apps);
    assert_eq!(
        app.dock_for(out2).unwrap().group_fold(&local_key),
        Some(true)
    );
    assert!(app.dock_for(out2).unwrap().is_machine_collapsed("local"));

    // Built group lists reflect each output's own folds independently.
    let entries1 = app.build_hidden_terminal_entries_for(Some(out1), Instant::now(), &[]);
    let grp1 = entries1
        .iter()
        .find(|e| e.termd_id == local_key)
        .expect("out1 group");
    assert_eq!(grp1.group, Some(false));

    let entries2 = app.build_hidden_terminal_entries_for(Some(out2), Instant::now(), &[]);
    let grp2 = entries2
        .iter()
        .find(|e| e.termd_id == local_key)
        .expect("out2 group");
    assert_eq!(grp2.group, Some(true));
}

#[test]
fn primary_vs_secondary_dock_persistence_and_live_config_reload_semantics() {
    let dir = private_dir("trkc-dock-persist");
    let config_path = dir.0.join("stage.json");
    let initial_cfg = br#"{"wm":{"gap":4.0}}"#;
    std::fs::write(&config_path, initial_cfg).expect("write stage.json");

    let (mut app, out1, out2) = setup_two_outputs(&dir.0);
    app.apply_watched_config_text(initial_cfg, true);
    app.autosave.mark_saved();

    // 1. Primary dock commit patches `stage.json`, updates `live_config.dock`, and does NOT dirty
    //    `state.json` (preserving single-output persistence contract).
    let mut primary_cfg = app.dock_config_for(out1).clone();
    primary_cfg.width = 280.0;
    app.dock_for_mut(out1)
        .unwrap()
        .set_config(primary_cfg.clone());
    app.commit_dock_config_for(out1);
    assert!(
        !app.autosave.is_dirty(),
        "primary dock commit must not dirty state.json"
    );
    assert_eq!(app.live_config.dock.width, 280.0);
    assert_eq!(read_json(&config_path)["dock"]["width"], 280.0);
    // Un-customized secondary still retains its own controller until live config changes.
    assert_eq!(app.dock_config_for(out2).width, DockConfig::default().width);

    // 2. Secondary dock commit does NOT mutate `live_config.dock` or write `stage.json`, and DOES
    //    dirty `state.json` so `SavedOutputState` persists.
    let stage_json_before = std::fs::read(&config_path).expect("read stage.json");
    let mut secondary_cfg = app.dock_config_for(out2).clone();
    secondary_cfg.side = DockSide::Right;
    secondary_cfg.width = 360.0;
    secondary_cfg.collapsed = true;
    app.dock_for_mut(out2)
        .unwrap()
        .set_config(secondary_cfg.clone());
    app.commit_dock_config_for(out2);
    assert!(
        app.autosave.is_dirty(),
        "secondary dock commit must dirty state.json"
    );
    assert_eq!(
        app.live_config.dock.width, 280.0,
        "secondary dock commit must never overwrite global live_config.dock"
    );
    assert_eq!(
        std::fs::read(&config_path).expect("read stage.json"),
        stage_json_before,
        "secondary dock commit must not write stage.json"
    );

    // 3. `apply_live_config_inner` with a changed default dock updates un-customized outputs
    //    (out1 matches `prev_default`) while leaving customized secondary `out2` untouched.
    let mut next_cfg = app.live_config.clone();
    next_cfg.dock.width = 300.0;
    app.apply_live_config_inner(next_cfg, false, false)
        .expect("apply live config");
    assert_eq!(
        app.dock_config_for(out1).width,
        300.0,
        "un-customized primary updates to new default dock"
    );
    assert_eq!(
        app.dock_config_for(out2),
        &secondary_cfg,
        "customized secondary stays untouched on default dock reload"
    );

    // 4. When Settings is anchored on customized `out2`, applying a dock edit DOES update `out2`.
    app.settings.open();
    app.modal_outputs.settings = Some(out2);
    let mut next_from_settings = app.live_config.clone();
    next_from_settings.dock.width = 310.0;
    app.apply_live_config_inner(next_from_settings, false, false)
        .expect("apply from settings on out2");
    assert_eq!(app.dock_config_for(out1).width, 310.0);
    assert_eq!(
        app.dock_config_for(out2).width,
        310.0,
        "settings owner output receives explicit Settings dock edits even when customized"
    );
}

#[test]
fn focus_gained_out_of_order_focus_lost_and_os_window_raising() {
    let dir = private_dir("trkc-focus-memory");
    let (mut app, out1, out2) = setup_two_outputs(&dir.0);

    let (w1, s1) = open_ring_window_on(&mut app, out1, "win-1");
    let (w2, s2) = open_ring_window_on(&mut app, out2, "win-2");
    app.drain_wm_effects();
    let _ = take_ring_focus_events(&mut app, s1);
    let _ = take_ring_focus_events(&mut app, s2);

    // Focus out1 -> keyboard focus restores w1.
    app.on_focus_gained(out1);
    assert_eq!(app.app_os_focused_output, Some(out1));
    assert_eq!(app.wm.seat.active_output, Some(out1));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w1));
    // Switching w2 -> w1 sent Focus via `focus_changed` (flushed); no duplicate Focus(true).
    assert!(take_ring_focus_events(&mut app, s1).is_empty());

    // Simulate held modifier + out-of-order focus handoff:
    // Window 2 receives `Focused(true)` BEFORE Window 1 receives delayed `Focused(false)`.
    app.modifiers
        .on_modifiers_changed(winit::keyboard::ModifiersState::SHIFT);
    assert!(app.modifiers.modifiers().shift);

    app.on_focus_gained(out2);
    assert_eq!(app.app_os_focused_output, Some(out2));
    assert_eq!(app.wm.seat.active_output, Some(out2));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w2));
    // `focus_changed` already sent & flushed Focus(true) for w2; no duplicate queued.
    assert!(take_ring_focus_events(&mut app, s2).is_empty());

    // Delayed `Focused(false)` on out1 MUST NOT clobber out2's OS focus, modifiers, or w2 focus!
    app.on_focus_lost(out1);
    assert_eq!(app.app_os_focused_output, Some(out2));
    assert!(
        app.modifiers.modifiers().shift,
        "stale focus-lost on out1 must not clear modifiers while out2 is focused"
    );
    assert!(
        take_ring_focus_events(&mut app, s2).is_empty(),
        "stale focus-lost on out1 must not send Focus(false) to newly focused w2"
    );

    // True blur (leaving Stage to an external OS app): out2 loses focus -> clears modifiers &
    // sends Focus(false) to w2.
    app.on_focus_lost(out2);
    assert_eq!(app.app_os_focused_output, None);
    assert!(!app.modifiers.modifiers().shift);
    assert_eq!(take_ring_focus_events(&mut app, s2), vec![false]);

    // While Stage is unfocused in OS (`app_os_focused_output == None`), internal WM focus change
    // must NOT steal OS window focus.
    let reqs1_before = app.screens.focus_requests(out1);
    app.dispatch_wm_action(WmAction::FocusWindow(w1));
    app.drain_wm_effects();
    assert_eq!(
        app.screens.focus_requests(out1),
        reqs1_before,
        "background Stage must never steal OS focus"
    );

    // Returning from external OS app to out1 (`keyboard_focus` is already `Some(w1)`):
    // `on_focus_gained` explicitly sends Focus(true) once so the surface regains active cursor.
    let _ = take_ring_focus_events(&mut app, s1);
    app.on_focus_gained(out1);
    assert_eq!(app.app_os_focused_output, Some(out1));
    assert_eq!(take_ring_focus_events(&mut app, s1), vec![true]);

    // While Stage HAS OS focus on out1, focusing a window on out2 raises out2's OS window ONCE.
    let reqs2_before = app.screens.focus_requests(out2);
    app.dispatch_wm_action(WmAction::FocusWindow(w2));
    app.drain_wm_effects();
    assert_eq!(
        app.screens.focus_requests(out2),
        reqs2_before + 1,
        "cross-output focus while Stage is OS-focused must raise target output once"
    );

    // Moving the focused window from out2 to out1 while OS-focused on out2 snaps the animator
    // and raises out1 once.
    app.on_focus_gained(out2);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());
    app.animator.snap_all(&app.wm);
    let reqs1_move_before = app.screens.focus_requests(out1);
    app.dispatch_wm_action(WmAction::MoveFocusedToOutput { forward: true });
    app.drain_wm_effects();
    assert_eq!(app.output_of_window(w2), Some(out1));
    assert_eq!(
        app.screens.focus_requests(out1),
        reqs1_move_before + 1,
        "MoveFocusedToOutput must raise destination OS window once"
    );
    let moved_vis = app.animator.visual_window(&app.wm.windows[&w2]);
    assert_eq!(
        moved_vis.transform.translation, app.wm.windows[&w2].pose.translation,
        "cross-output move must snap moved window translation immediately"
    );
    assert_eq!(
        moved_vis.bounds, app.wm.windows[&w2].bounds,
        "cross-output move must snap moved window bounds immediately"
    );
}

#[test]
fn per_output_modal_anchoring_reanchoring_sibling_freedom_and_cleanup() {
    let dir = private_dir("trkc-modal-anchoring");
    let (mut app, out1, out2) = setup_two_outputs(&dir.0);

    let local = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            local.clone(),
            "t-out1".into(),
            Some("term-1".into()),
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("term on out1");
    app.wm.dispatch(WmAction::FocusOutput(out2));
    app.drain_wm_effects();
    let (win2, _) = app
        .open_terminal_window(
            local,
            "t-out2".into(),
            Some("term-2".into()),
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("term on out2");
    app.drain_wm_effects();
    assert_eq!(app.output_of_window(win1), Some(out1));
    assert_eq!(app.output_of_window(win2), Some(out2));

    // Anchor Settings on out1 while out2 holds active focus on win2.
    app.settings.open();
    app.modal_outputs.settings = Some(out1);
    assert!(app.settings_open_on(out1));
    assert!(!app.settings_open_on(out2));
    assert!(app.zoom_blocked_by_chrome_on(out1));
    assert!(!app.zoom_blocked_by_chrome_on(out2));

    // Zoom on out1 is blocked by out1's Settings modal, while zoom on sibling out2 succeeds!
    assert!(app
        .dispatch_content_zoom_on(out1, ZoomAction::In { repeat: false })
        .is_none());
    let zoomed = app
        .dispatch_content_zoom_on(out2, ZoomAction::In { repeat: false })
        .expect("sibling out2 must zoom freely while Settings is open on out1");
    assert_eq!(zoomed.kind, ZoomTargetKind::Terminal);
    assert_eq!(zoomed.window_id, Some(win2));

    // SurfaceTree reports Settings ONLY on out1, never on out2.
    let tree = app.build_surface_tree();
    let outputs = tree["outputs"].as_array().expect("outputs array");
    let o1_layers = outputs.iter().find(|o| o["id"] == out1.0).unwrap()["hud_layers"]
        .as_array()
        .unwrap();
    let o2_layers = outputs.iter().find(|o| o["id"] == out2.0).unwrap()["hud_layers"]
        .as_array()
        .unwrap();
    assert!(o1_layers.iter().any(|l| l["kind"] == "settings"));
    assert!(!o2_layers.iter().any(|l| l["kind"] == "settings"));

    // Anchor Viewer on out2 and Palette on out2, then verify `forget_output(out2)` clears ONLY
    // out2-anchored modals while keeping out1-anchored Settings open and intact!
    app.viewer.open_loaded(
        LoadedViewerFile {
            mode: DocumentMode::PlainText,
            subtitle: "demo.txt".to_owned(),
            path: PathBuf::from("demo.txt"),
            title: "demo.txt".to_owned(),
            text: "hello\n".to_owned(),
        },
        LinkOrigin::Local,
        None,
        false,
    );
    app.modal_outputs.viewer = Some(out2);
    app.open_palette_with_prefix(out2, None);
    assert!(app.viewer_open_on(out2) && !app.viewer_open_on(out1));
    assert!(app.palette_open_on(out2) && !app.palette_open_on(out1));

    app.forget_output(out2);
    assert!(!app.viewer.is_open() && app.modal_outputs.viewer.is_none());
    assert!(!app.palette.is_open() && app.modal_outputs.palette.is_none());
    assert!(
        app.settings_open_on(out1),
        "closing out2 must not close Settings anchored on surviving out1"
    );
}

#[test]
fn multi_output_context_menu_move_here_and_move_to_sibling_snaps_animator() {
    let dir = private_dir("trkc-context-move");
    let mut single_app = test_app(&dir.0);
    let single_out = *single_app.wm.outputs.keys().next().expect("single out");
    let (single_win, _) = open_ring_window_on(&mut single_app, single_out, "solo");
    single_app.drain_wm_effects();
    single_app.open_context_menu(
        single_out,
        Vec2::new(40.0, 40.0),
        MenuTarget::Window(single_win),
    );
    assert!(
        !single_app
            .context_menu
            .model()
            .items
            .iter()
            .any(|i| i.label.starts_with("Move ")),
        "single-output context menu must not show cross-output Move rows"
    );

    // Two outputs: verify both "Move to output-2" and "Move Here", plus execution & snap.
    let dir2 = private_dir("trkc-context-move-two");
    let (mut app, out1, out2) = setup_two_outputs(&dir2.0);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());
    let (w1, _) = open_ring_window_on(&mut app, out1, "alpha");
    let (_w2, _) = open_ring_window_on(&mut app, out2, "beta");
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);

    // Right-click w1 on its own output -> offers "Move to output-2".
    app.open_context_menu(out1, Vec2::new(60.0, 60.0), MenuTarget::Window(w1));
    assert!(
        app.context_menu
            .model()
            .items
            .iter()
            .any(|i| i.label == "Move to output-2"),
        "menu on owning output must offer Move to sibling: {:?}",
        app.context_menu.model().items
    );
    app.close_context_menu();

    // Right-click w1 from out2's dock -> offers "Move Here".
    app.open_context_menu(out2, Vec2::new(60.0, 60.0), MenuTarget::DockWindow(w1));
    let move_here_idx = app
        .context_menu
        .model()
        .items
        .iter()
        .position(|i| i.label == "Move Here")
        .expect("menu on sibling output must offer Move Here");
    let outcome = app.context_menu.activate(move_here_idx);
    assert!(matches!(
        outcome,
        crate::context_menu::MenuOutcome::Run(MenuAction::MoveToOutput(o)) if o == out2
    ));
    if let crate::context_menu::MenuOutcome::Run(action) = outcome {
        app.dispatch_wm_action(match action {
            MenuAction::MoveToOutput(target) => WmAction::MoveWindowToOutput {
                window: w1,
                output: target,
            },
            other => panic!("unexpected action {other:?}"),
        });
        app.drain_wm_effects();
    }
    assert_eq!(app.output_of_window(w1), Some(out2));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w1));
    let moved_vis = app.animator.visual_window(&app.wm.windows[&w1]);
    assert_eq!(
        moved_vis.transform.translation, app.wm.windows[&w1].pose.translation,
        "MoveToOutput must snap moved window translation on destination output"
    );
    assert_eq!(
        moved_vis.bounds, app.wm.windows[&w1].bounds,
        "MoveToOutput must snap moved window bounds on destination output"
    );
}

#[test]
fn multi_output_state_round_trip_position_validation_and_index_advancement() {
    // 1. Pure position validation helper across primary, negative-coord secondary, disconnected,
    //    bare-sliver, empty monitors, and integer-extreme bounds.
    let monitors = vec![
        MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        MonitorRect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        },
    ];
    assert_eq!(
        validate_restored_window_position((100, 120), (1440, 900), &monitors),
        Some((100, 120))
    );
    assert_eq!(
        validate_restored_window_position((-1800, 80), (1280, 720), &monitors),
        Some((-1800, 80)),
        "negative-coordinate left monitor must be accepted"
    );
    assert_eq!(
        validate_restored_window_position((3000, 200), (1280, 720), &monitors),
        None,
        "disconnected monitor off to the right must be rejected"
    );
    assert_eq!(
        validate_restored_window_position((1910, 100), (1280, 720), &monitors),
        None,
        "10px sliver overlap below minimum visible threshold must be rejected"
    );
    assert_eq!(
        validate_restored_window_position((100, 100), (1280, 720), &[]),
        None,
        "empty monitor list must reject saved positions"
    );
    assert_eq!(
        validate_restored_window_position((i32::MAX, i32::MIN), (1280, 720), &monitors),
        None
    );

    // 2. Deduplication and MAX_RESTORED_OUTPUTS cap.
    let mut raw_saved = Vec::new();
    for i in 1..=12 {
        raw_saved.push(SavedOutputState {
            name: format!("output-{i}"),
            logical_size: (1280, 800),
            outer_position: Some((i * 10, 20)),
            dock: None,
            dock_tab: DockTab::Workspace,
            dock_folds: BTreeMap::new(),
            dock_machine_folds: Default::default(),
        });
    }
    raw_saved.insert(
        2,
        SavedOutputState {
            name: "output-1".to_owned(),
            logical_size: (900, 600),
            outer_position: None,
            dock: None,
            dock_tab: DockTab::Apps,
            dock_folds: BTreeMap::new(),
            dock_machine_folds: Default::default(),
        },
    );
    let capped = dedup_and_cap_saved_outputs(&raw_saved);
    assert_eq!(capped.len(), MAX_RESTORED_OUTPUTS);
    assert_eq!(capped[0].name, "output-1");
    assert_eq!(capped[0].logical_size, (1280, 800));
    assert_eq!(capped[1].name, "output-2");
    assert_eq!(capped[7].name, "output-8");

    // 3. Full multi-output state round-trip + `WindowEvent::Moved` dirtying + `next_output_index`.
    let dir = private_dir("trkc-state-roundtrip");
    let (mut app, out1, out2) = setup_two_outputs(&dir.0);
    if let Some(o2) = app.wm.outputs.get_mut(&out2) {
        o2.name = "output-4".to_owned();
    }
    app.autosave.mark_saved();

    // `WindowEvent::Moved` updates `outer_position` and marks dirty only on real movement.
    app.handle_window_event_for_output(
        None,
        None,
        out1,
        WindowEvent::Moved(PhysicalPosition::new(100, 120)),
    );
    assert!(app.autosave.is_dirty());
    assert_eq!(app.outputs[&out1].outer_position, Some((100, 120)));
    app.autosave.mark_saved();
    app.handle_window_event_for_output(
        None,
        None,
        out1,
        WindowEvent::Moved(PhysicalPosition::new(100, 120)),
    );
    assert!(
        !app.autosave.is_dirty(),
        "repeated WindowEvent::Moved with unchanged coordinates must not dirty state"
    );
    app.handle_window_event_for_output(
        None,
        None,
        out2,
        WindowEvent::Moved(PhysicalPosition::new(1600, 140)),
    );
    assert_eq!(app.outputs[&out2].outer_position, Some((1600, 140)));

    // Customize secondary dock/tab/folds and primary fold independently.
    let sec_dock = DockConfig {
        side: DockSide::Right,
        width: 330.0,
        collapsed: true,
        ..DockConfig::default()
    };
    {
        let d2 = app.dock_for_mut(out2).unwrap();
        d2.set_config(sec_dock.clone());
        d2.set_active_tab(DockTab::Apps);
        d2.set_group_fold("agents".to_owned(), true);
        d2.toggle_machine_collapsed("peer-a");
    }
    app.dock_for_mut(out1)
        .unwrap()
        .set_group_fold("default".to_owned(), true);
    app.default_dock_folds.insert("default".to_owned(), true);
    app.sync_dock_layers_all();

    assert!(app.write_stage_state());
    let json = read_json(&app.state_path);
    assert_eq!(json["version"], STAGE_STATE_VERSION);
    assert!(
        json.get("dock").is_none(),
        "top-level dock must remain absent from state.json"
    );
    assert_eq!(json["outputs"].as_array().unwrap().len(), 2);
    assert!(
        json["outputs"][0].get("dock").is_none(),
        "primary output matching live_config.dock omits SavedOutputState.dock"
    );
    assert_eq!(json["outputs"][1]["name"], "output-4");
    assert_eq!(
        json["outputs"][1]["outer_position"],
        serde_json::json!([1600, 140])
    );
    assert_eq!(json["outputs"][1]["dock"]["side"], "right");
    assert_eq!(json["outputs"][1]["dock"]["width"], 330.0);
    assert_eq!(json["outputs"][1]["dock_tab"], "apps");

    // Restore into a fresh StageApp containing matching outputs "output-1" and "output-4".
    let mut app2 = test_app(&dir.0);
    let r_out1 = *app2.wm.outputs.keys().next().expect("r_out1");
    app2.wm.outputs.get_mut(&r_out1).unwrap().name = "output-1".to_owned();
    app2.install_output_hud_layers(r_out1);
    app2.screens.register_test_camera(r_out1, (1280.0, 800.0));
    let (r_out2, _) = app2.wm.add_output("output-4", (1280.0, 800.0), 1.0);
    app2.screens.register_test_output(r_out2, (1280, 800));
    app2.install_output_hud_layers(r_out2);
    app2.screens.register_test_camera(r_out2, (1280.0, 800.0));
    app2.next_output_index = 1;

    let saved = app2.load_persisted_state_for_boot().expect("saved state");
    app2.apply_persisted_state(r_out1, saved);

    assert_eq!(app2.dock_config_for(r_out1), &DockConfig::default());
    assert_eq!(
        app2.dock_for(r_out1).unwrap().group_fold("default"),
        Some(true)
    );
    assert_eq!(app2.dock_for(r_out1).unwrap().group_fold("agents"), None);

    assert_eq!(app2.dock_config_for(r_out2), &sec_dock);
    assert_eq!(app2.dock_for(r_out2).unwrap().active_tab(), DockTab::Apps);
    assert_eq!(
        app2.dock_for(r_out2).unwrap().group_fold("agents"),
        Some(true)
    );
    assert_eq!(
        app2.dock_for(r_out2).unwrap().group_fold("default"),
        None,
        "secondary output must not inherit primary's folded groups on restore"
    );
    assert!(app2
        .dock_for(r_out2)
        .unwrap()
        .is_machine_collapsed("peer-a"));
    assert!(
        app2.next_output_index >= 5,
        "next_output_index must advance past max restored 'output-4', got {}",
        app2.next_output_index
    );
}
