//! Unit tests for terminal kill arming, refused kills, unseen badges, respawns, and
//! directory-driven window lifecycle.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use glyph_wm::{SplitPlacement, SurfaceId, WmAction};
use serde_json::json;
use term_session::{NsState, Target};
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
    WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder};

use super::*;
use crate::app::control::tests::{private_dir, test_app, test_app_waking};
use crate::app::StageApp;
use crate::kill_arm::ArmedKillTarget;
use crate::providers::HostProvider;
use crate::terminal_plan::Step;

#[test]
fn a_terminal_window_is_killed_in_its_own_group() {
    let dir = private_dir("kill-own-group");
    let mut app = test_app(&dir.0);
    let other = Target::bus_stream(dir.0.join("no-bus.sock"), "nowhere", "agents");
    let (win, _) = app
        .open_terminal_window(
            other.clone(),
            "stage-1".into(),
            None,
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("a window");
    // The group is not live, so the kill is refused for that group, not sent to the start
    // group's terminal of the same id, and the window stays.
    app.permanently_kill_window(win);
    app.drain_wm_effects();
    assert!(app.wm.windows.contains_key(&win));
    let err = app.diagnostics.last_error().unwrap_or_default().to_owned();
    assert!(err.contains("nowhere/agents"), "{err}");
}

#[test]
fn mod_x_on_a_terminal_and_its_dock_row_arm_one_kill() {
    let dir = private_dir("kill-arm-one");
    let mut app = test_app(&dir.0);
    let group = app.terms.local.clone();
    let (win, _) = app
        .open_terminal_window(
            group.clone(),
            "t1".into(),
            None,
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("a window");
    assert_eq!(app.wm.seat.keyboard_focus, Some(win));
    app.trigger_kill_focused_window();
    let terminal = ArmedKillTarget::Terminal(group.clone(), "t1".into());
    let now = Instant::now();
    assert_eq!(app.kill_arm.armed_target(now), Some(&terminal));
    // The window's slab shows the arm, and so does the terminal's dock row.
    assert!(app.kill_arm.progress(&app.window_kill_target(win), now) > 0.0);
    assert!(app.kill_arm.terminal_progress(&group, "t1", now) > 0.0);
    // The dock row's × confirms it rather than arming a second kill.
    app.trigger_kill_hidden_terminal(&format!("{}/t1", group_key(&group)));
    assert_eq!(app.kill_arm.armed_target(Instant::now()), None);
    let err = app.diagnostics.last_error().unwrap_or_default();
    assert!(err.contains("nowhere"), "a kill was asked: {err}");
}

#[test]
fn focus_change_and_hide_disarm_terminal_kill_arm_and_hidden_arm_does_not_poll() {
    let dir = private_dir("kill-arm-disarm");
    let mut app = test_app(&dir.0);
    let group = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            group.clone(),
            "t1".into(),
            None,
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("win1");
    let (win2, _) = app
        .open_terminal_window(
            group.clone(),
            "t2".into(),
            None,
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("win2");
    app.drain_wm_effects();
    assert_eq!(app.wm.seat.keyboard_focus, Some(win2));

    // 1. Arming focused terminal drives the slab hazard animation; moving focus disarms it.
    app.trigger_kill_focused_window();
    let now = Instant::now();
    assert!(app
        .kill_arm
        .is_window_armed(now, |t, id| { app.terminal_surface(t, id).is_some() }));
    app.dispatch_wm_action(WmAction::FocusWindow(win1));
    app.drain_wm_effects();
    assert_eq!(app.wm.seat.keyboard_focus, Some(win1));
    assert_eq!(
        app.kill_arm.armed_target(Instant::now()),
        None,
        "moving focus off an armed terminal must disarm it"
    );

    // 2. Hiding (`Mod+W` / CloseWindow) an armed terminal disarms it so its dock row is not
    //    left armed for immediate permanent kill.
    app.trigger_kill_focused_window();
    assert_eq!(
        app.kill_arm.armed_target(Instant::now()),
        Some(&ArmedKillTarget::Terminal(group.clone(), "t1".into()))
    );
    app.dispatch_wm_action(WmAction::CloseWindow(win1));
    app.drain_wm_effects();
    assert_eq!(
        app.kill_arm.armed_target(Instant::now()),
        None,
        "hiding an armed terminal window must disarm it"
    );

    // 3. Arming a hidden terminal in the dock does NOT spin ControlFlow::Poll, and switching
    //    focus between unrelated open windows keeps the hidden dock arm intact.
    let (win3, _) = app
        .open_terminal_window(
            group.clone(),
            "t3".into(),
            None,
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("win3");
    app.drain_wm_effects();
    app.trigger_kill_hidden_terminal(&format!("{}/t1", group_key(&group)));
    let now = Instant::now();
    assert_eq!(
        app.kill_arm.armed_target(now),
        Some(&ArmedKillTarget::Terminal(group.clone(), "t1".into()))
    );
    assert!(
        !app.kill_arm
            .is_window_armed(now, |t, id| { app.terminal_surface(t, id).is_some() }),
        "a hidden terminal arm must not spin ControlFlow::Poll"
    );
    app.dispatch_wm_action(WmAction::FocusWindow(win2));
    app.drain_wm_effects();
    assert_eq!(app.wm.seat.keyboard_focus, Some(win2));
    assert_eq!(
        app.kill_arm.armed_target(Instant::now()),
        Some(&ArmedKillTarget::Terminal(group, "t1".into())),
        "focusing unrelated windows must leave a hidden terminal arm intact"
    );
    let _ = win3;
}

#[test]
fn a_waiting_window_is_in_the_dock_with_its_focus() {
    let dir = private_dir("dock-waiting");
    let mut app = test_app(&dir.0);
    let group = app.terms.local.clone();
    let (win, _) = app
        .open_terminal_window(
            group.clone(),
            "t1".into(),
            Some("saved shell".into()),
            "connecting to g3d-termd",
            SplitPlacement::Default,
            true,
        )
        .expect("a window");
    let output = app.wm.seat.active_output.expect("an output");
    let windows =
        crate::dock::collect_dock_surfaces(&app.wm, output, |_| ("TERM".to_owned(), None));
    let entries = app.build_hidden_terminal_entries(Instant::now(), &windows);
    let row = entries
        .iter()
        .find(|e| e.termd_id == format!("{}/t1", group_key(&group)))
        .expect("its group lists it while it waits");
    assert!(row.open);
    assert_eq!(row.title, "saved shell");
    let window = row.window.as_ref().expect("with its window");
    assert_eq!(window.window_id, win.0);
    assert!(window.focused);
}

#[test]
fn a_terminal_error_notice_clears_when_the_local_group_comes_back() {
    let dir = private_dir("term-err-clears");
    let (_refuse, refused) = mpsc::channel();
    let group = Target::Socket(dir.0.join("termd.sock"));
    let (wake, woken) = mpsc::channel();
    let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
    app.terms.local = group.clone();
    // A spawn failed while the group was away.
    app.record_diagnostic_error("terminal", TERM_ERR, "g3d-termd not found");
    termd_that_refuses_kills(&dir.0.join("termd.sock"), refused);
    app.terms.dir.watch(&group);
    while !matches!(
        app.terms.snapshot().namespaces.get(&group),
        Some(NsState::Live(_))
    ) {
        woken
            .recv_timeout(Duration::from_secs(20))
            .expect("the group comes up");
        app.sync_terminals();
    }
    assert_eq!(app.diagnostics.notice(), None);
    // Other notices stay.
    app.record_diagnostic_error("terminal", "KILL ERR", "refused");
    app.sync_terminals();
    assert!(app.diagnostics.notice().is_some());
}

#[test]
fn a_new_window_closed_unseen_is_forgotten() {
    let dir = private_dir("unseen-closed");
    let mut app = test_app(&dir.0);
    for id in ["first", "away"] {
        let new = Step::Open {
            id: id.into(),
            new: true,
        };
        app.apply_terminal_step(new, 1);
    }
    let &sid = app.terms.unseen.iter().next().expect("the second is new");
    let win = app.wm.surface_window[&sid];
    app.dispatch_wm_action(WmAction::CloseWindow(win));
    app.drain_wm_effects();
    app.sync_terminals();
    assert!(app.terms.unseen.is_empty());
}

fn terminal_id(app: &StageApp, sid: SurfaceId) -> String {
    match &app.providers[&sid] {
        HostProvider::Terminal(t) => t.id().to_owned(),
        _ => panic!("not a terminal"),
    }
}

#[test]
fn a_spawn_asked_again_is_never_taken_for_one_made_outside_stage() {
    let dir = private_dir("respawn-asked");
    let (wake, woken) = mpsc::channel();
    let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
    let (_, sid) = app.spawn_terminal(None, None).expect("a window");
    let id = terminal_id(&app, sid);
    // Its group is unreachable: the spawn fails and is no longer asked for.
    while app.terms.asked.contains(&id) {
        woken
            .recv_timeout(Duration::from_secs(20))
            .expect("the spawn fails");
        app.sync_terminals();
    }
    app.apply_terminal_step(Step::Respawn { surface: sid }, 2);
    assert!(app.terms.asked.contains(&id), "asked for again");
}

/// A scripted termd with one terminal, `t1`, showing `still here`. It answers each kill with
/// a refusal, once `refuse` says so.
fn termd_that_refuses_kills(socket: &Path, refuse: mpsc::Receiver<()>) {
    let listener = UnixListener::bind(socket).expect("bind the scripted termd");
    std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("Stage connects");
        let mut frames = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = sock.read(&mut buf) {
            frames.feed(&buf[..n]);
            while let Some(got) = frames.next_frame().expect("a whole frame") {
                let reply = match got.ty {
                    ty::REQUEST => scripted_reply(&got.payload, &refuse),
                    ty::HELLO => {
                        let welcome = json!({
                            "proto": [1, 15], "daemon": "g3d-termd/scripted", "engine": "none",
                            "ns": "scripted", "features": ["raw", "cells", "view", "suspend", "pace", "terminals_follow"],
                            "max_frame": 16 << 20, "instance": "scripted", "generation": 1,
                        });
                        frame::encode_json(ty::WELCOME, 0, &welcome)
                    }
                    _ => continue,
                };
                if sock.write_all(&reply).is_err() {
                    return;
                }
            }
        }
    });
}

fn scripted_reply(request: &[u8], refuse: &mpsc::Receiver<()>) -> Vec<u8> {
    let request: serde_json::Value = serde_json::from_slice(request).expect("a request");
    let req = &request["req"];
    let body = match request["op"].as_str() {
        Some("terminals_follow") => json!({"req": req, "ok": true, "terminals": [{
            "id": "t1", "handle": 1, "pid": 1, "argv": ["sh"], "cwd": "/", "cols": 80,
            "rows": 24, "title": "t1", "alt": false, "seq": 0, "created_at": 1,
            "subscribers": {"own": 0, "attach": 0, "watch": 0},
        }]}),
        Some("subscribe") => json!({"req": req, "ok": true, "handle": 1, "role": "attach",
            "seq": 0, "cols": 80, "rows": 24}),
        Some("kill") => {
            refuse.recv().expect("the test says when to refuse");
            json!({"req": req, "ok": false,
                "error": {"code": "busy", "message": "the program is being saved"}})
        }
        _ => json!({"req": req, "ok": true}),
    };
    let mut out = frame::encode_json(ty::REPLY, 0, &body);
    if request["op"] == "subscribe" {
        let cells: Vec<WireCell> = "still here"
            .chars()
            .map(|c| WireCell {
                content: u32::from(c),
                style_idx: 0,
                width: 1,
            })
            .collect();
        let frame = CellsFrame {
            header: CellsHeader {
                seq: 1,
                frame_id: 1,
                cols: 80,
                rows: 24,
                flags: cells_flags::FULL,
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    true,
                    false,
                    false,
                    WireCursorShape::Block,
                    false,
                ),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells,
            }],
            clusters: Vec::new(),
            hyperlinks: None,
        };
        out.extend(encode_cells(1, &frame).expect("encode cells frame"));
    }
    out
}

fn shown_text(app: &StageApp, sid: SurfaceId) -> String {
    let screen = app.providers[&sid].as_provider().cell_screen();
    let screen = screen.expect("a terminal has a screen");
    (0..screen.rows)
        .flat_map(|row| screen.row(row).iter())
        .filter_map(|cell| char::from_u32(cell.content))
        .filter(|c| *c != '\0')
        .collect()
}

#[test]
fn a_refused_kill_puts_the_window_back_and_says_why() {
    let dir = private_dir("kill-refused");
    let (refuse, refused) = mpsc::channel();
    let group = Target::Socket(dir.0.join("termd.sock"));
    termd_that_refuses_kills(&dir.0.join("termd.sock"), refused);
    let (wake, woken) = mpsc::channel();
    let mut app = test_app_waking(&dir.0, Arc::new(move || _ = wake.send(())));
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (win, sid) = app
        .open_terminal_window(
            group,
            "t1".into(),
            None,
            "attaching",
            SplitPlacement::Default,
            true,
        )
        .expect("a window");
    let until = |app: &mut StageApp, what: &str, done: &dyn Fn(&StageApp) -> bool| loop {
        app.sync_terminals();
        app.poll_providers(0.0);
        if done(app) {
            break;
        }
        let news = woken.recv_timeout(Duration::from_secs(20));
        news.unwrap_or_else(|_| panic!("{what}: never; shown: {}", shown_text(app, sid)));
    };
    until(&mut app, "the terminal shows", &|app| {
        shown_text(app, sid).contains("still here")
    });

    app.permanently_kill_window(win);
    app.poll_providers(0.0);
    assert!(shown_text(&app, sid).contains("Closing."));
    assert_eq!(app.diagnostics.last_error(), None, "nothing is wrong yet");

    refuse.send(()).expect("termd is waiting to refuse");
    until(&mut app, "the refusal", &|app| {
        app.diagnostics.last_error().is_some()
    });
    let why = app.diagnostics.last_error().unwrap_or_default();
    assert!(why.contains("the program is being saved"), "{why}");
    let (notice, _) = app.diagnostics.notice().expect("a notice");
    assert_eq!(notice, "KILL ERR");
    let shown = shown_text(&app, sid);
    assert!(shown.contains("still here"), "{shown}");
    assert!(!shown.contains("Closing."), "{shown}");
    assert!(app.wm.windows.contains_key(&win), "the window stays");
}

#[test]
fn a_terminal_made_outside_stage_opens_in_the_background_unless_it_is_the_first() {
    let dir = private_dir("outside-open");
    let mut app = test_app(&dir.0);
    app.apply_terminal_step(
        Step::Open {
            id: "first".into(),
            new: true,
        },
        1,
    );
    let first = app
        .wm
        .seat
        .keyboard_focus
        .expect("the first window takes focus");
    assert!(!app.wm.windows[&first].flags.urgent);
    let ws = app.wm.active_workspace().expect("a workspace");
    let view = app.wm.workspaces[&ws].target_view_offset;

    for i in 0..10 {
        app.apply_terminal_step(
            Step::Open {
                id: format!("away-{i}"),
                new: true,
            },
            2,
        );
        app.drain_wm_effects();
    }
    assert_eq!(app.wm.windows.len(), 11);
    assert_eq!(app.wm.seat.keyboard_focus, Some(first), "focus stays put");
    assert_eq!(
        app.wm.workspaces[&ws].target_view_offset, view,
        "the view stays put"
    );
    assert!(
        app.wm.windows.values().all(|w| !w.flags.urgent),
        "new is not urgent"
    );
    assert_eq!(
        app.terms.unseen.len(),
        10,
        "each new one is marked in the dock"
    );

    // Focusing one clears its mark.
    let sid = *app.terms.unseen.iter().next().unwrap();
    let win = app.wm.surface_window[&sid];
    app.dispatch_wm_action(WmAction::FocusWindow(win));
    app.drain_wm_effects();
    assert!(!app.terms.unseen.contains(&sid));
    assert_eq!(app.terms.unseen.len(), 9);
}
