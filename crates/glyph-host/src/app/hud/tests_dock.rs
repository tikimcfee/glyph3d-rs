//! Unit tests for multi-output dock models, status-bar notices, dock/minimap Arc caching,
//! and dock Apps tab control/actions.

use super::*;
use crate::app::control::tests::{private_dir, test_app};
use crate::dock::DockConfig;
use glyph_ui::DockTab;
use term_session::{NsState, Snapshot, Target, TermInfo};

fn all_texts(dl: &UiDrawList) -> impl Iterator<Item = &glyph_ui::UiText> {
    dl.texts
        .iter()
        .chain(dl.clips.iter().flat_map(|c| c.texts.iter()))
}

pub(super) fn fake_term(id: &str) -> TermInfo {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "handle": 1,
        "pid": 2,
        "argv": ["sh"],
        "cwd": "/",
        "cols": 80,
        "rows": 24,
        "title": id,
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .expect("term info")
}

#[test]
fn multi_output_dock_carries_open_terminal_window_across_outputs() {
    let dir = private_dir("dock-multi-out");
    let mut app = test_app(&dir.0);
    let group = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            group.clone(),
            "t1".into(),
            Some("output-one-shell".into()),
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("win1");
    let (out2, _) = app.wm.add_output("DP-2", (1440.0, 900.0), 1.0);
    let out2_ref = app.wm.outputs[&out2].clone();
    let model = app.dock_sidebar_model(&out2_ref, out2, &DockConfig::default());
    let row = model
        .hidden_terminals
        .iter()
        .find(|e| e.termd_id == format!("{}/t1", terminals::group_key(&group)))
        .expect("terminal listed on output 2 dock");
    assert!(row.open);
    assert_eq!(row.title, "output-one-shell");
    let win = row
        .window
        .as_ref()
        .expect("output 2 dock still gets the open window so × hides instead of kills");
    assert_eq!(win.window_id, win1.0);
}

#[test]
fn stop_group_notice_uses_singular_and_plural_concisely() {
    let dir = private_dir("stop-notice");
    let mut app = test_app(&dir.0);
    let target = Target::namespace("sidecar");
    let arm = ArmedKillTarget::Group {
        target: target.clone(),
        live_since: 1,
        by: ArmedBy::Ui,
    };
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(target.clone(), NsState::Live(vec![fake_term("a")]))]
            .into_iter()
            .collect(),
    });
    let _ = app.kill_arm.trigger(arm.clone(), Instant::now());
    let (one, _) = app.status_bar_notice().expect("armed notice");
    assert!(one.starts_with("STOP sidecar: 1 terminal ("), "{one}");

    app.terms.set_snapshot_for_test(Snapshot {
        version: 2,
        namespaces: [(target, NsState::Live(vec![fake_term("a"), fake_term("b")]))]
            .into_iter()
            .collect(),
    });
    let (two, _) = app.status_bar_notice().expect("armed notice");
    assert!(two.starts_with("STOP sidecar: 2 terminals ("), "{two}");
}

#[test]
fn status_bar_notice_distinguishes_skipped_unknown_keys_from_hard_config_errors() {
    let dir = private_dir("hud-cfg-notice");
    let mut app = test_app(&dir.0);
    assert_eq!(app.status_bar_notice(), None);

    // Single skipped unknown key -> informative warning, not opaque CFG ERR.
    app.apply_watched_config_text(br#"{"theme": {"bar_height": 28.0}}"#, true);
    assert_eq!(
        app.status_bar_notice(),
        Some((
            "CFG: unknown theme.bar_height".to_owned(),
            NOTICE_ACTION_WARN_COLOR,
        ))
    );

    // Multiple skipped unknown keys -> count + truncated key list.
    app.apply_watched_config_text(
        br#"{"theme": {"bar_height": 28.0}, "wm": {"legacy_spacing": 4.0}}"#,
        false,
    );
    assert_eq!(
        app.status_bar_notice(),
        Some((
            "CFG: 2 unknown keys (theme.bar_height, …)".to_owned(),
            NOTICE_ACTION_WARN_COLOR,
        ))
    );

    // Transient action errors (e.g. a refused dock save) surface above soft skipped-key
    // warnings, and dismissing them reveals the skipped-key notice again.
    app.record_diagnostic_error("config", "CFG ERR", "refused save");
    assert_eq!(
        app.status_bar_notice(),
        Some(("CFG ERR".to_owned(), NOTICE_ACTION_ERROR_COLOR))
    );
    app.dismiss_transient_notice_on_user_action();
    assert_eq!(
        app.status_bar_notice(),
        Some((
            "CFG: 2 unknown keys (theme.bar_height, …)".to_owned(),
            NOTICE_ACTION_WARN_COLOR,
        ))
    );

    // Hard parse/validation errors stay CFG ERR and outrank transient diagnostics.
    app.apply_watched_config_text(br#"{"wm": {"gap": "wide"}}"#, false);
    app.record_diagnostic_notice(
        "warn",
        "links",
        "LINK WARN",
        "minor warning",
        NOTICE_ACTION_WARN_COLOR,
    );
    assert_eq!(
        app.status_bar_notice(),
        Some(("CFG ERR".to_owned(), NOTICE_ACTION_ERROR_COLOR))
    );

    // Clean reload clears the hard error and allows transient/clean state to show.
    app.dismiss_transient_notice_on_user_action();
    app.apply_watched_config_text(br#"{"wm": {"gap": 4.0}}"#, false);
    assert_eq!(app.status_bar_notice(), None);
}

#[test]
fn dock_apps_tab_control_port_switches_tab_and_emits_apps_hit_boxes() {
    use glyph_port::{ControlCommand, ControlRequest};

    let dir = private_dir("dock-apps-tab-ctl");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    assert_eq!(
        app.dock_for(out_id).unwrap().active_tab(),
        DockTab::Workspace
    );

    // Switch to `apps` via ControlPort.
    let (resp, mutated) = app.handle_control_request(&ControlRequest {
        id: 1,
        command: ControlCommand::SetDockTab {
            tab: "apps".to_owned(),
        },
    });
    assert!(resp.ok && mutated);
    assert_eq!(resp.result.as_ref().unwrap()["tab"], "apps");
    assert_eq!(app.dock_for(out_id).unwrap().active_tab(), DockTab::Apps);

    // Built dock layer reflects `Apps` tab with `dock:app_list` and tab hit boxes.
    let huds = app.build_hud_for_output(out_id, None);
    let dock_id = app.outputs[&out_id].hud.dock;
    let (_, dock_rect, dock_dl) = huds
        .iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("dock HUD layer");
    assert!(dock_dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:tab:workspace"));
    assert!(dock_dl.hit_boxes.iter().any(|h| h.id == "dock:tab:apps"));
    assert!(dock_dl.hit_boxes.iter().any(|h| h.id == "dock:app_list"));
    if !crate::live::runtime::LiveRuntime::is_available() {
        assert!(all_texts(dock_dl).any(|t| t.text == "Run cargo glyph live for live apps"));
    }

    // SurfaceTree includes `active_tab: "apps"` on the dock layer.
    if let Some(out) = app.outputs.get_mut(&out_id) {
        out.hit_regions = vec![crate::input::HudHitRegion {
            layer_id: dock_id,
            rect: *dock_rect,
            draw_list: dock_dl.clone(),
        }];
    }
    let tree = app.build_surface_tree();
    let dock_json = tree["outputs"][0]["hud_layers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == "dock")
        .expect("dock layer in SurfaceTree");
    assert_eq!(dock_json["active_tab"], "apps");

    // Invalid tab returns an error without mutating active_tab.
    let (bad, bad_mut) = app.handle_control_request(&ControlRequest {
        id: 2,
        command: ControlCommand::SetDockTab {
            tab: "bogus".to_owned(),
        },
    });
    assert!(!bad.ok && !bad_mut);
    assert_eq!(app.dock_for(out_id).unwrap().active_tab(), DockTab::Apps);

    // Switch back to `workspace`.
    let (back, back_mut) = app.handle_control_request(&ControlRequest {
        id: 3,
        command: ControlCommand::SetDockTab {
            tab: "workspace".to_owned(),
        },
    });
    assert!(back.ok && back_mut);
    assert_eq!(
        app.dock_for(out_id).unwrap().active_tab(),
        DockTab::Workspace
    );
}

#[cfg(relax)]
#[test]
fn dock_apps_tab_toggle_keep_and_unload_manage_stateful_resident_program() {
    use glyph_port::{LiveCommand, MouseButton};

    let _guard = crate::live::runtime::lock_relax_test();

    let dir = private_dir("dock-apps-tab-live");
    let mut app = test_app(&dir.0);
    let _ = app.live.warm_up();
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);

    // Load a stateful resident app with `arrange`, `hud`, and `on_command`.
    let src = r#"
use glyph_live_api::{self as live, Host, LiveCtx};

pub struct State {
    pub count: u64,
}

pub fn init() -> Box<State> {
    Box::new(State { count: 41 })
}

pub fn on_command(s: &mut State, h: Host<LiveCtx>) {
    s.count += 1;
    let msg = format!("count={}", s.count);
    live::reply(h, &msg);
}

pub fn arrange(_s: &mut State, _h: Host<LiveCtx>) {}

pub fn hud(s: &mut State, h: Host<LiveCtx>) {
    live::canvas_card(h, 24.0, 24.0, 160.0, 42.0);
    let label = format!("CNT {}", s.count);
    live::canvas_text(h, 8.0, 12.0, &label, 13.0, [1.0; 4]);
}
"#;
    let loaded = app.live.load_or_replace("dock_prog", src);
    assert!(loaded.ok, "dock_prog load failed: {:?}", loaded.error);
    // Bump stateful Inst counter once (41 -> 42).
    let (call_resp, _) = app.live_reply(
        1,
        LiveCommand::Call {
            name: "dock_prog".to_owned(),
            payload: "bump".to_owned(),
        },
    );
    assert_eq!(call_resp.result.as_ref().unwrap()["reply"], "count=42");

    // Helper to click a dock hit box by id on the freshly rendered dock layer.
    let click_dock = |app: &mut StageApp, hit_id: &str| {
        let huds = app.build_hud_for_output(out_id, None);
        let dock_id = app.outputs[&out_id].hud.dock;
        let (_, dock_rect, dock_dl) = huds
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock layer");
        let hb = dock_dl
            .hit_boxes
            .iter()
            .find(|h| h.id == hit_id)
            .unwrap_or_else(|| panic!("missing dock hit box '{hit_id}'"));
        let pt = Vec2::new(
            dock_rect.x + hb.rect[0] + hb.rect[2] * 0.5,
            dock_rect.y + hb.rect[1] + hb.rect[3] * 0.5,
        );
        let ev = app.dock_for_mut(out_id).unwrap().on_mouse_press(
            out_id,
            pt,
            (1440.0, 900.0),
            Some(dock_rect),
            Some(&dock_dl),
            MouseButton::Left,
        );
        let _ = app
            .dock_for_mut(out_id)
            .unwrap()
            .on_mouse_release(MouseButton::Left);
        assert!(ev.consumed, "click on '{hit_id}' must be consumed");
        assert!(
            !ev.config_committed,
            "apps tab actions must not rewrite stage.json"
        );
        for act in &ev.actions {
            let _ = app.apply_dock_live_action(act);
        }
        (ev, dock_dl)
    };

    // 1. Click `dock:tab:apps` to switch to the Apps tab.
    let (tab_ev, _) = click_dock(&mut app, "dock:tab:apps");
    assert_eq!(tab_ev.actions, vec![DockAction::SetTab(DockTab::Apps)]);
    assert_eq!(app.dock_for(out_id).unwrap().active_tab(), DockTab::Apps);

    // Confirm program is RUNNING and emitting its HUD card before pausing.
    let (_, _, huds_before) = app.run_presentation_forward_pass(out_id);
    assert!(huds_before
        .iter()
        .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));

    // 2. Click `dock:app:toggle:dock_prog` -> PAUSED + 0-frame teardown!
    let (pause_ev, apps_dl) = click_dock(&mut app, "dock:app:toggle:dock_prog");
    assert_eq!(
        pause_ev.actions,
        vec![DockAction::ToggleLiveApp("dock_prog".to_owned())]
    );
    assert!(all_texts(&apps_dl).any(|t| t.text == "RUNNING"));
    assert!(!app.has_live_render_work());
    let (_, _, huds_paused) = app.run_presentation_forward_pass(out_id);
    assert!(!huds_paused
        .iter()
        .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));

    // Re-built Apps tab shows PAUSED.
    let paused_huds = app.build_hud_for_output(out_id, None);
    let dock_id = app.outputs[&out_id].hud.dock;
    let (_, _, paused_dock_dl) = paused_huds
        .iter()
        .find(|(id, _, _)| *id == dock_id)
        .unwrap();
    assert!(all_texts(paused_dock_dl).any(|t| t.text == "PAUSED"));

    // 3. Click `dock:app:toggle:dock_prog` again -> RUNNING with preserved Inst state (42 -> 43)!
    let _ = click_dock(&mut app, "dock:app:toggle:dock_prog");
    assert!(app.has_live_render_work());
    let (call2, _) = app.live_reply(
        2,
        LiveCommand::Call {
            name: "dock_prog".to_owned(),
            payload: "bump".to_owned(),
        },
    );
    assert_eq!(
        call2.result.as_ref().unwrap()["reply"],
        "count=43",
        "Inst memory must survive Pause/Resume from dock Apps tab"
    );

    // 4. Click `dock:app:keep:dock_prog` -> persisted to live/dock_prog.rs, then click again -> dropped.
    let store = app.live_store.clone().expect("test_app has live_store");
    assert!(!store.is_kept("dock_prog"));
    let _ = click_dock(&mut app, "dock:app:keep:dock_prog");
    assert!(store.is_kept("dock_prog"));
    let kept_huds = app.build_hud_for_output(out_id, None);
    let (_, _, kept_dl) = kept_huds.iter().find(|(id, _, _)| *id == dock_id).unwrap();
    assert!(all_texts(kept_dl).any(|t| t.text == "Kept"));

    let _ = click_dock(&mut app, "dock:app:keep:dock_prog");
    assert!(!store.is_kept("dock_prog"));

    // 5. Click `dock:app:unload:dock_prog` -> unloaded & immediate teardown.
    let _ = click_dock(&mut app, "dock:app:unload:dock_prog");
    assert!(app.live.list().is_empty());
    assert!(!app.has_live_render_work());
    let (_, _, huds_unloaded) = app.run_presentation_forward_pass(out_id);
    assert!(!huds_unloaded
        .iter()
        .any(|(id, _, _)| StageApp::is_live_hud_layer(*id)));
}

#[test]
fn dock_and_minimap_caches_reuse_arc_when_unchanged_and_invalidate_on_mutation() {
    let dir = private_dir("hud-cache");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    let mut cfg = app.dock_config_for(out_id).clone();
    cfg.minimap_visible = true;
    app.dock_for_mut(out_id).unwrap().set_config(cfg);
    app.sync_dock_layers_all();

    let group = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            group,
            "t-cache".into(),
            Some("shell-one".into()),
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("win1");
    let ids = app.outputs[&out_id].hud;

    let find_layer = |built: &[(LayerSurfaceId, Rect2D, Arc<UiDrawList>)],
                      target: LayerSurfaceId| {
        built
            .iter()
            .find(|(id, _, _)| *id == target)
            .map(|(_, _, dl)| Arc::clone(dl))
            .expect("layer present")
    };

    let b1 = app.build_hud_for_output(out_id, None);
    let b2 = app.build_hud_for_output(out_id, None);
    let d1 = find_layer(&b1, ids.dock);
    let d2 = find_layer(&b2, ids.dock);
    let m1 = find_layer(&b1, ids.minimap);
    let m2 = find_layer(&b2, ids.minimap);
    assert!(
        Arc::ptr_eq(&d1, &d2),
        "unchanged Dock build must reuse cached Arc<UiDrawList>"
    );
    assert!(
        Arc::ptr_eq(&m1, &m2),
        "unchanged Minimap build must reuse cached Arc<UiDrawList>"
    );

    // Mutating a window title invalidates the Dock cache (not Minimap).
    app.wm.windows.get_mut(&win1).unwrap().title = "renamed-shell".to_owned();
    let b3 = app.build_hud_for_output(out_id, None);
    let d3 = find_layer(&b3, ids.dock);
    let m3 = find_layer(&b3, ids.minimap);
    assert!(
        !Arc::ptr_eq(&d2, &d3),
        "window title change must invalidate Dock cache"
    );
    assert!(
        Arc::ptr_eq(&m2, &m3),
        "window title change should not invalidate Minimap cache"
    );
    let b4 = app.build_hud_for_output(out_id, None);
    assert!(
        Arc::ptr_eq(&d3, &find_layer(&b4, ids.dock)),
        "subsequent unchanged Dock build must hit cache again"
    );

    // Toggling projection invalidates Dock cache cleanly.
    app.wm.dispatch(WmAction::ToggleProjection);
    let b5 = app.build_hud_for_output(out_id, None);
    assert!(!Arc::ptr_eq(&d3, &find_layer(&b5, ids.dock)));

    // Shifting active workspace view_offset invalidates Minimap cache.
    let active_ws = app.wm.outputs[&out_id].active_workspace;
    app.wm.workspaces.get_mut(&active_ws).unwrap().view_offset += 120.0;
    let b6 = app.build_hud_for_output(out_id, None);
    assert!(!Arc::ptr_eq(&m3, &find_layer(&b6, ids.minimap)));
}

#[test]
fn dock_cycle_row_style_persists_to_stage_json_and_invalidates_dock_cache() {
    use glyph_port::MouseButton;
    use glyph_ui::DockRowStyle;

    let dir = private_dir("dock-cycle-row-style");
    let config_path = dir.0.join("stage.json");
    std::fs::write(&config_path, br#"{"wm":{"gap":6.0}}"#).unwrap();
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.booted = true;
    app.apply_watched_config_text(br#"{"wm":{"gap":6.0}}"#, true);

    // Seed a group so the `GROUPS` header (with `dock:cycle_row_style`) renders.
    let local = app.terms.local.clone();
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(local, NsState::Live(vec![fake_term("t1")]))]
            .into_iter()
            .collect(),
    });
    assert_eq!(app.dock_config_for(out_id).row_style, DockRowStyle::Cards);

    let dock_id = app.outputs[&out_id].hud.dock;
    let get_dock_layer = |app: &mut StageApp| {
        app.build_hud_for_output(out_id, None)
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock layer")
    };

    let (_, dock_rect, dl_before) = get_dock_layer(&mut app);
    assert!(all_texts(&dl_before).any(|t| t.text == "Cards"));
    let hb = dl_before
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:cycle_row_style")
        .expect("missing dock:cycle_row_style");
    let pt = Vec2::new(
        dock_rect.x + hb.rect[0] + hb.rect[2] * 0.5,
        dock_rect.y + hb.rect[1] + hb.rect[3] * 0.5,
    );

    let ev = app.dock_for_mut(out_id).unwrap().on_mouse_press(
        out_id,
        pt,
        (1440.0, 900.0),
        Some(dock_rect),
        Some(&dl_before),
        MouseButton::Left,
    );
    let _ = app
        .dock_for_mut(out_id)
        .unwrap()
        .on_mouse_release(MouseButton::Left);
    assert!(ev.consumed && ev.config_mutated && ev.config_committed);
    assert_eq!(ev.actions, vec![DockAction::CycleRowStyle]);

    app.apply_dock_actions(
        None,
        out_id,
        ev.actions,
        ev.config_mutated,
        ev.config_committed,
    );
    assert_eq!(app.dock_config_for(out_id).row_style, DockRowStyle::TwoLine);
    assert_eq!(app.live_config.dock.row_style, DockRowStyle::TwoLine);

    // Persisted cleanly in `stage.json` under `dock.row_style` without clobbering `wm.gap`.
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(saved["dock"]["row_style"], "two-line");
    assert_eq!(saved["wm"]["gap"], 6.0);

    // Dock cache invalidates and the header pill reflects the new style label `"2-line"`.
    let (_, _, dl_after) = get_dock_layer(&mut app);
    assert!(!Arc::ptr_eq(&dl_before, &dl_after));
    assert!(all_texts(&dl_after).any(|t| t.text == "2-line"));
}

#[test]
fn dock_hover_updates_cache_reveals_close_button_and_clears_on_cursor_left() {
    use winit::dpi::PhysicalPosition;
    use winit::event::{DeviceId, WindowEvent};
    use winit::window::WindowId as WinitWindowId;

    let dir = private_dir("dock-hover-e2e");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.screens.register_test_camera(out_id, (1440.0, 900.0));

    // Open two terminals so the first (`t1`, `win1`) is NOT focused (`t2`, `win2` is focused).
    let group = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            group.clone(),
            "t1".into(),
            Some("alpha-term".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("win1");
    let (_win2, _) = app
        .open_terminal_window(
            group.clone(),
            "t2".into(),
            Some("beta-term".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("win2");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(
            group.clone(),
            NsState::Live(vec![fake_term("t1"), fake_term("t2")]),
        )]
        .into_iter()
        .collect(),
    });

    // Build initial frame tables (Cards default: unselected `t1` has NO `dock:close:<win1>` box).
    let (prepared, _, built_huds) = app.run_presentation_forward_pass(out_id);
    app.store_frame_tables(out_id, &prepared, &built_huds);
    let dock_id = app.outputs[&out_id].hud.dock;
    let (_, dock_rect, dl_idle) = built_huds
        .into_iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("dock");
    let close_id = format!("dock:close:{}", win1.0);
    let attach_id = format!("dock:attach:{}/t1", terminals::group_key(&group));
    assert!(
        !dl_idle.hit_boxes.iter().any(|h| h.id == close_id),
        "unselected card must hide its close button before hover"
    );

    // Move pointer over `t1`'s card through the real `on_cursor_moved` -> `hover_motion` route.
    let row_hb = dl_idle
        .hit_boxes
        .iter()
        .find(|h| h.id == attach_id)
        .expect("t1 card hit box");
    let pt = Vec2::new(
        dock_rect.x + row_hb.rect[0] + row_hb.rect[2] * 0.5,
        dock_rect.y + row_hb.rect[1] + row_hb.rect[3] * 0.5,
    );
    app.handle_window_event_for_output(
        None,
        Some(WinitWindowId::dummy()),
        out_id,
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(f64::from(pt.x), f64::from(pt.y)),
        },
    );
    assert_eq!(
        app.dock_for(out_id).unwrap().hovered(),
        Some(attach_id.as_str())
    );

    // Rebuilding the dock MUST miss `cached_dock` (DockCacheKey.hovered changed) and emit `dock:close:`.
    let (_, _, dl_hovered) = app
        .build_hud_for_output(out_id, None)
        .into_iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("hovered dock");
    assert!(
        !Arc::ptr_eq(&dl_idle, &dl_hovered),
        "DockCacheKey.hovered must invalidate cached_dock on hover change"
    );
    assert!(
        dl_hovered.hit_boxes.iter().any(|h| h.id == close_id),
        "hovering an unselected card must reveal its close hit box"
    );

    // Pointer leaving the output clears dock hover and hides the close button again.
    app.handle_window_event_for_output(
        None,
        Some(WinitWindowId::dummy()),
        out_id,
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
    );
    assert_eq!(app.dock_for(out_id).unwrap().hovered(), None);
    let (_, _, dl_left) = app
        .build_hud_for_output(out_id, None)
        .into_iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("post-leave dock");
    assert!(!Arc::ptr_eq(&dl_hovered, &dl_left));
    assert!(!dl_left.hit_boxes.iter().any(|h| h.id == close_id));
}

#[test]
fn sync_ui_char_aspect_drops_cached_dock_on_advance_change() {
    let dir = private_dir("dock-aspect-cache");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);

    let dock_id = app.outputs[&out_id].hud.dock;
    let (_, _, dl_before) = app
        .build_hud_for_output(out_id, None)
        .into_iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("dock before");
    assert!(app.outputs[&out_id].cached_dock.is_some());

    // Simulate a theme loaded with a different `char_aspect` than the compositor's font advance.
    app.live_config.theme.char_aspect = 0.72;
    app.sync_ui_char_aspect();
    assert!(
        app.outputs[&out_id].cached_dock.is_none(),
        "sync_ui_char_aspect must drop cached_dock when font advance changes"
    );
    let (_, _, dl_after) = app
        .build_hud_for_output(out_id, None)
        .into_iter()
        .find(|(id, _, _)| *id == dock_id)
        .expect("dock after");
    assert!(!Arc::ptr_eq(&dl_before, &dl_after));
}

#[test]
fn dock_tree_populates_structured_agent_metadata_for_cards_and_quiet_rows() {
    use crate::fleet_bridge::{AgentStatus, FleetAgent, FleetBridge, FleetHostInfo};
    use glyph_ui::DockAgentState;

    let dir = private_dir("dock-tree-agent");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    let agents_group = Target::namespace("agents");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(
            agents_group.clone(),
            NsState::Live(vec![fake_term("agent-atlas")]),
        )]
        .into_iter()
        .collect(),
    });
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".to_owned()),
        vec![FleetHostInfo {
            name: "workstation".to_owned(),
            is_local: true,
            up: true,
            termd_namespaces: vec!["agents".to_owned()],
        }],
        vec![FleetAgent {
            name: "atlas".to_owned(),
            host: "workstation".to_owned(),
            backend: "claude".to_owned(),
            status: AgentStatus::Processing,
            session: "agent-atlas".to_owned(),
        }],
    );

    let out = app.wm.outputs[&out_id].clone();
    let cfg = DockConfig {
        show_hidden_terminals: true,
        ..DockConfig::default()
    };
    let model = app.dock_sidebar_model(&out, out_id, &cfg);
    let row = model
        .hidden_terminals
        .iter()
        .find(|e| e.termd_id == "agents/agent-atlas")
        .expect("agent row in dock tree");
    let agent = row
        .agent
        .as_ref()
        .expect("DockHiddenTerminalEntry.agent must be populated for matched fleet agents");
    assert_eq!(agent.name, "atlas");
    assert_eq!(agent.harness, "claude");
    assert_eq!(agent.state, DockAgentState::Running);
}
