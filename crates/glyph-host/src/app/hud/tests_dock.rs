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
fn dock_row_style_patch_persists_to_stage_json_invalidates_cache_and_header_omits_style_pill() {
    use glyph_port::{ControlCommand, ControlRequest};
    use glyph_ui::DockRowStyle;

    let dir = private_dir("dock-row-style-patch");
    let config_path = dir.0.join("stage.json");
    std::fs::write(&config_path, br#"{"wm":{"gap":6.0}}"#).unwrap();
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.booted = true;
    app.apply_watched_config_text(br#"{"wm":{"gap":6.0}}"#, true);

    // Seed a group so the `GROUPS` header renders.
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

    let (_, _, dl_before) = get_dock_layer(&mut app);
    assert!(
        !dl_before
            .hit_boxes
            .iter()
            .any(|h| h.id == "dock:cycle_row_style"),
        "GROUPS header must not expose dock:cycle_row_style"
    );
    assert!(dl_before
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:cycle_group_sort"));
    assert!(dl_before
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:toggle_hidden_terminals"));

    // Updating `dock.row_style` via config patch persists cleanly without clobbering `wm.gap`.
    let (resp, mutated) = app.handle_control_request(&ControlRequest {
        id: 1,
        command: ControlCommand::PatchConfig {
            patch: serde_json::json!({"dock": {"row_style": "two-line"}}),
            persist: true,
        },
    });
    assert!(resp.ok && mutated, "patch failed: {:?}", resp.error);
    assert_eq!(app.dock_config_for(out_id).row_style, DockRowStyle::TwoLine);
    assert_eq!(app.live_config.dock.row_style, DockRowStyle::TwoLine);

    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(saved["dock"]["row_style"], "two-line");
    assert_eq!(saved["wm"]["gap"], 6.0);

    // Dock cache invalidates on the row-style change.
    let (_, _, dl_after) = get_dock_layer(&mut app);
    assert!(!Arc::ptr_eq(&dl_before, &dl_after));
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
            ..FleetAgent::default()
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

#[test]
fn stage_app_dock_collapse_slides_drawer_emits_single_relayout_and_settles_to_zero_hz_idle() {
    use crate::input::HostKeyCommand;

    let dir = private_dir("dock-drawer-slide");
    let mut app = test_app(&dir.0);
    app.live_config.anim.enabled = true;
    let out_id = *app.wm.outputs.keys().next().expect("output");
    let ws_id = app.wm.outputs[&out_id].active_workspace;
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1440, 900));
    let s1 = app.alloc_surface_id();
    let w1 = app
        .wm
        .open_window(glyph_wm::WindowSpec {
            surface: s1,
            title: "editor".to_owned(),
            app_id: "repo".to_owned(),
            constraints: glyph_wm::SizeConstraints::default(),
            initial_depth: 0.0,
            takes_key_focus: true,
            workspace: Some(ws_id),
        })
        .expect("tiled window");
    // Settle any initial window/camera spawn animation so Frame 0 starts truly at 0 Hz idle.
    for _ in 0..80 {
        if !app.step_animations(1.0 / 60.0) {
            break;
        }
    }
    let dock_id = app.outputs[&out_id].hud.dock;

    let dock_entry = |app: &mut StageApp| {
        app.build_hud_for_output(out_id, None)
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock HUD entry")
    };

    // Initial resting build: expanded on left at x=0, cached, 0 Hz idle.
    let (_, r0, dl0) = dock_entry(&mut app);
    assert_eq!(r0.x, 0.0);
    assert!(r0.width >= 180.0);
    assert!(!app.output_has_pending_animation(out_id, std::time::Instant::now()));
    assert!(Arc::ptr_eq(&dl0, &dock_entry(&mut app).2));

    // Drain any boot/spawn WM effects and record `w1`'s expanded-dock width.
    let _ = app.wm.drain_effects();
    let w1_width_before = app.wm.windows[&w1].bounds.width;

    // ToggleDock collapses: WM exclusive_zone snaps to 0 immediately on Frame 0 (updating `w1`
    // once and draining its single ConfigureWindow inside `dispatch_host_key_command`, with 0
    // further ConfigureWindow effects across the entire drawer slide).
    let out_w = app.wm.outputs[&out_id].logical_size.0;
    app.dispatch_host_key_command(None, out_id, HostKeyCommand::ToggleDock);
    let w1_width_after = app.wm.windows[&w1].bounds.width;
    assert!(
        w1_width_after > w1_width_before + 40.0,
        "ToggleDock must relayout w1 to reclaimed working area on Frame 0 ({w1_width_before} -> {w1_width_after})"
    );
    assert!(app.dock_config_for(out_id).collapsed);
    assert_eq!(app.wm.working_area(out_id).x, 0.0);
    assert_eq!(app.wm.working_area(out_id).width, out_w);

    // H7: snap window/camera/WM animations right after ToggleDock so ONLY the dock drawer spring
    // remains active, proving `output_has_pending_animation` observes `is_drawer_animating()`.
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);
    assert!(
        app.output_has_pending_animation(out_id, std::time::Instant::now()),
        "H7: drawer slide alone must keep output_has_pending_animation true"
    );

    let mut now = std::time::Instant::now();
    let step_dt = std::time::Duration::from_millis(16);
    let mut saw_sliding_off_left = false;
    for _ in 0..80 {
        now += step_dt;
        app.step_animations_for_output(out_id, now);
        let (_, r, _) = dock_entry(&mut app);
        if r.x < -1.0 {
            saw_sliding_off_left = true;
        }
        // Zero additional ConfigureWindow / working-area jitter during the drawer slide.
        assert!(
            app.wm
                .drain_effects()
                .into_iter()
                .all(|e| !matches!(e, glyph_wm::WmEffect::ConfigureWindow { .. })),
            "drawer slide must emit 0 ConfigureWindow effects after Frame 0"
        );
        assert_eq!(app.wm.working_area(out_id).width, out_w);
        assert_eq!(app.wm.windows[&w1].bounds.width, w1_width_after);
        if !app.output_has_pending_animation(out_id, now) {
            break;
        }
    }
    assert!(
        saw_sliding_off_left,
        "drawer must slide smoothly off left edge"
    );
    assert!(!app.output_has_pending_animation(out_id, now));
    let (_, r_collapsed, dl_c1) = dock_entry(&mut app);
    assert_eq!(r_collapsed.x, 0.0);
    assert_eq!(r_collapsed.width, glyph_ui::DOCK_COLLAPSED_TAB_SIZE.0);
    assert!(
        Arc::ptr_eq(&dl_c1, &dock_entry(&mut app).2),
        "settled collapsed tab hits cache"
    );

    // Expanding back slides smoothly in from the left and settles cleanly to cache.
    app.dispatch_host_key_command(None, out_id, HostKeyCommand::ToggleDock);
    assert!(!app.dock_config_for(out_id).collapsed);
    assert!(app.output_has_pending_animation(out_id, now));
    for _ in 0..80 {
        now += step_dt;
        app.step_animations_for_output(out_id, now);
        if !app.output_has_pending_animation(out_id, now) {
            break;
        }
    }
    assert!(!app.output_has_pending_animation(out_id, now));
    let (_, r_expanded, dl_e1) = dock_entry(&mut app);
    assert_eq!(r_expanded.x, 0.0);
    assert!(r_expanded.width >= 180.0);
    assert!(Arc::ptr_eq(&dl_e1, &dock_entry(&mut app).2));

    // H14 + H15: disabling anim via live config reload snaps an in-flight drawer slide immediately.
    app.booted = true;
    app.dispatch_host_key_command(None, out_id, HostKeyCommand::ToggleDock);
    assert!(app.dock_for(out_id).unwrap().is_drawer_animating());
    app.apply_watched_config_text(
        br#"{"anim":{"enabled":false},"dock":{"collapsed":true}}"#,
        true,
    );
    assert!(
        !app.dock_for(out_id).unwrap().is_drawer_animating(),
        "H15: disabling anim via config reload must snap dock animations"
    );
    let (_, r_snap, _) = dock_entry(&mut app);
    assert_eq!(r_snap.width, glyph_ui::DOCK_COLLAPSED_TAB_SIZE.0);
    assert!(!app.output_has_pending_animation(out_id, now));

    // D5: pre-boot config load with `dock.collapsed: true` snaps cleanly without sliding shut.
    let dir_boot = private_dir("dock-boot-collapsed");
    let mut app_boot = test_app(&dir_boot.0);
    app_boot.live_config.anim.enabled = true;
    let boot_out = *app_boot.wm.outputs.keys().next().expect("output");
    app_boot.install_output_hud_layers(boot_out);
    app_boot.booted = false;
    app_boot.apply_watched_config_text(br#"{"dock":{"collapsed":true}}"#, true);
    assert!(
        !app_boot.dock_for(boot_out).unwrap().is_drawer_animating(),
        "D5: pre-boot collapsed dock must start at rest, not slide shut"
    );
    assert_eq!(
        app_boot.dock_for(boot_out).unwrap().drawer_open_progress(),
        0.0
    );
}

#[test]
fn stage_app_machine_fold_and_hidden_toggle_animate_smoothly_and_return_to_cached_idle() {
    let dir = private_dir("dock-list-anim");
    let mut app = test_app(&dir.0);
    app.live_config.anim.enabled = true;
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1440, 900));
    // Settle the empty-viewport fade cue so Frame 0 starts truly at 0 Hz idle.
    for _ in 0..80 {
        if !app.step_animations(1.0 / 60.0) {
            break;
        }
    }
    let local = Target::namespace("control-test");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [(
            local,
            NsState::Live(vec![fake_term("shell-a"), fake_term("shell-b")]),
        )]
        .into_iter()
        .collect(),
    });
    let dock_id = app.outputs[&out_id].hud.dock;
    let dock_dl = |app: &mut StageApp| {
        app.build_hud_for_output(out_id, None)
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock")
            .2
    };

    // Frame 0 at rest (Hidden OFF): cached and idle.
    let dl0 = dock_dl(&mut app);
    let h0 = app.outputs[&out_id]
        .dock_scroll_bounds
        .hidden_terminals
        .content_height;
    assert!(!app.output_has_pending_animation(out_id, std::time::Instant::now()));
    assert!(Arc::ptr_eq(&dl0, &dock_dl(&mut app)));

    // Toggle Hidden ON: 2 cards smoothly expand GROUPS content height monotonically to rest.
    let mut cfg = app.dock_config_for(out_id).clone();
    cfg.show_hidden_terminals = true;
    app.dock_for_mut(out_id).unwrap().set_config(cfg);
    let _ = dock_dl(&mut app);
    assert!(app.dock_for(out_id).unwrap().is_list_animating());
    assert!(app.output_has_pending_animation(out_id, std::time::Instant::now()));

    let mut heights = Vec::new();
    for _ in 0..80 {
        let still = app.step_animations(1.0 / 60.0);
        let _ = dock_dl(&mut app);
        heights.push(
            app.outputs[&out_id]
                .dock_scroll_bounds
                .hidden_terminals
                .content_height,
        );
        if !still {
            break;
        }
    }
    assert!(!app.output_has_pending_animation(out_id, std::time::Instant::now()));
    let h_open = *heights.last().unwrap();
    assert!(
        h_open > h0 + 80.0,
        "revealed 2 cards must grow height ({h0} -> {h_open})"
    );
    assert!(
        heights.iter().any(|&h| h > h0 + 10.0 && h < h_open - 10.0),
        "must emit smooth intermediate heights during reveal"
    );
    let dl_open_1 = dock_dl(&mut app);
    assert!(
        Arc::ptr_eq(&dl_open_1, &dock_dl(&mut app)),
        "settled expanded list must hit cache"
    );

    // Fold the local machine: children collapse smoothly as exiting ghosts back to header-only height.
    let local_host = app
        .dock_sidebar_model(
            &app.wm.outputs[&out_id].clone(),
            out_id,
            &app.dock_config_for(out_id).clone(),
        )
        .hidden_terminals
        .iter()
        .find(|e| e.machine.is_some() && e.is_local)
        .expect("local machine header")
        .termd_id
        .clone();
    app.dock_for_mut(out_id)
        .unwrap()
        .toggle_machine_collapsed(&local_host);
    let _ = dock_dl(&mut app);
    assert!(app.dock_for(out_id).unwrap().is_list_animating());
    let mut collapse_heights = Vec::new();
    for _ in 0..80 {
        let still = app.step_animations(1.0 / 60.0);
        let _ = dock_dl(&mut app);
        collapse_heights.push(
            app.outputs[&out_id]
                .dock_scroll_bounds
                .hidden_terminals
                .content_height,
        );
        if !still {
            break;
        }
    }
    assert!(!app.output_has_pending_animation(out_id, std::time::Instant::now()));
    let h_folded = *collapse_heights.last().unwrap();
    assert!(
        h_folded < h0,
        "folded machine must shrink below group+machine height"
    );
    assert!(
        collapse_heights
            .iter()
            .any(|&h| h > h_folded + 10.0 && h < h_open - 10.0),
        "must emit smooth intermediate heights during fold"
    );
    let dl_folded_1 = dock_dl(&mut app);
    assert!(
        Arc::ptr_eq(&dl_folded_1, &dock_dl(&mut app)),
        "settled folded list must hit cache"
    );
}

#[test]
fn stage_app_closing_surface_card_collapses_smoothly_and_anim_disabled_snaps_mid_flight() {
    let dir = private_dir("dock-surface-anim");
    let mut app = test_app(&dir.0);
    app.live_config.anim.enabled = true;
    let out_id = *app.wm.outputs.keys().next().expect("output");
    let ws_id = app.wm.outputs[&out_id].active_workspace;
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1440, 900));

    let s1 = app.alloc_surface_id();
    let s2 = app.alloc_surface_id();
    let make_spec = |surface, title: &str| glyph_wm::WindowSpec {
        surface,
        title: title.to_owned(),
        app_id: "repo".to_owned(),
        constraints: glyph_wm::SizeConstraints::default(),
        initial_depth: 0.0,
        takes_key_focus: true,
        workspace: Some(ws_id),
    };
    let w1 = app
        .wm
        .open_window(make_spec(s1, "repo-a"))
        .expect("window 1");
    let _w2 = app
        .wm
        .open_window(make_spec(s2, "repo-b"))
        .expect("window 2");
    let _ = app.build_hud_for_output(out_id, None);
    let h_two = app.outputs[&out_id]
        .dock_scroll_bounds
        .open_surfaces
        .content_height;
    assert!(!app.dock_for(out_id).unwrap().is_list_animating());

    // Closing w1 starts an exiting ghost collapse in OTHER WINDOWS.
    app.wm.dispatch(WmAction::CloseWindow(w1));
    let _ = app.build_hud_for_output(out_id, None);
    assert!(app.dock_for(out_id).unwrap().is_list_animating());
    for _ in 0..4 {
        let _ = app.step_animations(1.0 / 60.0);
        let _ = app.build_hud_for_output(out_id, None);
    }
    let h_mid = app.outputs[&out_id]
        .dock_scroll_bounds
        .open_surfaces
        .content_height;
    assert!(
        h_mid < h_two - 2.0,
        "closing surface card must shrink OTHER WINDOWS ({h_mid} vs {h_two})"
    );
    assert!(app.dock_for(out_id).unwrap().is_list_animating());

    // Disabling anim mid-flight snaps immediately on the next build.
    app.live_config.anim.enabled = false;
    let _ = app.build_hud_for_output(out_id, None);
    assert!(!app.dock_for(out_id).unwrap().is_list_animating());
    let h_one = app.outputs[&out_id]
        .dock_scroll_bounds
        .open_surfaces
        .content_height;
    assert!(h_one < h_mid);
}

#[test]
fn stage_app_group_fold_collapses_open_and_hidden_terminals_smoothly_and_peeks_hidden_only_group() {
    let dir = private_dir("dock-group-honest-fold");
    let mut app = test_app(&dir.0);
    app.live_config.anim.enabled = true;
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1440, 900));

    let local = app.terms.local.clone();
    let agents = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "agents".into(),
    };
    let bus = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "rmux-bus".into(),
    };

    // Open 2 terminals in `agents`, leave 1 hidden in `agents`, 2 hidden in `rmux-bus`,
    // and 2 hidden (0 open) in the start group `local`.
    let _ = app
        .open_terminal_window(
            agents.clone(),
            "a1".into(),
            Some("agent-one".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("open a1");
    let _ = app
        .open_terminal_window(
            agents.clone(),
            "a2".into(),
            Some("agent-two".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("open a2");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [
            (
                local.clone(),
                NsState::Live(vec![fake_term("l1"), fake_term("l2")]),
            ),
            (
                agents.clone(),
                NsState::Live(vec![fake_term("a1"), fake_term("a2"), fake_term("a3")]),
            ),
            (
                bus.clone(),
                NsState::Live(vec![fake_term("b1"), fake_term("b2")]),
            ),
        ]
        .into_iter()
        .collect(),
    });
    // Settle initial spawn/empty-cue animations so Frame 0 starts at 0 Hz idle.
    for _ in 0..80 {
        if !app.step_animations(1.0 / 60.0) {
            break;
        }
    }

    let dock_id = app.outputs[&out_id].hud.dock;
    let build_dock = |app: &mut StageApp| {
        app.build_hud_for_output(out_id, None)
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock")
            .2
    };
    let group_children = |app: &StageApp, prefix: &str| -> Vec<String> {
        let cfg = app.dock_config_for(out_id).clone();
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, out_id, |_| ("TERM".to_owned(), None));
        app.build_dock_group_entries_for(Some(out_id), Instant::now(), &windows, &cfg)
            .0
            .into_iter()
            .filter(|e| e.machine.is_none() && e.group.is_none() && e.termd_id.starts_with(prefix))
            .map(|e| e.termd_id)
            .collect()
    };
    let group_header = |app: &StageApp, key: &str| -> DockHiddenTerminalEntry {
        let cfg = app.dock_config_for(out_id).clone();
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, out_id, |_| ("TERM".to_owned(), None));
        app.build_dock_group_entries_for(Some(out_id), Instant::now(), &windows, &cfg)
            .0
            .into_iter()
            .find(|e| e.group.is_some() && e.termd_id == key)
            .unwrap_or_else(|| panic!("missing group header '{key}'"))
    };

    let agents_key = terminals::group_key(&agents);
    let bus_key = terminals::group_key(&bus);
    let local_key = terminals::group_key(&local);

    // 1. Hidden OFF: `agents` (2 open + 1 hidden) shows only its 2 open rows (`subtitle = "2"`),
    // while hidden-only `rmux-bus` and hidden-only start group `local` default to folded (`▸`).
    let _ = build_dock(&mut app);
    let h_before = app.outputs[&out_id]
        .dock_scroll_bounds
        .hidden_terminals
        .content_height;
    assert_eq!(group_header(&app, &agents_key).group, Some(false));
    assert_eq!(group_header(&app, &agents_key).subtitle, "2");
    assert_eq!(
        group_children(&app, &format!("{agents_key}/")),
        vec![format!("{agents_key}/a1"), format!("{agents_key}/a2")]
    );
    assert_eq!(group_header(&app, &bus_key).group, Some(true));
    assert_eq!(group_header(&app, &bus_key).subtitle, "2 hidden");
    assert!(group_children(&app, &format!("{bus_key}/")).is_empty());
    assert_eq!(group_header(&app, &local_key).group, Some(true));
    assert_eq!(group_header(&app, &local_key).subtitle, "2 hidden");

    // 2. Folding `agents` while Hidden is OFF collapses ALL open children smoothly (0 rows left)
    // and keeps its non-hidden-only subtitle `"2"` and truthful total hidden count (5).
    app.toggle_group_fold(out_id, &agents_key);
    assert_eq!(group_header(&app, &agents_key).group, Some(true));
    assert_eq!(group_header(&app, &agents_key).subtitle, "2");
    assert!(
        group_children(&app, &format!("{agents_key}/")).is_empty(),
        "folding a group must hide its open terminals too"
    );
    let (_, total_hidden) = app.build_dock_group_entries_for(
        Some(out_id),
        Instant::now(),
        &crate::dock::collect_dock_surfaces(&app.wm, out_id, |_| ("TERM".to_owned(), None)),
        &app.dock_config_for(out_id).clone(),
    );
    assert_eq!(
        total_hidden, 5,
        "open terminals tucked by fold must not inflate hidden count"
    );

    let _ = build_dock(&mut app);
    assert!(app.dock_for(out_id).unwrap().is_list_animating());
    let mut collapse_heights = Vec::new();
    for _ in 0..80 {
        let still = app.step_animations(1.0 / 60.0);
        let _ = build_dock(&mut app);
        collapse_heights.push(
            app.outputs[&out_id]
                .dock_scroll_bounds
                .hidden_terminals
                .content_height,
        );
        if !still {
            break;
        }
    }
    let h_folded = *collapse_heights.last().unwrap();
    assert!(
        h_folded < h_before - 70.0,
        "collapsing 2 open cards must shrink GROUPS ({h_before} -> {h_folded})"
    );
    assert!(
        collapse_heights
            .iter()
            .any(|&h| h > h_folded + 10.0 && h < h_before - 10.0),
        "group fold must animate intermediate heights"
    );

    // 3. Unfolding `agents` while Hidden is OFF restores ONLY its 2 open rows (never leaks `a3`).
    app.toggle_group_fold(out_id, &agents_key);
    assert_eq!(group_header(&app, &agents_key).group, Some(false));
    assert_eq!(
        group_children(&app, &format!("{agents_key}/")),
        vec![format!("{agents_key}/a1"), format!("{agents_key}/a2")]
    );

    // 4. Clicking hidden-only `rmux-bus` ONCE while Hidden is OFF peeks its 2 hidden terminals;
    // clicking it again folds them back cleanly. Same for hidden-only start group `local`.
    app.toggle_group_fold(out_id, &bus_key);
    assert_eq!(group_header(&app, &bus_key).group, Some(false));
    assert_eq!(group_header(&app, &bus_key).subtitle, "2");
    assert_eq!(group_header(&app, &bus_key).hidden_count, 0);
    assert_eq!(
        group_children(&app, &format!("{bus_key}/")),
        vec![format!("{bus_key}/b1"), format!("{bus_key}/b2")]
    );
    app.toggle_group_fold(out_id, &bus_key);
    assert_eq!(group_header(&app, &bus_key).group, Some(true));
    assert_eq!(group_header(&app, &bus_key).subtitle, "2 hidden");
    assert_eq!(group_header(&app, &bus_key).hidden_count, 2);
    assert!(group_children(&app, &format!("{bus_key}/")).is_empty());

    app.toggle_group_fold(out_id, &local_key);
    assert_eq!(group_header(&app, &local_key).group, Some(false));
    assert_eq!(
        group_children(&app, &format!("{local_key}/")),
        vec![format!("{local_key}/l1"), format!("{local_key}/l2")]
    );

    // 5. With Hidden ON: `agents` shows all 3 (`a1`, `a2`, `a3`, subtitle `"3"`), and folding
    // `agents` collapses all 3 while keeping subtitle `"3"` (not dimmed as hidden-only).
    let mut cfg = app.dock_config_for(out_id).clone();
    cfg.show_hidden_terminals = true;
    app.dock_for_mut(out_id).unwrap().set_config(cfg);
    assert_eq!(group_header(&app, &agents_key).subtitle, "3");
    assert_eq!(group_children(&app, &format!("{agents_key}/")).len(), 3);
    app.toggle_group_fold(out_id, &agents_key);
    assert_eq!(group_header(&app, &agents_key).group, Some(true));
    assert_eq!(group_header(&app, &agents_key).subtitle, "3");
    assert!(group_children(&app, &format!("{agents_key}/")).is_empty());
}

#[test]
fn dock_group_peek_is_ephemeral_and_fold_unfold_clears_back_to_default() {
    use glyph_port::MouseButton;

    let dir = private_dir("dock-group-peek-ephemeral");
    let mut app = test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1440, 900));

    let agents = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "agents".into(),
    };
    let bus = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "rmux-bus".into(),
    };
    let (w_a1, _) = app
        .open_terminal_window(
            agents.clone(),
            "a1".into(),
            Some("agent-one".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("open a1");
    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [
            (
                agents.clone(),
                NsState::Live(vec![fake_term("a1"), fake_term("a2")]),
            ),
            (
                bus.clone(),
                NsState::Live(vec![fake_term("b1"), fake_term("b2"), fake_term("b3")]),
            ),
        ]
        .into_iter()
        .collect(),
    });

    let agents_key = terminals::group_key(&agents);
    let bus_key = terminals::group_key(&bus);
    let dock_id = app.outputs[&out_id].hud.dock;
    let build_dock = |app: &mut StageApp| {
        app.build_hud_for_output(out_id, None)
            .into_iter()
            .find(|(id, _, _)| *id == dock_id)
            .expect("dock")
    };
    let children_of = |app: &StageApp, prefix: &str| -> Vec<String> {
        let cfg = app.dock_config_for(out_id).clone();
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, out_id, |_| ("TERM".to_owned(), None));
        app.build_dock_group_entries_for(Some(out_id), Instant::now(), &windows, &cfg)
            .0
            .into_iter()
            .filter(|e| e.machine.is_none() && e.group.is_none() && e.termd_id.starts_with(prefix))
            .map(|e| e.termd_id)
            .collect()
    };
    let header_of = |app: &StageApp, key: &str| -> DockHiddenTerminalEntry {
        let cfg = app.dock_config_for(out_id).clone();
        let windows =
            crate::dock::collect_dock_surfaces(&app.wm, out_id, |_| ("TERM".to_owned(), None));
        app.build_dock_group_entries_for(Some(out_id), Instant::now(), &windows, &cfg)
            .0
            .into_iter()
            .find(|e| e.group.is_some() && e.termd_id == key)
            .expect("group header")
    };

    // D1 path 1: under Hidden ON, fold then unfold a hidden-only group -> override returns to
    // `None`, so switching Hidden OFF collapses `rmux-bus` back cleanly.
    let mut cfg_on = app.dock_config_for(out_id).clone();
    cfg_on.show_hidden_terminals = true;
    app.dock_for_mut(out_id).unwrap().set_config(cfg_on);
    app.toggle_group_fold(out_id, &bus_key);
    assert_eq!(
        app.dock_for(out_id).unwrap().group_fold(&bus_key),
        Some(true)
    );
    app.toggle_group_fold(out_id, &bus_key);
    assert_eq!(
        app.dock_for(out_id).unwrap().group_fold(&bus_key),
        None,
        "unfolding back to default must clear the explicit override"
    );
    let mut cfg_off = app.dock_config_for(out_id).clone();
    cfg_off.show_hidden_terminals = false;
    app.dock_for_mut(out_id).unwrap().set_config(cfg_off);
    assert_eq!(header_of(&app, &bus_key).group, Some(true));
    assert_eq!(header_of(&app, &bus_key).subtitle, "3 hidden");
    assert!(children_of(&app, &format!("{bus_key}/")).is_empty());

    // D1 path 2: under Hidden OFF, fold then unfold active `agents` -> override returns to `None`;
    // later closing its last open window collapses `agents` cleanly instead of dumping hidden rows.
    app.toggle_group_fold(out_id, &agents_key);
    app.toggle_group_fold(out_id, &agents_key);
    assert_eq!(app.dock_for(out_id).unwrap().group_fold(&agents_key), None);
    app.dispatch_wm_action(WmAction::CloseWindow(w_a1));
    app.drain_wm_effects();
    assert_eq!(header_of(&app, &agents_key).group, Some(true));
    assert_eq!(header_of(&app, &agents_key).subtitle, "2 hidden");
    assert!(children_of(&app, &format!("{agents_key}/")).is_empty());

    // D1 path 3 (upgrade): a stale persisted `false` override on a hidden-only group without an
    // active peek must not render `▾` over zero rows or leak hidden terminals; one click peeks.
    app.dock_for_mut(out_id)
        .unwrap()
        .set_group_fold(bus_key.clone(), false);
    assert_eq!(header_of(&app, &bus_key).group, Some(true));
    assert!(children_of(&app, &format!("{bus_key}/")).is_empty());

    // Peeking invalidates `cached_dock` and never persists `false` into `group_folds`.
    let (_, _, dl_before_peek) = build_dock(&mut app);
    app.toggle_group_fold(out_id, &bus_key);
    assert_eq!(app.dock_for(out_id).unwrap().group_fold(&bus_key), None);
    assert!(app.dock_for(out_id).unwrap().is_group_peeked(&bus_key));
    assert_eq!(children_of(&app, &format!("{bus_key}/")).len(), 3);
    let (_, dock_rect, dl_peeked) = build_dock(&mut app);
    assert!(
        !Arc::ptr_eq(&dl_before_peek, &dl_peeked),
        "DockCacheKey must invalidate when group_peeks changes"
    );

    // J1: attaching one row (`b1`) from a peeked group keeps sibling rows visible under the
    // pointer until the group is folded or `Hidden` is toggled.
    let _ = app
        .open_terminal_window(
            bus.clone(),
            "b1".into(),
            Some("bus-one".into()),
            "running",
            SplitPlacement::Default,
            true,
        )
        .expect("open b1");
    assert_eq!(children_of(&app, &format!("{bus_key}/")).len(), 3);
    assert_eq!(header_of(&app, &bus_key).subtitle, "3");

    // Clicking the `Hidden` header pill clears the ephemeral peek (`Hidden` ON -> OFF folds back
    // to only open `b1`).
    let hb = dl_peeked
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:toggle_hidden_terminals")
        .expect("hidden pill");
    let pt = Vec2::new(
        dock_rect.x + hb.rect[0] + hb.rect[2] * 0.5,
        dock_rect.y + hb.rect[1] + hb.rect[3] * 0.5,
    );
    let ev_on = app.dock_for_mut(out_id).unwrap().on_mouse_press(
        out_id,
        pt,
        (1440.0, 900.0),
        Some(dock_rect),
        Some(&dl_peeked),
        MouseButton::Left,
    );
    let _ = app
        .dock_for_mut(out_id)
        .unwrap()
        .on_mouse_release(MouseButton::Left);
    assert!(ev_on.consumed);
    assert!(
        !app.dock_for(out_id).unwrap().is_group_peeked(&bus_key),
        "ToggleHiddenTerminals must clear ephemeral peeks"
    );
    let (_, _, dl_on) = build_dock(&mut app);
    let ev_off = app.dock_for_mut(out_id).unwrap().on_mouse_press(
        out_id,
        pt,
        (1440.0, 900.0),
        Some(dock_rect),
        Some(&dl_on),
        MouseButton::Left,
    );
    let _ = app
        .dock_for_mut(out_id)
        .unwrap()
        .on_mouse_release(MouseButton::Left);
    assert!(ev_off.consumed);
    assert!(!app.dock_config_for(out_id).show_hidden_terminals);
    assert_eq!(
        children_of(&app, &format!("{bus_key}/")),
        vec![format!("{bus_key}/b1")],
        "after Hidden ON -> OFF, only open b1 stays visible and b2/b3 tuck back cleanly"
    );

    // Changing `show_hidden_terminals` via `set_config` (Settings / `stagectl config patch`) also
    // clears ephemeral peeks.
    app.toggle_group_fold(out_id, &agents_key);
    assert!(app.dock_for(out_id).unwrap().is_group_peeked(&agents_key));
    let mut cfg_via_settings = app.dock_config_for(out_id).clone();
    cfg_via_settings.show_hidden_terminals = true;
    app.dock_for_mut(out_id)
        .unwrap()
        .set_config(cfg_via_settings);
    assert!(
        !app.dock_for(out_id).unwrap().is_group_peeked(&agents_key),
        "set_config changing show_hidden_terminals must clear ephemeral peeks"
    );
}
