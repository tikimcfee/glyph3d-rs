//! The context menu and terminal rename against a `StageApp`: headless (no GPU, no termd) for
//! the menu's flow, and against a real `g3d-termd` for the label's round trip.

use std::time::Instant;

use glam::Vec2;
use glyph_port::{ControlCommand, ControlRequest, MouseButton};
use glyph_wm::{LayerSurfaceId, OutputId, SplitPlacement, SurfaceId, WindowId};
use term_session::{NsState, Snapshot, TermInfo};

use crate::app::control::tests::{private_dir, test_app};
use crate::app::hud::OutputHudIds;
use crate::app::output::OutputState;
use crate::app::terminals::group_key;
use crate::app::StageApp;
use crate::context_menu::MenuTarget;
use crate::input::HudHitRegion;
use crate::kill_arm::ArmedKillTarget;
use crate::palette::PaletteOutcome;

/// `app`'s one output, with HUD state so drawn layers can be hit-tested.
fn output(app: &mut StageApp) -> OutputId {
    let out = *app
        .wm
        .outputs
        .keys()
        .next()
        .expect("test_app has an output");
    app.outputs.entry(out).or_insert_with(|| {
        OutputState::new(OutputHudIds {
            dock: LayerSurfaceId(900),
            minimap: LayerSurfaceId(901),
        })
    });
    out
}

fn open_terminal(app: &mut StageApp, id: &str) -> (WindowId, SurfaceId) {
    let local = app.terms.local.clone();
    app.open_terminal_window(
        local,
        id.into(),
        None,
        "ready",
        SplitPlacement::Default,
        true,
    )
    .expect("a terminal window")
}

/// Draws the open menu as a frame would, so clicks land on what is drawn; returns where the
/// row labelled `label` is on screen.
fn draw_menu(app: &mut StageApp, out: OutputId, label: &str) -> Vec2 {
    let (layer, rect, dl) = app
        .context_menu_overlay(out, (1280.0, 800.0))
        .expect("the menu is drawn on its output");
    assert!(
        rect.x >= 0.0
            && rect.y >= 0.0
            && rect.x + rect.width <= 1280.0
            && rect.y + rect.height <= 800.0,
        "the card stays on screen: {rect:?}"
    );
    let row = app
        .context_menu
        .model()
        .items
        .iter()
        .position(|it| it.label == label)
        .unwrap_or_else(|| panic!("no row {label:?}"));
    let hit = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == format!("ctx:{row}"))
        .unwrap_or_else(|| panic!("row {label:?} has no hit box"));
    app.outputs.get_mut(&out).unwrap().hit_regions = vec![HudHitRegion {
        layer_id: layer,
        rect,
        draw_list: std::sync::Arc::new(dl.clone()),
    }];
    Vec2::new(
        rect.x + hit.rect[0] + hit.rect[2] * 0.5,
        rect.y + hit.rect[1] + hit.rect[3] * 0.5,
    )
}

fn click(app: &mut StageApp, out: OutputId, pt: Vec2) {
    app.context_menu_button(out, pt, true, MouseButton::Left);
    app.context_menu_button(out, pt, false, MouseButton::Left);
}

#[test]
fn rename_from_the_menu_opens_the_prompt_with_the_label_and_enter_asks_termd() {
    let dir = private_dir("ctx-rename");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    let (win, _) = open_terminal(&mut app, "t1");
    let (_, other_sid) = open_terminal(&mut app, "t2");
    let other = app.wm.surface_window[&other_sid];
    assert_eq!(app.wm.seat.keyboard_focus, Some(other));

    // Right-clicking a window focuses it and opens the menu there.
    app.open_context_menu(out, Vec2::new(200.0, 150.0), MenuTarget::Window(win));
    assert!(app.context_menu.is_open());
    assert_eq!(app.wm.seat.keyboard_focus, Some(win));
    let key = format!("{}/t1", group_key(&app.terms.local));
    assert_eq!(app.context_menu.model().title, key);

    let at = draw_menu(&mut app, out, "Rename…");
    app.context_menu_button(out, at, true, MouseButton::Left);
    assert!(!app.context_menu.is_open(), "running a row closes the menu");
    assert_eq!(
        app.context_capture, None,
        "opening the modal rename palette takes ownership of the release so context_capture never leaks"
    );

    let prompt = app
        .palette
        .rename_prompt()
        .expect("the rename prompt is open");
    assert_eq!(
        (prompt.key.as_str(), prompt.current.as_str()),
        (key.as_str(), "")
    );
    let _ = app.palette.handle_text("  build worker ");
    let PaletteOutcome::Rename { key: asked, label } = app.palette.execute_selected() else {
        panic!("Enter in the prompt renames");
    };
    assert_eq!(
        (asked.as_str(), label.as_str()),
        (key.as_str(), "build worker")
    );
    assert!(!app.palette.is_open());

    // This app's group is not running, so termd cannot be asked: it says why, by name.
    app.rename_terminal_key(&asked, &label);
    let (notice, _) = app.diagnostics.notice().expect("a notice");
    assert_eq!(notice, "LABEL ERR");
    let why = app.diagnostics.last_error().unwrap_or_default();
    assert!(why.contains("cannot label") && why.contains("t1"), "{why}");
}

#[test]
fn a_press_outside_closes_the_menu_and_keeps_its_release() {
    let dir = private_dir("ctx-outside");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    let (win, _) = open_terminal(&mut app, "t1");
    app.open_context_menu(out, Vec2::new(300.0, 300.0), MenuTarget::Window(win));
    let _ = draw_menu(&mut app, out, "Paste");

    let outside = Vec2::new(5.0, 5.0);
    app.context_menu_button(out, outside, true, MouseButton::Right);
    assert!(!app.context_menu.is_open());
    assert!(!app.palette.is_open(), "nothing ran");
    assert_eq!(app.context_capture, Some(MouseButton::Right));
    // A release of another button is not the captured one.
    app.context_menu_button(out, outside, false, MouseButton::Left);
    assert_eq!(app.context_capture, Some(MouseButton::Right));
    app.context_menu_button(out, outside, false, MouseButton::Right);
    assert_eq!(app.context_capture, None);
}

#[test]
fn the_menu_kill_arms_then_confirms_and_closing_disarms() {
    let dir = private_dir("ctx-kill");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    let (win, _) = open_terminal(&mut app, "t1");
    let armed = ArmedKillTarget::Terminal(app.terms.local.clone(), "t1".into());

    app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
    let kill = draw_menu(&mut app, out, "Kill Terminal");
    click(&mut app, out, kill);
    assert_eq!(app.kill_arm.armed_target(Instant::now()), Some(&armed));
    assert!(
        app.context_menu.is_open(),
        "the menu waits for the second click"
    );
    assert_eq!(
        app.context_menu.model().items.last().unwrap().hint,
        "again 3s"
    );
    let again = draw_menu(&mut app, out, "Kill Terminal");
    assert_eq!(again, kill, "the same row, in the same place");

    // Closing the menu without the second click disarms the kill.
    app.close_context_menu();
    assert_eq!(app.kill_arm.armed_target(Instant::now()), None);

    // Two clicks: the kill goes to termd (here not running, so it says why).
    app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
    let kill = draw_menu(&mut app, out, "Kill Terminal");
    click(&mut app, out, kill);
    let kill = draw_menu(&mut app, out, "Kill Terminal");
    click(&mut app, out, kill);
    assert!(!app.context_menu.is_open());
    assert_eq!(app.kill_arm.armed_target(Instant::now()), None);
    assert_eq!(
        app.diagnostics.notice().map(|(l, _)| l),
        Some("KILL ERR".into())
    );
}

#[test]
fn hide_and_split_run_on_the_menus_window() {
    let dir = private_dir("ctx-hide");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    let (win, _) = open_terminal(&mut app, "t1");
    let (keep, _) = open_terminal(&mut app, "t2");

    app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
    let split = draw_menu(&mut app, out, "Split Down");
    click(&mut app, out, split);
    assert_eq!(
        app.wm.windows.len(),
        3,
        "a new terminal beside the menu's window"
    );

    app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
    let hide = draw_menu(&mut app, out, "Hide Window");
    click(&mut app, out, hide);
    app.drain_wm_effects();
    assert!(
        !app.wm.windows.contains_key(&win),
        "the menu's window closed"
    );
    assert!(app.wm.windows.contains_key(&keep), "and no other");
}

fn info(id: &str, title: &str, label: &str) -> TermInfo {
    TermInfo {
        id: id.to_owned(),
        handle: 1,
        pid: 2,
        argv: vec!["sh".to_owned()],
        cwd: "/".to_owned(),
        cols: 80,
        rows: 24,
        title: title.to_owned(),
        label: label.to_owned(),
        alt: false,
        seq: 0,
        created_at: 0,
        subscribers: Default::default(),
        owner: None,
    }
}

fn list(app: &mut StageApp, terms: Vec<TermInfo>, version: u64) {
    let local = app.terms.local.clone();
    app.terms.set_snapshot_for_test(Snapshot {
        version,
        namespaces: [(local, NsState::Live(terms))].into_iter().collect(),
    });
}

#[test]
fn a_label_termd_lists_retitles_the_window_and_its_dock_rows_and_clearing_restores() {
    let dir = private_dir("ctx-labels");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    let (win, _) = open_terminal(&mut app, "t1");
    assert_eq!(app.wm.windows[&win].title, "t1");

    // Labelled elsewhere (TinyTab, `g3d rename`): the next list carries it.
    list(&mut app, vec![info("t1", "vim", "build worker")], 2);
    assert!(app.sync_terminal_labels());
    assert_eq!(app.wm.windows[&win].title, "build worker");
    let rows = crate::dock::collect_dock_surfaces(&app.wm, out, |_| (String::new(), None));
    assert!(
        rows.iter()
            .any(|r| r.window_id == win.0 && r.title == "build worker"),
        "{rows:?}"
    );
    let groups = app.build_hidden_terminal_entries(Instant::now(), &rows);
    assert!(
        groups
            .iter()
            .any(|r| r.termd_id.ends_with("/t1") && r.title == "build worker"),
        "{groups:?}"
    );
    assert!(!app.sync_terminal_labels(), "nothing new: nothing changes");

    // Cleared: the program's own title shows again.
    list(&mut app, vec![info("t1", "vim", "")], 3);
    assert!(app.sync_terminal_labels());
    assert_eq!(app.wm.windows[&win].title, "t1");

    // A group that stops answering keeps the label the window had.
    list(&mut app, vec![info("t1", "vim", "kept")], 4);
    app.sync_terminal_labels();
    let local = app.terms.local.clone();
    app.terms.set_snapshot_for_test(Snapshot {
        version: 5,
        namespaces: [(local, NsState::Connecting)].into_iter().collect(),
    });
    assert!(!app.sync_terminal_labels());
    assert_eq!(app.wm.windows[&win].title, "kept");
}

#[test]
fn a_dock_row_opens_the_menu_for_a_hidden_terminal() {
    let dir = private_dir("ctx-dock");
    let mut app = test_app(&dir.0);
    let out = output(&mut app);
    list(&mut app, vec![info("t9", "top", "monitor")], 2);
    let key = format!("{}/t9", group_key(&app.terms.local));
    app.open_context_menu(
        out,
        Vec2::new(40.0, 200.0),
        MenuTarget::DockTerminal(key.clone()),
    );
    let model = app.context_menu.model();
    assert_eq!(model.title, format!("monitor · {key}"));
    let labels: Vec<&str> = model.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, ["Rename…", "Open", "Kill Terminal"]);

    // A dock row of a terminal that is gone opens nothing.
    app.close_context_menu();
    app.open_context_menu(
        out,
        Vec2::ZERO,
        MenuTarget::DockTerminal(format!("{}/gone", group_key(&app.terms.local))),
    );
    assert!(!app.context_menu.is_open());
}

fn rename(
    app: &mut StageApp,
    label: &str,
    window: Option<WindowId>,
    target: Option<&str>,
) -> glyph_port::ControlResponse {
    app.handle_control_request(&ControlRequest {
        id: 9,
        command: ControlCommand::RenameTerminal {
            label: label.to_owned(),
            window,
            target: target.map(str::to_owned),
        },
    })
    .0
}

#[test]
fn stagectl_rename_finds_its_terminal_or_says_why() {
    let dir = private_dir("ctx-control");
    let mut app = test_app(&dir.0);
    let err = |r: glyph_port::ControlResponse| {
        assert!(!r.ok);
        r.error.unwrap_or_default()
    };
    assert!(err(rename(&mut app, "x", None, None)).contains("no focused terminal"));
    assert!(err(rename(&mut app, "x", Some(WindowId(99)), None)).contains("not a terminal window"));
    assert!(err(rename(&mut app, "x", None, Some("nope/t1"))).contains("no terminal"));
    assert!(err(rename(&mut app, "x", Some(WindowId(1)), Some("g/t1"))).contains("not both"));

    // Found (focused, by window, by key): the group is not running, so termd says so.
    let (win, _) = open_terminal(&mut app, "t1");
    let key = format!("{}/t1", group_key(&app.terms.local));
    for (window, target) in [(None, None), (Some(win), None), (None, Some(key.as_str()))] {
        let why = err(rename(&mut app, "x", window, target));
        assert!(why.contains("cannot label \"t1\""), "{why}");
    }
}

/// A real `g3d-termd` (protocol 1.13): Stage's rename and another client's both reach the window
/// title and the dock through termd's `labeled` event.
#[cfg(target_os = "linux")]
mod live {
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::Duration;

    use term_session::Target;
    use termd_client::{find_termd, ConnectOptions, Create, Termd, WelcomeExt};

    use super::*;
    use crate::app::control::tests::test_app_waking;

    /// A private daemon directory under `/tmp` (socket paths are short there); the daemon it
    /// holds is stopped by the pid in its lock file.
    struct Daemon(PathBuf);

    impl Drop for Daemon {
        fn drop(&mut self) {
            let pids = std::fs::read_dir(&self.0)
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    let path = e.ok()?.path();
                    let text = path
                        .to_str()?
                        .ends_with(".sock.lock")
                        .then(|| std::fs::read_to_string(&path))?;
                    text.ok()?.trim().parse::<i32>().ok().filter(|p| *p > 1)
                });
            for pid in pids {
                // SAFETY: kill(2) on the pid of a daemon this test started, from its lock file.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn labels_round_trip_through_termd_to_the_title_bar_and_dock() {
        if let Err(err) = find_termd() {
            eprintln!("skipping: no g3d-termd ({err})");
            return;
        }
        let root = PathBuf::from(format!("/tmp/g3d-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let daemon = Daemon(root.clone());
        let group = Target::namespace_in(&daemon.0, "lbl");
        let client = Termd::connect_or_start_with(
            &group,
            "stage-label-test",
            ConnectOptions::default(),
            Box::new(|| {}),
        )
        .unwrap();
        if !client.welcome().has_feature("label") {
            eprintln!("skipping: g3d-termd before protocol 1.13");
            return;
        }
        client
            .create(&Create {
                id: "t1".into(),
                argv: Some(vec!["/bin/sh".into(), "-c".into(), "exec cat".into()]),
                cols: 80,
                rows: 24,
                cwd: None,
                env: None,
                env_base: None,
                if_exists: None,
                scrollback_bytes: None,
                colors: None,
                cell_px: None,
                label: None,
            })
            .unwrap();

        let scratch = private_dir("ctx-live");
        let (wake, woken) = mpsc::channel();
        let mut app = test_app_waking(&scratch.0, Arc::new(move || _ = wake.send(())));
        app.terms.local = group.clone();
        app.terms.dir.watch(&group);
        let until = |app: &mut StageApp, what: &str, done: &dyn Fn(&StageApp) -> bool| loop {
            app.sync_terminals();
            app.poll_providers(0.0);
            if done(app) {
                break;
            }
            if woken.recv_timeout(Duration::from_secs(20)).is_err() {
                panic!("{what}: never");
            }
        };
        until(&mut app, "t1 listed", &|app| {
            app.terms
                .terminals_of(&app.terms.local)
                .iter()
                .any(|t| t.id == "t1")
        });
        let win = match app.terminal_surface(&group, "t1") {
            Some(sid) => app.wm.surface_window[&sid],
            None => {
                app.open_listed_terminal(&group, "t1", true)
                    .expect("a window")
                    .0
            }
        };
        let title = |app: &StageApp| app.wm.windows.get(&win).map(|w| w.title.clone());
        let dock_title = |app: &StageApp| {
            app.build_hidden_terminal_entries(Instant::now(), &[])
                .into_iter()
                .find(|r| r.termd_id.ends_with("/t1"))
                .map(|r| r.title)
        };

        // Stage renames (`stagectl rename`, the menu's prompt): termd answers with `labeled`.
        let reply = rename(&mut app, "  build · main ", Some(win), None);
        assert!(reply.ok, "{:?}", reply.error);
        until(&mut app, "Stage's label shown", &|app| {
            title(app).as_deref() == Some("build · main")
        });

        // Another client renames (TinyTab, `g3d rename`): the same event, the same result.
        client.set_label("t1", "from another client").unwrap();
        until(&mut app, "the other client's label shown", &|app| {
            title(app).as_deref() == Some("from another client")
                && dock_title(app).as_deref() == Some("from another client")
        });

        // Cleared: the window falls back to the program's title (the id until it sets one).
        let reply = rename(&mut app, "", Some(win), None);
        assert!(reply.ok, "{:?}", reply.error);
        until(&mut app, "label cleared", &|app| {
            title(app)
                .as_deref()
                .is_some_and(|t| t != "from another client")
        });
        assert_eq!(app.diagnostics.last_error(), None);
        drop(app);
        drop(daemon);
    }

    #[test]
    fn escape_on_open_menu_disarms_kill_and_requests_redraw() {
        let dir = private_dir("ctx-esc-disarm");
        let mut app = test_app(&dir.0);
        let out = output(&mut app);
        let (win, _) = open_terminal(&mut app, "t1");
        let armed = ArmedKillTarget::Terminal(app.terms.local.clone(), "t1".into());

        app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
        let kill = draw_menu(&mut app, out, "Kill Terminal");
        click(&mut app, out, kill);
        assert_eq!(app.kill_arm.armed_target(Instant::now()), Some(&armed));

        let esc = glyph_port::SurfaceInput::Key {
            key: "Escape".into(),
            code: Some("Escape".into()),
            text: None,
            pressed: true,
            repeat: false,
            mods: glyph_port::Modifiers::default(),
        };
        app.context_menu_key(out, &esc);
        assert!(!app.context_menu.is_open());
        assert_eq!(
            app.kill_arm.armed_target(Instant::now()),
            None,
            "Escape closing the menu must disarm a pending kill"
        );
    }

    #[test]
    fn rename_from_menu_clears_context_capture_and_non_left_click_is_ignored() {
        let dir = private_dir("ctx-capture-btn");
        let mut app = test_app(&dir.0);
        let out = output(&mut app);
        let (win, _) = open_terminal(&mut app, "t1");

        app.open_context_menu(out, Vec2::new(100.0, 100.0), MenuTarget::Window(win));
        let rename_pt = draw_menu(&mut app, out, "Rename…");
        // Right-clicking a row on the menu card must NOT activate it.
        app.context_menu_button(out, rename_pt, true, MouseButton::Right);
        app.context_menu_button(out, rename_pt, false, MouseButton::Right);
        assert!(app.context_menu.is_open());
        assert!(!app.palette.is_open());

        // Left-pressing Rename opens the rename prompt and clears context_capture so no later
        // unrelated left-release is swallowed after the prompt closes.
        app.context_menu_button(out, rename_pt, true, MouseButton::Left);
        assert!(app.palette.is_open());
        assert_eq!(app.context_capture, None);
    }

    #[test]
    fn dock_window_right_click_keeps_focus_and_offers_focus_action() {
        let dir = private_dir("ctx-dock-win");
        let mut app = test_app(&dir.0);
        let out = output(&mut app);
        let (win1, _) = open_terminal(&mut app, "t1");
        let (win2, _) = open_terminal(&mut app, "t2");
        assert_eq!(app.wm.seat.keyboard_focus, Some(win2));

        app.open_context_menu(out, Vec2::new(40.0, 40.0), MenuTarget::DockWindow(win1));
        assert_eq!(
            app.wm.seat.keyboard_focus,
            Some(win2),
            "right-clicking a dock window row must not jump focus"
        );
        assert!(
            app.context_menu
                .model()
                .items
                .iter()
                .any(|item| item.label == "Focus"),
            "unfocused dock window menu must include Focus"
        );
    }
}
