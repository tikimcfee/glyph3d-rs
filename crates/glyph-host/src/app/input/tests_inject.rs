//! Synthetic input against a headless `StageApp` (no GPU, no display, no termd): the events
//! travel `handle_window_event_for_output` and the key route, and what they reach is read off
//! the palette, the dock and the spawn modal. Nothing here calls an action.

use glam::Vec2;
use glyph_port::{
    ControlCommand, ControlRequest, ControlResponse, InputButton, InputEvent, KeyAction, Modifiers,
    ScrollUnit, INPUT_INJECTION_FLAG, INPUT_MOD_CTRL, INPUT_MOD_SHIFT,
};
use glyph_ui::{DockTab, SpawnMode};
use glyph_wm::{OutputId, SplitPlacement};
use winit::event::ElementState;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

use super::inject::{key_parts_for, key_strokes, parse_input_chord, InputChord, Stroke};
use crate::app::control::tests::{private_dir, test_app};
use crate::app::tests::ScratchDir;
use crate::app::StageApp;
use crate::context_menu::MenuTarget;
use crate::fleet_bridge::{FleetBridge, FleetHostInfo};
use crate::StageModKey;

/// A headless Stage that takes synthetic input, with its one output's HUD installed.
fn injecting_app(tag: &str) -> (ScratchDir, StageApp, OutputId) {
    let dir = private_dir(tag);
    let mut app = test_app(&dir.0);
    app.opts.allow_input_injection = true;
    app.live_config.anim.enabled = false;
    let out = *app
        .wm
        .outputs
        .keys()
        .next()
        .expect("test_app has an output");
    app.install_output_hud_layers(out);
    (dir, app, out)
}

fn send(app: &mut StageApp, command: ControlCommand) -> (ControlResponse, bool) {
    app.handle_control_request(&ControlRequest { id: 9, command })
}

/// Run `event` and return its reply, or the error Stage answered with.
fn input(app: &mut StageApp, event: InputEvent) -> Result<serde_json::Value, String> {
    let (resp, mutated) = send(
        app,
        ControlCommand::Input {
            event,
            output_id: None,
        },
    );
    assert_eq!(resp.ok, mutated, "a delivered event asks for a redraw");
    match (resp.ok, resp.result, resp.error) {
        (true, Some(result), None) => Ok(result),
        (false, None, Some(error)) => Err(error),
        other => panic!("malformed reply {other:?}"),
    }
}

fn delivered(reply: &serde_json::Value) -> Vec<&str> {
    reply["delivered"]
        .as_array()
        .expect("delivered")
        .iter()
        .map(|v| v.as_str().expect("a name"))
        .collect()
}

/// Draw a frame on every output, as far as a Stage without a GPU draws one: the presentation
/// pass runs and stores its tables.
fn frame(app: &mut StageApp) {
    let outputs: Vec<OutputId> = app.wm.outputs.keys().copied().collect();
    for out in outputs {
        app.screens.mark_redraw(out);
        app.render_output(out);
    }
}

/// The `ListElements` reply as it stands: what the last frame stored.
fn list_elements(app: &mut StageApp) -> serde_json::Value {
    let (resp, mutated) = send(app, ControlCommand::ListElements { output_id: None });
    assert!(resp.ok && !mutated, "{:?}", resp.error);
    resp.result.expect("a table")
}

/// The element table after a frame.
fn elements(app: &mut StageApp) -> Vec<serde_json::Value> {
    frame(app);
    list_elements(app)["elements"]
        .as_array()
        .expect("elements")
        .clone()
}

fn element<'a>(table: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
    table
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("no element {id} in {table:#?}"))
}

fn rect_of(el: &serde_json::Value) -> [f32; 4] {
    let r = el["rect"].as_array().expect("rect");
    std::array::from_fn(|i| r[i].as_f64().expect("number") as f32)
}

fn contains(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x <= rect[0] + rect[2] && y >= rect[1] && y <= rect[1] + rect[3]
}

fn at_of(reply: &serde_json::Value) -> (f32, f32) {
    let at = reply["at"].as_array().expect("at");
    (
        at[0].as_f64().expect("x") as f32,
        at[1].as_f64().expect("y") as f32,
    )
}

/// A fleet with one local host, so the dock offers its new-agent control.
fn with_fleet(app: &mut StageApp) {
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".to_owned()),
        vec![FleetHostInfo {
            name: "workstation".to_owned(),
            is_local: true,
            up: true,
            termd_namespaces: vec!["default".into()],
        }],
        Vec::new(),
    );
}

#[test]
fn every_input_is_refused_until_stage_is_started_with_the_flag() {
    let dir = private_dir("inject-off");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().unwrap();
    app.install_output_hud_layers(out);
    assert!(!app.opts.allow_input_injection, "off by default");

    let events = [
        InputEvent::key("Mod+K"),
        InputEvent::text("x"),
        InputEvent::move_to(10.0, 10.0),
        InputEvent::click_at(10.0, 10.0),
        InputEvent::click_id("dock:tab:apps"),
        InputEvent::PointerDown {
            x: None,
            y: None,
            id: None,
            button: InputButton::Left,
        },
        InputEvent::Scroll {
            x: Some(10.0),
            y: Some(10.0),
            id: None,
            dx: 0.0,
            dy: -1.0,
            unit: ScrollUnit::Lines,
        },
    ];
    for event in events {
        let kind = event.kind();
        let (resp, mutated) = send(
            &mut app,
            ControlCommand::Input {
                event,
                output_id: None,
            },
        );
        assert!(!resp.ok && !mutated, "{kind} must be refused");
        let err = resp.error.expect("a reason");
        assert!(err.contains(INPUT_INJECTION_FLAG), "{kind}: {err}");
    }
    // Nothing arrived: no palette, no tab change, no pointer.
    assert!(!app.palette_open_on(out));
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);
    assert_eq!(app.pointer_position(out), None);
    assert_eq!(app.modifiers.modifiers(), Modifiers::default());
    // Reading the element table moves nothing, so it needs no opt-in.
    assert!(elements(&mut app)
        .iter()
        .any(|e| e["id"] == "dock:tab:apps"));
    let ports = app.list_ports();
    assert_eq!(ports["input_injection"], false);

    // The same request on the same Stage, opted in, is delivered.
    app.opts.allow_input_injection = true;
    input(&mut app, InputEvent::key("Mod+K")).expect("delivered once allowed");
    assert!(app.palette_open_on(out));
    assert_eq!(app.list_ports()["input_injection"], true);
}

#[test]
fn keys_and_text_reach_the_palette_through_the_key_route() {
    let (_dir, mut app, out) = injecting_app("inject-palette");
    assert!(!app.palette_open_on(out));

    // The palette's own keybinding, pressed as a hand presses it.
    let reply = input(&mut app, InputEvent::key("Mod+K")).unwrap();
    assert_eq!(reply["output"], out.0);
    assert_eq!(reply["kind"], "key");
    assert_eq!(
        delivered(&reply),
        [
            "key_down:SuperLeft",
            "modifiers",
            "key_down:KeyK",
            "key_up:KeyK",
            "key_up:SuperLeft",
            "modifiers",
        ]
    );
    assert!(app.palette_open_on(out), "Mod+K opens the palette");
    assert_eq!(
        app.modifiers.modifiers(),
        Modifiers::default(),
        "a tap leaves no modifier held"
    );
    assert!(
        app.swallowed_keys.is_empty(),
        "the release of a swallowed key is delivered too"
    );

    // Committed text lands in the query.
    let reply = input(&mut app, InputEvent::text("s")).unwrap();
    assert_eq!(delivered(&reply), ["ime_commit"]);
    assert_eq!(app.palette.query_text(), "s");
    // A typed key lands there too, with the letter Shift makes of it.
    input(&mut app, InputEvent::key("P")).unwrap();
    assert_eq!(app.palette.query_text(), "sp");
    input(&mut app, InputEvent::key("Shift+A")).unwrap();
    assert_eq!(app.palette.query_text(), "spA");
    input(&mut app, InputEvent::key("Backspace")).unwrap();
    input(&mut app, InputEvent::key("Backspace")).unwrap();
    assert_eq!(app.palette.query_text(), "s");

    // Arrows move the selection.
    assert!(
        app.palette.filtered().len() >= 3,
        "the query leaves rows to move through"
    );
    assert_eq!(app.palette.selected(), 0);
    input(&mut app, InputEvent::key("Down")).unwrap();
    input(&mut app, InputEvent::key("Down")).unwrap();
    assert_eq!(app.palette.selected(), 2);
    input(&mut app, InputEvent::key("Up")).unwrap();
    assert_eq!(app.palette.selected(), 1);

    // Escape closes it, and the next text goes nowhere near it.
    input(&mut app, InputEvent::key("Escape")).unwrap();
    assert!(!app.palette_open_on(out));
    assert!(!app.palette.is_open());
}

#[test]
fn a_held_modifier_stays_held_until_it_is_released() {
    let (_dir, mut app, out) = injecting_app("inject-held");
    let press = InputEvent::Key {
        key: "Shift".to_owned(),
        mods: 0,
        action: KeyAction::Press,
    };
    let reply = input(&mut app, press).unwrap();
    assert_eq!(delivered(&reply), ["key_down:ShiftLeft", "modifiers"]);
    assert!(app.modifiers.modifiers().shift);
    assert!(!app.palette_open_on(out));

    // `mods` bits add to the chord: Super arrives with the K.
    let reply = input(
        &mut app,
        InputEvent::Key {
            key: "K".to_owned(),
            mods: glyph_port::INPUT_MOD_SUPER,
            action: KeyAction::Tap,
        },
    )
    .unwrap();
    assert_eq!(delivered(&reply).len(), 6);

    let release = InputEvent::Key {
        key: "Shift".to_owned(),
        mods: 0,
        action: KeyAction::Release,
    };
    let reply = input(&mut app, release).unwrap();
    assert_eq!(delivered(&reply), ["key_up:ShiftLeft", "modifiers"]);
    assert_eq!(app.modifiers.modifiers(), Modifiers::default());
}

#[test]
fn a_chord_stage_cannot_type_is_refused_before_anything_is_delivered() {
    let (_dir, mut app, out) = injecting_app("inject-bad-chord");
    for (chord, why) in [
        ("Hyper+K", "unknown modifier 'Hyper'"),
        ("Ctrl+Nope", "unknown key 'Nope'"),
        ("Ctrl+", "malformed key chord"),
        ("+K", "malformed key chord"),
    ] {
        let err = input(&mut app, InputEvent::key(chord)).unwrap_err();
        assert!(err.contains(why), "{chord}: {err}");
    }
    assert_eq!(app.modifiers.modifiers(), Modifiers::default());
    assert!(!app.palette_open_on(out));
    let err = send(
        &mut app,
        ControlCommand::Input {
            event: InputEvent::key("K"),
            output_id: Some(OutputId(9999)),
        },
    )
    .0
    .error
    .unwrap();
    assert!(err.contains("no output 9999"), "{err}");
}

#[test]
fn clicks_by_element_id_reach_the_dock_through_the_pointer_route() {
    let (_dir, mut app, out) = injecting_app("inject-dock");
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);

    let reply = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap();
    assert_eq!(reply["kind"], "click");
    assert_eq!(
        delivered(&reply),
        ["cursor_moved", "mouse_down:left", "mouse_up:left"]
    );
    // The reply says what was hit: the layer, the id, where, and what it reads.
    let hit = &reply["hit"];
    assert_eq!(hit["layer"], "dock");
    assert_eq!(hit["id"], "dock:tab:apps");
    assert_eq!(hit["layer_id"], app.outputs[&out].hud.dock.0);
    let label = hit["label"].as_str().expect("the tab has a label");
    assert!(label.to_lowercase().contains("apps"), "label {label:?}");
    let (x, y) = at_of(&reply);
    assert!(contains(rect_of(hit), x, y), "{x},{y} in {hit}");
    assert_eq!(app.pointer_position(out), Some(Vec2::new(x, y)));
    // And the click did what a click there does.
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Apps);
    assert!(
        !app.dock_for(out).unwrap().is_pointer_active(),
        "the release ended the press"
    );

    input(&mut app, InputEvent::click_id("dock:tab:workspace")).unwrap();
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);
}

#[test]
fn the_new_agent_control_opens_the_spawn_modal_and_takes_a_typed_name() {
    let (_dir, mut app, out) = injecting_app("inject-spawn");
    // Without a fleet the dock offers a terminal instead, and the id does not resolve.
    let err = input(&mut app, InputEvent::click_id("dock:spawn_agent")).unwrap_err();
    assert!(err.contains("no element 'dock:spawn_agent'"), "{err}");
    assert!(!app.spawn_modal_open_on(out));

    with_fleet(&mut app);
    let reply = input(&mut app, InputEvent::click_id("dock:spawn_agent")).unwrap();
    assert_eq!(reply["hit"]["id"], "dock:spawn_agent");
    assert_eq!(reply["hit"]["layer"], "dock");
    assert!(app.spawn_modal_open_on(out), "the modal opened");
    assert_eq!(app.spawn_modal.mode(), SpawnMode::Agent);

    // The modal is in the table now, with absolute rects inside the output.
    let table = elements(&mut app);
    let modal: Vec<_> = table
        .iter()
        .filter(|e| e["layer"] == "spawn_modal")
        .collect();
    assert!(!modal.is_empty(), "spawn modal elements: {table:#?}");
    for el in &modal {
        let [x, y, w, h] = rect_of(el);
        assert!(
            x >= 0.0 && y >= 0.0 && x + w <= 1280.5 && y + h <= 800.5,
            "{el}"
        );
    }

    let before = app.spawn_modal.active_text().to_owned();
    input(&mut app, InputEvent::text("scout")).unwrap();
    assert_eq!(
        app.spawn_modal.active_text(),
        format!("{before}scout"),
        "typed text goes to the modal's active field"
    );
    input(&mut app, InputEvent::key("Escape")).unwrap();
    assert!(!app.spawn_modal_open_on(out), "Escape closed the modal");
}

#[test]
fn an_element_under_a_modal_is_reported_covered_and_not_clicked() {
    let (_dir, mut app, out) = injecting_app("inject-covered");
    input(&mut app, InputEvent::key("Mod+K")).unwrap();
    assert!(app.palette_open_on(out));

    let err = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap_err();
    assert!(
        err.contains("'dock dock:tab:apps' is covered") && err.contains("by palette"),
        "{err}"
    );
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);
    assert!(app.palette_open_on(out), "nothing was clicked");

    let err = input(&mut app, InputEvent::click_id("no:such:thing")).unwrap_err();
    assert!(
        err.contains("no element 'no:such:thing' on output"),
        "{err}"
    );

    // The backdrop's centre is under the card: the click lands on a part of it that shows.
    let reply = input(&mut app, InputEvent::move_to_id("palette:backdrop")).unwrap();
    assert_eq!(reply["hit"]["id"], "palette:backdrop");
    assert_eq!(reply["hit"]["layer"], "palette");
    assert_eq!(delivered(&reply), ["cursor_moved"]);
    let (x, y) = at_of(&reply);
    let card = rect_of(element(&elements(&mut app), "palette:card"));
    assert!(!contains(card, x, y), "{x},{y} is off the card {card:?}");
}

#[test]
fn points_and_separate_presses_take_the_same_route_as_a_click() {
    let (_dir, mut app, out) = injecting_app("inject-points");
    // No pointer yet: a press with no place has nowhere to go.
    let down = |x: Option<f32>, y: Option<f32>| InputEvent::PointerDown {
        x,
        y,
        id: None,
        button: InputButton::Left,
    };
    let up = InputEvent::PointerUp {
        x: None,
        y: None,
        id: None,
        button: InputButton::Left,
    };
    let err = input(&mut app, down(None, None)).unwrap_err();
    assert!(err.contains("has not been on output"), "{err}");
    let err = input(&mut app, InputEvent::click_at(5000.0, 10.0)).unwrap_err();
    assert!(err.contains("outside output"), "{err}");
    let err = input(&mut app, InputEvent::click_at(10.0, -1.0)).unwrap_err();
    assert!(err.contains("outside output"), "{err}");

    // A click at the tab's coordinates, read from the table.
    let [x, y, w, h] = rect_of(element(&elements(&mut app), "dock:tab:apps"));
    let reply = input(&mut app, InputEvent::click_at(x + w * 0.5, y + h * 0.5)).unwrap();
    assert_eq!(reply["hit"]["id"], "dock:tab:apps");
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Apps);

    // Move, press and release as three events: the press is held in between.
    let reply = input(&mut app, InputEvent::move_to_id("dock:tab:workspace")).unwrap();
    assert_eq!(delivered(&reply), ["cursor_moved"]);
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Apps);
    let reply = input(&mut app, down(None, None)).unwrap();
    assert_eq!(delivered(&reply), ["mouse_down:left"]);
    assert_eq!(reply["hit"]["id"], "dock:tab:workspace");
    assert!(app.left_mouse_down);
    let reply = input(&mut app, up).unwrap();
    assert_eq!(delivered(&reply), ["mouse_up:left"]);
    assert!(!app.left_mouse_down);
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);

    // A point on nothing says so.
    let reply = input(&mut app, InputEvent::move_to(900.0, 400.0)).unwrap();
    assert!(
        reply["hit"].is_null() || reply["hit"]["layer"] == "empty_cue",
        "{reply}"
    );
}

#[test]
fn the_wheel_scrolls_the_palette_list_under_the_pointer() {
    let (_dir, mut app, _out) = injecting_app("inject-wheel");
    input(&mut app, InputEvent::key("Mod+K")).unwrap();
    assert!(app.palette.scroll_px().abs() < f32::EPSILON);
    let reply = input(
        &mut app,
        InputEvent::Scroll {
            x: None,
            y: None,
            // A row of the list: rows cover the scroll area, and the wheel scrolls the list
            // wherever over the palette it is.
            id: Some("palette:0".to_owned()),
            dx: 0.0,
            dy: -120.0,
            unit: ScrollUnit::Pixels,
        },
    )
    .unwrap();
    assert_eq!(delivered(&reply), ["cursor_moved", "wheel"]);
    assert_eq!(reply["hit"]["layer"], "palette");
    assert!(
        app.palette.scroll_px() > 0.0,
        "the list moved: {}",
        app.palette.scroll_px()
    );
}

#[test]
fn the_table_lists_modal_layers_the_context_menu_and_title_bars_in_output_pixels() {
    let (_dir, mut app, out) = injecting_app("inject-table");
    app.screens.register_test_camera(out, (1280.0, 800.0));
    let local = app.terms.local.clone();
    let (win, _) = app
        .open_terminal_window(
            local,
            "t1".into(),
            None,
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("a terminal window");
    app.animator.snap_output(&app.wm, out);
    app.sync_and_snap_camera(out);

    // Title bars: the bar and its close button, where the window is on screen.
    let table = elements(&mut app);
    let bar = element(&table, &format!("titlebar:{}", win.0));
    let close = element(&table, &format!("close:{}", win.0));
    assert_eq!(bar["layer"], "titlebar");
    assert_eq!(bar["window"], win.0);
    assert_eq!(close["window"], win.0);
    let bar_rect = rect_of(bar);
    let close_rect = rect_of(close);
    let wm_win = &app.wm.windows[&win];
    assert!(
        (bar_rect[2] - wm_win.local_rect.width).abs() < 1.0,
        "the bar is as wide as its window: {bar_rect:?} vs {:?}",
        wm_win.local_rect
    );
    assert!(
        (bar_rect[3] - app.live_config.theme.titlebar_height).abs() < 1.0,
        "{bar_rect:?}"
    );
    assert!(
        contains(
            bar_rect,
            close_rect[0] + close_rect[2] * 0.5,
            close_rect[1] + close_rect[3] * 0.5
        ),
        "the close button is on the bar"
    );
    // The dock is on the left: the window, and so its bar, starts to its right.
    let dock = app.outputs[&out].dock_region().expect("dock drawn").rect;
    assert!(bar_rect[0] >= dock.x + dock.width - 0.5, "{bar_rect:?}");
    // The table's rect and the camera's ray agree: the point resolves to that element.
    let (pt, found) = app
        .point_on_element(out, &format!("close:{}", win.0))
        .expect("the close button shows");
    assert!(contains(close_rect, pt.x, pt.y));
    assert_eq!(found.layer, "titlebar");
    let body = app
        .element_at(
            out,
            Vec2::new(bar_rect[0] + 40.0, bar_rect[1] + bar_rect[3] + 60.0),
        )
        .expect("the window body");
    assert_eq!(
        (body.layer, body.window, body.id),
        ("window", Some(win.0), None)
    );

    // Settings: a floating modal layer, listed with its tabs.
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetSettingsWindow {
            open: true,
            tab: None,
        },
    );
    assert!(resp.ok);
    let table = elements(&mut app);
    let settings: Vec<_> = table.iter().filter(|e| e["layer"] == "settings").collect();
    assert!(
        settings
            .iter()
            .filter(|e| e["id"].as_str().unwrap().starts_with("settings:tab:"))
            .count()
            >= 3,
        "settings tabs: {settings:#?}"
    );
    let srect = app.settings.rect((1280.0, 800.0));
    for el in &settings {
        let [x, y, w, h] = rect_of(el);
        assert!(
            x >= srect.x - 0.5
                && y >= srect.y - 0.5
                && x + w <= srect.x + srect.width + 0.5
                && y + h <= srect.y + srect.height + 0.5,
            "{el} inside {srect:?}"
        );
    }
    assert!(
        settings.iter().any(|e| e["label"].is_string()),
        "settings elements carry labels"
    );
    // The same boxes are on the tree's settings layer now.
    let tree = app.build_surface_tree();
    let layers = tree["outputs"][0]["hud_layers"].as_array().unwrap();
    let tree_settings = layers.iter().find(|l| l["kind"] == "settings").unwrap();
    assert_eq!(
        tree_settings["hit_boxes"].as_array().unwrap().len(),
        settings.len()
    );
    let tree_dock = layers.iter().find(|l| l["kind"] == "dock").unwrap();
    let tab = tree_dock["hit_boxes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "dock:tab:apps")
        .unwrap();
    assert_eq!(
        tab["abs_rect"],
        element(&table, "dock:tab:apps")["rect"],
        "tree and elements agree on where the tab is"
    );
    assert!(tab["label"].is_string());
    let tree_win = &tree["outputs"][0]["workspaces"][0]["windows"][0];
    assert_eq!(
        tree_win["title_bar_hit_boxes"].as_array().unwrap().len(),
        table.iter().filter(|e| e["layer"] == "titlebar").count()
    );
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetSettingsWindow {
            open: false,
            tab: None,
        },
    );
    assert!(resp.ok);

    // The context menu: topmost, its rows labelled with what they say.
    app.open_context_menu(out, Vec2::new(600.0, 300.0), MenuTarget::Window(win));
    let table = elements(&mut app);
    assert_eq!(table[0]["layer"], "context_menu", "topmost first");
    let rows: Vec<_> = table
        .iter()
        .filter(|e| e["layer"] == "context_menu")
        .collect();
    let labels: Vec<&str> = rows.iter().filter_map(|e| e["label"].as_str()).collect();
    // A disabled row has no hit box, so it is no element.
    let model = app.context_menu.model();
    let want: Vec<String> = model
        .items
        .iter()
        .filter(|it| it.enabled)
        .map(|it| it.label.clone())
        .collect();
    assert!(want.len() >= 3, "enabled rows: {want:?}");
    assert_eq!(rows.len(), want.len(), "one element per enabled row");
    for label in &want {
        assert!(
            labels.iter().any(|l| l.contains(label.as_str())),
            "row {label:?} in {labels:?}"
        );
    }
    assert!(!table.iter().any(|e| e["layer"] == "settings"));
    // The tree names the menu's layer too (it was a plain `hud` before the table existed), with
    // the same boxes.
    let tree = app.build_surface_tree();
    let layers = tree["outputs"][0]["hud_layers"].as_array().unwrap();
    let menu = layers
        .iter()
        .find(|l| l["kind"] == "context_menu")
        .expect("the context menu's layer in the tree");
    assert_eq!(menu["hit_boxes"].as_array().unwrap().len(), rows.len());
    assert!(
        !layers.iter().any(|l| l["kind"] == "hud"),
        "no layer of this frame is left unnamed: {layers:#?}"
    );
}

/// The identity of every draw list in a table: a rebuilt table has new ones.
fn table_identity(
    regions: &[crate::input::HudHitRegion],
) -> Vec<(u64, *const glyph_ui::UiDrawList)> {
    regions
        .iter()
        .map(|r| (r.layer_id.0, std::sync::Arc::as_ptr(&r.draw_list)))
        .collect()
}

fn layer_names(reply: &serde_json::Value) -> Vec<String> {
    reply["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .map(|l| l["layer"].as_str().expect("a name").to_owned())
        .collect()
}

#[test]
fn listing_elements_reads_the_last_frame_and_runs_nothing() {
    // No opt-in: this is the command an unflagged, live Stage answers.
    let dir = private_dir("elements-read-only");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().unwrap();
    app.install_output_hud_layers(out);
    frame(&mut app);
    let before = list_elements(&mut app);
    assert!(layer_names(&before).contains(&"dock".to_owned()));
    assert_eq!(before["outputs"][0]["frame_pending"], false);

    // State moves on (the palette opens) and no frame has drawn it yet.
    let (resp, mutated) = send(&mut app, ControlCommand::TogglePalette { prefix: None });
    assert!(resp.ok && mutated);
    app.screens.mark_redraw_all();
    assert!(app.palette_open_on(out));

    // What a presentation pass, or any rebuild, would leave its mark on.
    let hit_regions = table_identity(&app.outputs[&out].hit_regions);
    let frame_layers = table_identity(&app.outputs[&out].frame_layers);
    let title_bars = app.window_titlebars.len();
    let arrange_clock = std::time::Instant::now();
    // The pass that takes a frame's dt (the arrange clock here, the world field's beside it)
    // rewrites this on every run, guests or none.
    app.live_last_arrange = Some(arrange_clock);
    let redraws = app.screens.redraw_requests(out);

    for _ in 0..3 {
        let stale = list_elements(&mut app);
        assert!(
            !layer_names(&stale).contains(&"palette".to_owned()),
            "the table is the last frame's: {:?}",
            layer_names(&stale)
        );
        assert_eq!(stale["elements"], before["elements"]);
        assert_eq!(
            stale["outputs"][0]["frame_pending"], true,
            "and it says a frame is still to come"
        );
    }
    assert_eq!(
        table_identity(&app.outputs[&out].hit_regions),
        hit_regions,
        "the table pointer routing reads is untouched"
    );
    assert_eq!(
        table_identity(&app.outputs[&out].frame_layers),
        frame_layers
    );
    assert_eq!(app.window_titlebars.len(), title_bars);
    assert_eq!(
        app.live_last_arrange,
        Some(arrange_clock),
        "no presentation pass ran: the frame's dt is the frame's"
    );
    assert_eq!(app.screens.redraw_requests(out), redraws, "no redraw asked");
    assert!(app.screens.needs_redraw(out), "the pending frame still is");

    // The frame draws the palette, and then the table has it.
    frame(&mut app);
    let after = list_elements(&mut app);
    assert!(layer_names(&after).contains(&"palette".to_owned()));
    assert_eq!(after["outputs"][0]["frame_pending"], false);
    assert_ne!(
        table_identity(&app.outputs[&out].frame_layers),
        frame_layers
    );
}

#[test]
fn pointer_input_acts_on_the_state_as_it_is_without_a_frame_or_a_guest_pass() {
    let (_dir, mut app, out) = injecting_app("inject-no-pass");
    frame(&mut app);
    // The palette opens by a command; no frame draws it before the click.
    let (resp, _) = send(&mut app, ControlCommand::TogglePalette { prefix: None });
    assert!(resp.ok);
    let arrange_clock = std::time::Instant::now();
    app.live_last_arrange = Some(arrange_clock);
    // A guest's card from the last frame: the rebuild must neither drop nor redraw it.
    let card = std::sync::Arc::new(glyph_ui::UiDrawList::new(40.0, 20.0));
    let live_layer = glyph_wm::LayerSurfaceId(StageApp::LIVE_HUD_LAYER_BASE | 1);
    app.outputs.get_mut(&out).unwrap().live_hud_cards =
        vec![crate::app::output::RenderedLiveHudCard {
            name: "clock".to_owned(),
            layer_id: live_layer,
            rect: glyph_wm::Rect2D::new(900.0, 700.0, 40.0, 20.0),
            draw_list: std::sync::Arc::clone(&card),
        }];
    app.live_hud_wants_tick = true;

    let reply = input(&mut app, InputEvent::move_to_id("palette:query")).unwrap();
    assert_eq!(reply["hit"]["id"], "palette:query");
    assert_eq!(
        app.live_last_arrange,
        Some(arrange_clock),
        "the rebuild for input is not a presentation pass"
    );
    let state = &app.outputs[&out];
    assert_eq!(state.live_hud_cards.len(), 1, "the guest's card is kept");
    assert!(std::sync::Arc::ptr_eq(
        &state.live_hud_cards[0].draw_list,
        &card
    ));
    assert!(app.live_hud_wants_tick, "and the tick it asked for");
    // It is in the table, under the palette and over the dock, and not in routing's.
    let order: Vec<u64> = state.frame_layers.iter().map(|l| l.layer_id.0).collect();
    let at = |id: glyph_wm::LayerSurfaceId| order.iter().position(|l| *l == id.0).unwrap();
    assert!(at(state.hud.dock) < at(live_layer) && at(live_layer) < at(app.palette_layer));
    assert!(!state.hit_regions.iter().any(|r| r.layer_id == live_layer));
}

/// A card Stage draws for a template, 400 by 200 in the output's top left corner, over the
/// dock's tabs: plain, or one hit box all over (`cover:all`).
fn cover_the_dock_tabs(app: &mut StageApp, with_hit_box: bool) {
    let mut root = serde_json::json!({
        "kind": "box",
        "width": { "Fixed": 400.0 },
        "height": { "Fixed": 200.0 },
        "children": [{ "kind": "text", "text": "over the dock" }]
    });
    if with_hit_box {
        root["hit_id"] = serde_json::json!("cover:all");
    }
    let (resp, _) = send(
        app,
        ControlCommand::UpsertTemplate {
            template: serde_json::json!({ "id": "cover", "offset": [0.0, 0.0], "root": root }),
        },
    );
    assert!(resp.ok, "{:?}", resp.error);
}

#[test]
fn a_card_over_a_dock_element_takes_the_press_where_routing_gives_it_one() {
    let (_dir, mut app, out) = injecting_app("inject-card-over-dock");
    let tab = rect_of(element(&elements(&mut app), "dock:tab:apps"));
    let (x, y) = (tab[0] + tab[2] * 0.5, tab[1] + tab[3] * 0.5);
    let template_layer = |app: &mut StageApp| {
        frame(app);
        list_elements(app)["layers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["layer"] == "template")
            .expect("the card is drawn")
            .clone()
    };

    // A template card with no hit box is drawn over the tab and takes no press: routing's
    // `Template` stage looks for a hit box under the pointer and finds none.
    cover_the_dock_tabs(&mut app, false);
    let card = template_layer(&mut app);
    assert!(contains(rect_of(&card), x, y), "{card} covers {x},{y}");
    let reply = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap();
    assert_eq!(reply["hit"]["id"], "dock:tab:apps", "{reply}");
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Apps);
    input(&mut app, InputEvent::click_id("dock:tab:workspace")).unwrap();
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);

    // With a hit box over the tab the card takes the press, though it is kept out of the
    // table the pointer router reads.
    cover_the_dock_tabs(&mut app, true);
    let card = template_layer(&mut app);
    assert!(
        !app.outputs[&out]
            .hit_regions
            .iter()
            .any(|r| r.layer_id.0 == card["layer_id"].as_u64().unwrap()),
        "the card is not in the router's table"
    );
    // By id: refused, naming what covers the tab.
    let err = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap_err();
    assert!(
        err.contains("'dock dock:tab:apps' is covered") && err.contains("by template cover:all"),
        "{err}"
    );
    // By point: delivered, the reply names the card's box, and the dock did not get the press.
    let reply = input(&mut app, InputEvent::click_at(x, y)).unwrap();
    assert_eq!(reply["hit"]["layer"], "template", "{reply}");
    assert_eq!(reply["hit"]["id"], "cover:all");
    assert_eq!(
        app.dock_for(out).unwrap().active_tab(),
        DockTab::Workspace,
        "routing gave the press to the card, as the reply said"
    );
    assert!(
        !app.template_pointer_captured,
        "the release ended the card's capture"
    );
    let (resp, _) = send(
        &mut app,
        ControlCommand::RemoveTemplate {
            id: "cover".to_owned(),
        },
    );
    assert!(resp.ok);

    // A guest's card takes a press anywhere on it: routing's `Template` stage again.
    frame(&mut app);
    app.outputs.get_mut(&out).unwrap().live_hud_cards =
        vec![crate::app::output::RenderedLiveHudCard {
            name: "guest".to_owned(),
            layer_id: glyph_wm::LayerSurfaceId(StageApp::LIVE_HUD_LAYER_BASE | 1),
            rect: glyph_wm::Rect2D::new(0.0, 0.0, 400.0, 200.0),
            draw_list: std::sync::Arc::new(glyph_ui::UiDrawList::new(400.0, 200.0)),
        }];
    let err = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap_err();
    assert!(err.contains("by live"), "{err}");
    let reply = input(&mut app, InputEvent::click_at(x, y)).unwrap();
    assert_eq!(reply["hit"]["layer"], "live", "{reply}");
    assert!(
        reply["hit"]["id"].is_null(),
        "on the card, on none of its boxes"
    );
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);
    assert!(
        !app.live_pointer_captured,
        "the release ended the guest card's capture"
    );
}

#[test]
fn the_perf_hud_takes_a_press_on_its_card_and_passes_one_beside_it() {
    let (_dir, mut app, out) = injecting_app("inject-perf-hud");
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetDebugOverlay {
            flags: glyph_port::DebugOverlayFlags {
                perf_hud: true,
                ..glyph_port::DebugOverlayFlags::default()
            },
        },
    );
    assert!(resp.ok);
    frame(&mut app);
    let card = app.outputs[&out]
        .perf_hud
        .as_ref()
        .and_then(|dl| dl.rects.first())
        .expect("the perf HUD draws a card")
        .rect;
    let on_card = (card[0] + card[2] * 0.5, card[1] + card[3] * 0.5);
    let reply = input(&mut app, InputEvent::move_to(on_card.0, on_card.1)).unwrap();
    assert_eq!(reply["hit"]["layer"], "perf_hud", "{reply}");
    let down = InputEvent::PointerDown {
        x: None,
        y: None,
        id: None,
        button: InputButton::Left,
    };
    input(&mut app, down).unwrap();
    assert!(
        app.perf_hud_pointer_captured,
        "routing's PerfHud stage took the press the reply put on the card"
    );
    let up = InputEvent::PointerUp {
        x: None,
        y: None,
        id: None,
        button: InputButton::Left,
    };
    input(&mut app, up).unwrap();

    // The layer spans the output; off the card it takes nothing.
    let dock_tab = rect_of(element(&elements(&mut app), "dock:tab:apps"));
    assert!(!contains(card, dock_tab[0] + 4.0, dock_tab[1] + 4.0));
    let reply = input(&mut app, InputEvent::click_id("dock:tab:apps")).unwrap();
    assert_eq!(reply["hit"]["id"], "dock:tab:apps");
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Apps);
    // Its close button is an element like any other.
    let reply = input(&mut app, InputEvent::click_id("close_perf_hud")).unwrap();
    assert_eq!(reply["hit"]["layer"], "perf_hud");
    assert!(!app.debug_overlay.perf_hud, "the click closed it");
}

#[test]
fn the_host_checks_an_event_itself_whatever_the_client_did() {
    let (_dir, mut app, out) = injecting_app("inject-host-validate");
    // A client that skips `stagectl`'s checks sends these as they are.
    let click = |count: u8| InputEvent::Click {
        x: Some(10.0),
        y: Some(10.0),
        id: None,
        button: InputButton::Left,
        count,
    };
    let scroll = |dx: f32, dy: f32| InputEvent::Scroll {
        x: Some(10.0),
        y: Some(10.0),
        id: None,
        dx,
        dy,
        unit: ScrollUnit::Lines,
    };
    let key = |mods: u8| InputEvent::Key {
        key: "Mod+K".to_owned(),
        mods,
        action: KeyAction::Tap,
    };
    let bad = [
        (click(0), "count must be"),
        (click(200), "count must be"),
        (scroll(f32::NAN, 0.0), "finite"),
        (scroll(0.0, f32::INFINITY), "finite"),
        (InputEvent::move_to(f32::NAN, 1.0), "finite"),
        (key(0x80), "unknown bits"),
        (InputEvent::text(""), "must not be empty"),
        (
            InputEvent::text("x".repeat(glyph_port::MAX_INPUT_TEXT_BYTES + 1)),
            "over the limit",
        ),
        (
            InputEvent::PointerMove {
                x: None,
                y: None,
                id: None,
            },
            "give a point",
        ),
        (
            InputEvent::Click {
                x: Some(1.0),
                y: Some(1.0),
                id: Some("dock:tab:apps".to_owned()),
                button: InputButton::Left,
                count: 1,
            },
            "not both",
        ),
    ];
    for (event, why) in bad {
        let kind = event.kind();
        let err = input(&mut app, event).expect_err(kind);
        assert!(err.contains(why), "{kind}: {err}");
    }
    // Nothing of any of them arrived.
    assert_eq!(app.pointer_position(out), None);
    assert!(!app.left_mouse_down);
    assert!(!app.palette_open_on(out));
    assert_eq!(app.modifiers.modifiers(), Modifiers::default());
    assert_eq!(app.dock_for(out).unwrap().active_tab(), DockTab::Workspace);
}

#[test]
fn cards_stay_out_of_the_table_the_pointer_router_reads_whoever_writes_it() {
    let (_dir, mut app, out) = injecting_app("inject-hit-table-filter");
    cover_the_dock_tabs(&mut app, true);
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetDebugOverlay {
            flags: glyph_port::DebugOverlayFlags {
                perf_hud: true,
                ..glyph_port::DebugOverlayFlags::default()
            },
        },
    );
    assert!(resp.ok);
    let template_layer = app.templates["cover"].0;
    let perf_layer = app.perf_hud_layer;
    let live_layer = glyph_wm::LayerSurfaceId(StageApp::LIVE_HUD_LAYER_BASE | 7);
    let kept_out = [template_layer, perf_layer, live_layer];
    let check = |app: &StageApp, writer: &str, drawn: &[glyph_wm::LayerSurfaceId]| {
        let state = &app.outputs[&out];
        for layer in drawn {
            assert!(
                state.frame_layers.iter().any(|l| l.layer_id == *layer),
                "{writer}: layer {} is drawn, so the check below is of something",
                layer.0
            );
        }
        for region in &state.hit_regions {
            assert!(
                !kept_out.contains(&region.layer_id),
                "{writer}: layer {} reached the router's table",
                region.layer_id.0
            );
        }
        assert!(
            state
                .hit_regions
                .iter()
                .any(|r| r.layer_id == state.hud.dock),
            "{writer}: the dock is in it"
        );
    };

    // Writer one: a frame.
    frame(&mut app);
    check(&app, "a frame", &[template_layer, perf_layer]);

    // Writer two: the rebuild a pointer event starts with, here with a guest's card to carry.
    app.outputs.get_mut(&out).unwrap().live_hud_cards =
        vec![crate::app::output::RenderedLiveHudCard {
            name: "guest".to_owned(),
            layer_id: live_layer,
            rect: glyph_wm::Rect2D::new(600.0, 600.0, 50.0, 50.0),
            draw_list: std::sync::Arc::new(glyph_ui::UiDrawList::new(50.0, 50.0)),
        }];
    input(&mut app, InputEvent::move_to(900.0, 500.0)).unwrap();
    check(&app, "the input rebuild", &kept_out);

    // And the one function both go through, given a guest's layer directly.
    let dl = std::sync::Arc::new(glyph_ui::UiDrawList::new(10.0, 10.0));
    let rect = glyph_wm::Rect2D::new(0.0, 0.0, 10.0, 10.0);
    let dock = app.outputs[&out].hud.dock;
    app.store_frame_tables(
        out,
        &[],
        &[
            (dock, rect, std::sync::Arc::clone(&dl)),
            (live_layer, rect, std::sync::Arc::clone(&dl)),
            (template_layer, rect, std::sync::Arc::clone(&dl)),
            (perf_layer, rect, dl),
        ],
    );
    check(&app, "store_frame_tables", &kept_out);
    assert_eq!(app.outputs[&out].hit_regions.len(), 1);
}

#[test]
fn a_ui_tape_event_is_an_input_event_as_serialized() {
    let mut tape = glyph_ui::UiTape::new();
    tape.move_to(12.0, 34.0)
        .click(56.0, 78.0)
        .scroll(1.0, 2.0, 0.0, -3.0)
        .type_text("hello")
        .key("Escape", 0)
        .key("P", INPUT_MOD_CTRL | INPUT_MOD_SHIFT);
    let got: Vec<InputEvent> = tape
        .events
        .iter()
        .map(|ev| {
            let json = serde_json::to_string(ev).unwrap();
            let parsed: InputEvent =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("{json}: {e}"));
            assert_eq!(parsed.validate(), Ok(()), "{json}");
            parsed
        })
        .collect();
    let left = InputButton::Left;
    assert_eq!(
        got,
        vec![
            InputEvent::move_to(12.0, 34.0),
            InputEvent::PointerDown {
                x: Some(56.0),
                y: Some(78.0),
                id: None,
                button: left,
            },
            InputEvent::PointerUp {
                x: Some(56.0),
                y: Some(78.0),
                id: None,
                button: left,
            },
            InputEvent::Scroll {
                x: Some(1.0),
                y: Some(2.0),
                id: None,
                dx: 0.0,
                dy: -3.0,
                unit: ScrollUnit::Lines,
            },
            InputEvent::text("hello"),
            InputEvent::key("Escape"),
            InputEvent::Key {
                key: "P".to_owned(),
                mods: INPUT_MOD_CTRL | INPUT_MOD_SHIFT,
                action: KeyAction::Tap,
            },
        ]
    );
    // The kinds a live Stage has no use for do not parse, rather than being dropped.
    for ev in [
        glyph_ui::UiEvent::Resize {
            width: 1.0,
            height: 1.0,
        },
        glyph_ui::UiEvent::Tick { dt_secs: 0.1 },
    ] {
        let json = serde_json::to_string(&ev).unwrap();
        assert!(serde_json::from_str::<InputEvent>(&json).is_err(), "{json}");
    }
}

#[test]
fn chords_parse_as_keybindings_do_with_mod_and_bare_modifiers() {
    let none = Modifiers::default();
    let chord = |raw: &str, wm| parse_input_chord(raw, 0, wm).unwrap();
    let sup = StageModKey::Super;
    assert_eq!(
        chord("k", sup),
        InputChord {
            mods: none,
            code: Some(KeyCode::KeyK)
        }
    );
    assert_eq!(
        chord("Mod+K", sup),
        InputChord {
            mods: Modifiers {
                super_key: true,
                ..none
            },
            code: Some(KeyCode::KeyK)
        }
    );
    assert_eq!(
        chord("mod+shift+k", StageModKey::CtrlAlt),
        InputChord {
            mods: Modifiers {
                ctrl: true,
                alt: true,
                shift: true,
                super_key: false
            },
            code: Some(KeyCode::KeyK)
        }
    );
    assert_eq!(
        chord("Ctrl + Alt", sup),
        InputChord {
            mods: Modifiers {
                ctrl: true,
                alt: true,
                ..none
            },
            code: None
        }
    );
    for (raw, code) in [
        ("Down", KeyCode::ArrowDown),
        ("esc", KeyCode::Escape),
        ("Enter", KeyCode::Enter),
        ("+", KeyCode::NumpadAdd),
        ("-", KeyCode::Minus),
        ("F5", KeyCode::F5),
    ] {
        assert_eq!(chord(raw, sup).code, Some(code), "{raw}");
        assert_eq!(chord(raw, sup).mods, none, "{raw}");
    }
    assert_eq!(
        chord("Ctrl++", sup),
        InputChord {
            mods: Modifiers { ctrl: true, ..none },
            code: Some(KeyCode::NumpadAdd)
        }
    );
    assert_eq!(
        parse_input_chord("K", INPUT_MOD_CTRL | INPUT_MOD_SHIFT, sup).unwrap(),
        InputChord {
            mods: Modifiers {
                ctrl: true,
                shift: true,
                ..none
            },
            code: Some(KeyCode::KeyK)
        }
    );
    for bad in [
        "",
        " ",
        "Ctrl+",
        "+K",
        "Ctrl++K",
        "Hyper+K",
        "Ctrl+Nope",
        "K+Ctrl+X+",
    ] {
        assert!(parse_input_chord(bad, 0, sup).is_err(), "{bad:?}");
    }
}

#[test]
fn a_tap_is_modifiers_down_key_down_key_up_modifiers_up_with_reports_between() {
    let chord = InputChord {
        mods: Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            super_key: false,
        },
        code: Some(KeyCode::KeyP),
    };
    let describe = |strokes: Vec<Stroke>| -> Vec<String> {
        strokes
            .into_iter()
            .map(|s| match s {
                Stroke::Key(p) => {
                    let PhysicalKey::Code(code) = p.physical_key else {
                        panic!("unidentified key");
                    };
                    assert!(!p.repeat);
                    format!(
                        "{}{code:?}",
                        if p.state == ElementState::Pressed {
                            "+"
                        } else {
                            "-"
                        }
                    )
                }
                Stroke::Modifiers(m) => {
                    let mut names = Vec::new();
                    if m.contains(ModifiersState::CONTROL) {
                        names.push("ctrl");
                    }
                    if m.contains(ModifiersState::SHIFT) {
                        names.push("shift");
                    }
                    format!("mods[{}]", names.join(","))
                }
            })
            .collect()
    };
    let press = [
        "+ControlLeft",
        "mods[ctrl]",
        "+ShiftLeft",
        "mods[ctrl,shift]",
        "+KeyP",
    ];
    let release = [
        "-KeyP",
        "-ShiftLeft",
        "mods[ctrl]",
        "-ControlLeft",
        "mods[]",
    ];
    assert_eq!(describe(key_strokes(chord, KeyAction::Press)), press);
    assert_eq!(describe(key_strokes(chord, KeyAction::Release)), release);
    assert_eq!(
        describe(key_strokes(chord, KeyAction::Tap)),
        [press.as_slice(), release.as_slice()].concat()
    );
}

#[test]
fn a_key_reports_what_a_us_keyboard_types_for_it() {
    let none = Modifiers::default();
    let shift = Modifiers {
        shift: true,
        ..none
    };
    let ctrl = Modifiers { ctrl: true, ..none };
    let typed = |code, mods| {
        let p = key_parts_for(code, mods, true);
        (p.logical_key.clone(), p.text.map(|t| t.to_string()))
    };
    let ch = |s: &str| Key::Character(s.into());
    assert_eq!(typed(KeyCode::KeyK, none), (ch("k"), Some("k".into())));
    assert_eq!(typed(KeyCode::KeyK, shift), (ch("K"), Some("K".into())));
    assert_eq!(typed(KeyCode::Digit1, shift), (ch("!"), Some("!".into())));
    assert_eq!(typed(KeyCode::Slash, shift), (ch("?"), Some("?".into())));
    assert_eq!(typed(KeyCode::Minus, none), (ch("-"), Some("-".into())));
    assert_eq!(typed(KeyCode::Numpad7, shift), (ch("7"), Some("7".into())));
    // Under Ctrl a letter's text is its control character, as xkb reports it.
    assert_eq!(typed(KeyCode::KeyC, ctrl), (ch("c"), Some("\u{3}".into())));
    assert_eq!(typed(KeyCode::Digit1, ctrl), (ch("1"), None));
    assert_eq!(
        typed(KeyCode::Enter, none),
        (Key::Named(NamedKey::Enter), Some("\r".into()))
    );
    assert_eq!(
        typed(KeyCode::Space, none),
        (Key::Named(NamedKey::Space), Some(" ".into()))
    );
    assert_eq!(
        typed(KeyCode::ArrowDown, none),
        (Key::Named(NamedKey::ArrowDown), None)
    );
    assert_eq!(typed(KeyCode::F12, none), (Key::Named(NamedKey::F12), None));
    // A release types nothing.
    let up = key_parts_for(KeyCode::KeyK, none, false);
    assert_eq!(up.state, ElementState::Released);
    assert_eq!(up.text, None);
    assert_eq!(up.logical_key, ch("k"));
    // Stage's own reading of the parts: the W3C key and what the press typed.
    let glyph_port::SurfaceInput::Key {
        key, code, text, ..
    } = key_parts_for(KeyCode::KeyC, ctrl, true).to_surface_input(ctrl)
    else {
        panic!("a key");
    };
    assert_eq!(
        (key.as_str(), code.as_deref(), text.as_deref()),
        ("c", Some("KeyC"), Some("c"))
    );
}

/// The script model the `ui_drive` example runs, shared with it by path.
#[path = "../../../examples/ui_drive/script.rs"]
mod ui_drive_script;

/// Run a shipped `ui_drive` script against a headless Stage: its input through the control
/// command, its expectations against the element table and tree as the example reads them.
/// Waits and pictures are the live run's; here every expectation must hold at once.
fn replay(script_json: &str, tag: &str) -> (usize, usize) {
    use ui_drive_script::{Script, Step};

    let script = Script::parse(script_json).expect("a valid script");
    let (_dir, mut app, _out) = injecting_app(tag);
    if script.fleet {
        with_fleet(&mut app);
    }
    let (mut inputs, mut expects) = (0, 0);
    for (idx, step) in script.steps.iter().enumerate() {
        match step {
            Step::Input(event) => {
                input(&mut app, event.clone())
                    .unwrap_or_else(|e| panic!("{} step {}: {e}", script.name, idx + 1));
                inputs += 1;
            }
            Step::Expect(want) => {
                // The example waits for a frame; here one is drawn.
                frame(&mut app);
                let table = list_elements(&mut app);
                let tree = app.build_surface_tree();
                let unmet = want.unmet(&table, &tree);
                assert!(
                    unmet.is_empty(),
                    "{} step {}: {unmet:?}",
                    script.name,
                    idx + 1
                );
                expects += 1;
            }
            Step::Control(command) => {
                let command: ControlCommand =
                    serde_json::from_value(command.clone()).expect("a control command");
                assert!(send(&mut app, command).0.ok);
            }
            Step::WaitStill(_) | Step::Shot(_) => {}
        }
    }
    (inputs, expects)
}

#[test]
fn the_shipped_palette_tour_holds_against_a_headless_stage() {
    let (inputs, expects) = replay(
        include_str!("../../../../../tools/ui-drive/palette-tour.json"),
        "tour-palette",
    );
    assert_eq!((inputs, expects), (5, 5));
}

#[test]
fn the_shipped_dock_tour_holds_against_a_headless_stage() {
    let (inputs, expects) = replay(
        include_str!("../../../../../tools/ui-drive/dock-tour.json"),
        "tour-dock",
    );
    assert_eq!((inputs, expects), (6, 6));
}

#[test]
fn a_script_that_cannot_run_is_refused_with_the_step_and_the_reason() {
    use ui_drive_script::Script;

    let script = |steps: &str| format!(r#"{{"name": "t", "steps": [{steps}]}}"#);
    let bad = [
        (script(""), "at least one step"),
        (
            script(r#"{"input": {"kind": "pointer_move"}}"#),
            "step 1: pointer_move: give a point",
        ),
        (
            script(r#"{"shot": {"name": "a"}}, {"shot": {"name": "a"}}"#),
            "step 2: shot name 'a' is used twice",
        ),
        (
            script(r#"{"shot": {"name": "../a"}}"#),
            "step 1: shot name '../a'",
        ),
        (
            script(r#"{"shot": {"name": "b", "differs_from": "a"}}"#),
            "not an earlier shot",
        ),
        (script(r#"{"expect": {}}"#), "expect asks for nothing"),
        (
            script(r#"{"expect": {"layers": ["dock"], "timeout_ms": 0}}"#),
            "timeout_ms must be",
        ),
        (
            script(r#"{"control": {"type": "input"}}"#),
            "use the step made for it",
        ),
        (script(r#"{"control": {}}"#), "needs a command"),
        (script(r#"{"sleep": {"ms": 5}}"#), "not a script"),
        (
            script(r#"{"input": {"kind": "key", "key": "A"}, "shot": {"name": "a"}}"#),
            "not a script",
        ),
        (
            r#"{"name": "has space", "steps": [{"wait_still": {}}]}"#.to_owned(),
            "script name",
        ),
        (r#"{"name": "t", "stepz": []}"#.to_owned(), "not a script"),
    ];
    for (text, why) in bad {
        let err = Script::parse(&text).expect_err(&text);
        assert!(err.contains(why), "{text}: {err}");
    }
    let ok = Script::parse(&script(
        r#"{"wait_still": {}}, {"shot": {"name": "a"}}, {"shot": {"name": "b", "differs_from": "a"}}"#,
    ))
    .expect("a valid script");
    assert_eq!(ok.shot_names(), ["a", "b"]);
}

#[test]
fn an_expectation_names_each_condition_that_does_not_hold() {
    use ui_drive_script::Expect;

    let (_dir, mut app, _out) = injecting_app("expect-unmet");
    frame(&mut app);
    let table = list_elements(&mut app);
    let tree = app.build_surface_tree();
    let want: Expect = serde_json::from_value(serde_json::json!({
        "elements": ["dock:tab:apps", "palette:query"],
        "no_elements": ["dock:tab:workspace", "no:such"],
        "layers": ["dock", "palette"],
        "no_layers": ["dock", "settings"],
        "labels": [
            { "id": "dock:tab:apps", "contains": "pps" },
            { "id": "dock:tab:apps", "contains": "zzz" },
            { "layer": "palette", "contains": "x" }
        ],
        "layer_fields": [
            { "layer": "dock", "field": "active_tab", "equals": "workspace" },
            { "layer": "dock", "field": "active_tab", "equals": "apps" }
        ]
    }))
    .unwrap();
    let unmet = want.unmet(&table, &tree);
    let has = |needle: &str| unmet.iter().any(|u| u.contains(needle));
    assert_eq!(unmet.len(), 7, "{unmet:#?}");
    assert!(has("no element 'palette:query'"));
    assert!(has("element 'dock:tab:workspace' is there"));
    assert!(has("no layer 'palette'"));
    assert!(has("layer 'dock' is there"));
    assert!(has("no label of element 'dock:tab:apps' contains \"zzz\""));
    assert!(has("no label of layer 'palette' contains \"x\""));
    assert!(has("layer 'dock' has no active_tab == \"apps\""));
}

/// What `ui_drive` decides before it starts anything, shared with it by path.
#[path = "../../../examples/ui_drive/plan.rs"]
mod ui_drive_plan;

#[test]
fn ui_drive_starts_nothing_without_a_display_named_on_its_command_line() {
    use std::path::Path;

    use clap::Parser as _;
    use ui_drive_plan::{Args, Plan, STAGE_ENV_REMOVED};

    let runtime = Path::new("/run/user/1234");
    let there =
        |p: &Path| p == Path::new("/run/user/1234/ui-drive-1") || p == Path::new("/abs/sock");
    let parse = |argv: &[&str]| {
        Args::try_parse_from(std::iter::once("ui_drive").chain(argv.iter().copied()))
            .unwrap_or_else(|e| panic!("{argv:?}: {e}"))
    };
    let plan = |argv: &[&str]| parse(argv).plan(Some(runtime), there);

    // A script or a hold with no display: refused, and the message says nothing was started.
    for argv in [
        &["--script", "tour.json"][..],
        &["--hold", "30"],
        &["--hold", "30", "--no-input-injection", "--fleet"],
        &["--script", "tour.json", "--wayland-display", ""],
        &["--script", "tour.json", "--wayland-display", "  "],
    ] {
        let err = plan(argv).expect_err("no display, no Stage");
        assert!(
            err.contains("--wayland-display") && err.contains("Nothing was started"),
            "{argv:?}: {err}"
        );
    }
    // The decision takes the command line and where sockets are, and no environment: the
    // display a shell carries is not something it can fall back to.
    let named = ["--script", "tour.json", "--wayland-display"];
    assert_eq!(
        plan(&[named[0], named[1], named[2], "ui-drive-1"]),
        Ok(Plan::Start {
            wayland_display: "ui-drive-1".to_owned()
        })
    );
    assert_eq!(
        plan(&["--hold", "5", "--wayland-display", "/abs/sock"]),
        Ok(Plan::Start {
            wayland_display: "/abs/sock".to_owned()
        })
    );
    // A display that is not there (a typo, or the wrapper was forgotten): refused.
    let err = plan(&[named[0], named[1], named[2], "wayland-9"]).unwrap_err();
    assert!(
        err.contains("no Wayland socket at /run/user/1234/wayland-9")
            && err.contains("nothing was started"),
        "{err}"
    );
    let err = plan(&[named[0], named[1], named[2], "../x/sock"]).unwrap_err();
    assert!(
        err.contains("neither a socket name nor an absolute path"),
        "{err}"
    );
    let err = parse(&[named[0], named[1], named[2], "ui-drive-1"])
        .plan(None, there)
        .unwrap_err();
    assert!(err.contains("XDG_RUNTIME_DIR is not set"), "{err}");
    // Reading a script needs no display and starts nothing.
    assert_eq!(plan(&["--script", "tour.json", "--check"]), Ok(Plan::Check));

    // Flags that belong to a hold are refused elsewhere, check or not.
    for flag in ["--fleet", "--keep-boot-terminal", "--no-input-injection"] {
        for rest in [&["--wayland-display", "ui-drive-1"][..], &["--check"]] {
            let argv: Vec<&str> = ["--script", "tour.json", flag]
                .into_iter()
                .chain(rest.iter().copied())
                .collect();
            let err = plan(&argv).expect_err(flag);
            assert!(err.contains("go with --hold"), "{argv:?}: {err}");
        }
    }
    // What clap itself refuses.
    for argv in [
        &[][..],
        &["--hold", "0"],
        &["--hold", "3601"],
        &["--hold", "5", "--script", "tour.json"],
        &["--hold", "5", "--check"],
        &["--script"],
    ] {
        assert!(
            Args::try_parse_from(std::iter::once("ui_drive").chain(argv.iter().copied())).is_err(),
            "{argv:?}"
        );
    }
    // The defaults, and that nothing here reads a display from anywhere else.
    let args = parse(&["--script", "tour.json", "--wayland-display", "ui-drive-1"]);
    assert_eq!(args.script.as_deref(), Some(Path::new("tour.json")));
    assert_eq!(
        (args.hold, args.deadline_secs, args.check),
        (None, 150, false)
    );
    assert!(args.out.is_none() && args.stage_bin.is_none());
    assert!(!args.fleet && !args.keep_boot_terminal && !args.no_input_injection);
    assert_eq!(args.wayland_display.as_deref(), Some("ui-drive-1"));
    // Stage is given that display and loses every other way to one.
    for var in ["DISPLAY", "WAYLAND_SOCKET"] {
        assert!(
            STAGE_ENV_REMOVED.contains(&var),
            "{var} must not reach Stage"
        );
    }
    assert!(
        !STAGE_ENV_REMOVED.contains(&"WAYLAND_DISPLAY")
            && !STAGE_ENV_REMOVED.contains(&"XDG_RUNTIME_DIR"),
        "the named display is set, and its socket's directory is needed to reach it"
    );
}

#[test]
fn ui_drive_sends_no_input_until_it_saw_the_boot_shell_appear_and_go() {
    use ui_drive_plan::{BootShell::*, BootTerminalStep as Step, BootTerminalWatch};

    let fail = |step: Step, words: &[&str]| {
        let Step::Fail(why) = step else {
            panic!("expected a failure, got {step:?}");
        };
        for word in words {
            assert!(why.contains(word), "{why}");
        }
        assert!(why.contains("no input was sent"), "{why}");
    };

    // The usual run: nothing, its window, its terminal listed (stop it), still there, gone.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Absent, false), Step::Wait);
    assert!(!watch.seen());
    assert_eq!(watch.step(Opening, false), Step::Wait);
    assert!(watch.seen(), "the window is the first sight of it");
    // A window whose terminal is not listed is not stopped: its group is not live yet, and
    // a stop sent now is refused (the first live run of this did exactly that).
    assert_eq!(watch.step(Opening, false), Step::Wait);
    assert_eq!(watch.step(Listed, false), Step::Stop);
    // Until the group took the stop, a listed terminal is offered for stopping again.
    assert_eq!(watch.step(Listed, false), Step::Stop);
    watch.stop_sent();
    assert_eq!(watch.step(Listed, false), Step::Wait);
    assert_eq!(watch.step(Opening, false), Step::Wait);
    assert_eq!(watch.step(Absent, false), Step::Done);

    // It never appears: a failure, not "nothing to stop". It may open a moment later.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Absent, false), Step::Wait);
    fail(watch.step(Absent, true), &["did not appear"]);

    // Its window comes and its terminal never does.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Opening, false), Step::Wait);
    fail(watch.step(Opening, true), &["never listed its terminal"]);

    // Its window comes and goes with nothing stopped: nothing is known to be gone for good.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Opening, false), Step::Wait);
    assert_eq!(watch.step(Absent, false), Step::Wait);
    fail(
        watch.step(Absent, true),
        &["went before its shell could be stopped"],
    );

    // Gone without a stop is never done, however long it stays gone.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Listed, false), Step::Stop);
    assert_eq!(watch.step(Absent, false), Step::Wait);
    assert_ne!(watch.step(Absent, true), Step::Done);

    // Listed at the last moment: still stopped.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Listed, true), Step::Stop);
    watch.stop_sent();
    assert_eq!(watch.step(Absent, true), Step::Done);

    // Stopped, and it does not go.
    let mut watch = BootTerminalWatch::default();
    assert_eq!(watch.step(Listed, false), Step::Stop);
    watch.stop_sent();
    assert_eq!(watch.step(Listed, false), Step::Wait);
    fail(watch.step(Listed, true), &["did not stop"]);
}

#[test]
fn a_run_of_ui_drive_has_a_scratch_name_no_later_run_gets() {
    use ui_drive_plan::scratch_name;

    let a = scratch_name(4242, 0x1234_5678_9abc);
    assert_eq!(a, "ui-drive-4242-789abc");
    // The same process id at another moment is another name.
    assert_ne!(a, scratch_name(4242, 0x1234_5678_9abd));
    assert_ne!(a, scratch_name(4243, 0x1234_5678_9abc));
    // Plain, and short enough for a socket path under /tmp (about a hundred bytes hold one).
    let longest = scratch_name(u32::MAX, u128::MAX);
    assert!(longest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-'));
    assert!(format!("/tmp/{longest}/td/termd-{longest}.sock.lock").len() < 100);
}
