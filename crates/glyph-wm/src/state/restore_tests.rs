//! Damaged snapshots: whatever a saved layout says, a restore keeps every live window on exactly
//! one workspace and leaves a state the manager could have reached on its own.

use super::*;
use crate::layout::Side;

const SIZE: (f32, f32) = (1000.0, 600.0);

/// What must hold of any [`WmState`] between actions.
fn assert_consistent(s: &WmState, case: &str) {
    let mut placed: Vec<WindowId> = Vec::new();
    for (id, ws) in &s.workspaces {
        assert_eq!(*id, ws.id, "{case}: workspace key");
        let hosts = s.outputs.values().filter(|o| o.workspaces.contains(id));
        let hosts: Vec<OutputId> = hosts.map(|o| o.id).collect();
        assert_eq!(
            hosts,
            [ws.output],
            "{case}: {id:?} is on one output, its own"
        );
        let tiled = ws.layout.windows();
        for w in tiled.iter().chain(&ws.floating) {
            assert_eq!(s.window_workspace.get(w), Some(id), "{case}: home of {w:?}");
            assert_eq!(
                s.windows[w].flags.floating,
                ws.floating.contains(w),
                "{case}"
            );
        }
        assert!(
            ws.fullscreen_window.is_none_or(|f| tiled.contains(&f)),
            "{case}: fullscreen window is on its strip"
        );
        assert_eq!(
            ws.layout.is_empty(),
            ws.layout.active_window().is_none(),
            "{case}"
        );
        for v in [
            Some(ws.view_offset),
            Some(ws.target_view_offset),
            ws.saved_view_offset(),
        ] {
            assert!(v.is_none_or(f32::is_finite), "{case}: view offset {v:?}");
        }
        placed.extend(tiled);
        placed.extend(&ws.floating);
    }
    placed.sort();
    let live: Vec<WindowId> = s.windows.keys().copied().collect();
    assert_eq!(placed, live, "{case}: every window is placed exactly once");
    assert_eq!(s.window_workspace.len(), live.len(), "{case}");
    for out in s.outputs.values() {
        assert!(
            out.workspaces.contains(&out.active_workspace),
            "{case}: active"
        );
        let mut ids = out.workspaces.clone();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), out.workspaces.len(), "{case}: listed twice");
        // 2D growing grid invariants:
        assert!(!out.workspace_grid.is_empty(), "{case}: non-empty grid");
        let mut flattened = Vec::new();
        for (r, row) in out.workspace_grid.iter().enumerate() {
            assert!(!row.is_empty(), "{case}: row {r} non-empty");
            let mut row_has_windows = false;
            for (c, &ws_id) in row.iter().enumerate() {
                let ws = &s.workspaces[&ws_id];
                assert_eq!(ws.grid_row, r, "{case}: ws {ws_id:?} grid_row");
                assert_eq!(ws.grid_col, c, "{case}: ws {ws_id:?} grid_col");
                if !ws.is_empty() {
                    row_has_windows = true;
                }
                flattened.push(ws_id);
            }
            if row_has_windows {
                let right_tail = &s.workspaces[row.last().expect("row tail")];
                assert!(
                    right_tail.is_empty() && !right_tail.named,
                    "{case}: non-empty row {r} keeps a trailing +1 empty unnamed viewport"
                );
            }
        }
        assert_eq!(
            flattened, out.workspaces,
            "{case}: workspace_grid flattens to workspaces"
        );
        let last_row = out.workspace_grid.last().expect("bottom row");
        assert_eq!(last_row.len(), 1, "{case}: trailing empty row has 1 cell");
        let last = &s.workspaces[&last_row[0]];
        assert!(
            last.is_empty() && !last.named,
            "{case}: a trailing empty one"
        );
    }
    assert!(
        s.seat
            .active_output
            .is_some_and(|o| s.outputs.contains_key(&o)),
        "{case}"
    );
    if let Some(f) = s.focused_window() {
        assert!(
            s.is_active_workspace(s.window_workspace[&f]),
            "{case}: focus is shown"
        );
    }
    for (id, w) in &s.windows {
        let (b, r) = (w.bounds, w.local_rect);
        assert!(b.width > 0.0 && b.height > 0.0, "{case}: {id:?} has a size");
        for v in [b.width, b.height, r.x, r.y, r.width, r.height] {
            assert!(v.is_finite(), "{case}: {id:?} is placed at {r:?}");
        }
        assert!(w.pose.translation.is_finite(), "{case}: {id:?} pose");
        assert!(
            !w.flags.floating || w.floating_rect.is_some(),
            "{case}: {id:?} floats"
        );
    }
}

/// Two outputs; tabs, a split, a floating and a fullscreen window over three workspaces.
fn saved() -> (WmSnapshot, Vec<WindowId>) {
    let mut s = WmState::new();
    let (main, _) = s.add_output("main", SIZE, 1.0);
    let (_, side_ws) = s.add_output("side", SIZE, 1.0);
    let docs = s.create_workspace(main, "docs").expect("main is there");
    let mut ids = Vec::new();
    for (n, ws) in [None, None, None, Some(docs), Some(docs), Some(side_ws)]
        .into_iter()
        .enumerate()
    {
        let mut spec = WindowSpec::new(SurfaceId(n as u64), "w", "test");
        spec.workspace = ws;
        ids.push(s.open_window(spec).expect("opens"));
    }
    s.dispatch(WmAction::FocusWindow(ids[1]));
    s.dispatch(WmAction::ConsumeOrExpel(Side::Left));
    s.dispatch(WmAction::ToggleTabbed);
    s.dispatch(WmAction::FocusWindow(ids[2]));
    s.dispatch(WmAction::ToggleFloating);
    s.set_window_fullscreen(ids[4], true);
    s.dispatch(WmAction::FocusWindow(ids[0]));
    (s.snapshot(), ids)
}

/// A live state with `outputs`, one window per saved one, and one the snapshot never saw.
fn live(outputs: &[&str], ids: &[WindowId]) -> (WmState, BTreeMap<WindowId, WindowId>) {
    let mut s = WmState::new();
    for name in outputs {
        s.add_output(*name, SIZE, 1.0);
    }
    let mut open = |n: u64| {
        s.open_window(WindowSpec::new(SurfaceId(n), "w", "test"))
            .expect("opens")
    };
    let remap = ids.iter().map(|&id| (id, open(100 + id.0))).collect();
    open(999);
    s.drain_effects();
    (s, remap)
}

type Damage = (&'static str, fn(&mut WmSnapshot));

const BAD: [f32; 6] = [
    f32::NAN,
    f32::INFINITY,
    f32::NEG_INFINITY,
    0.0,
    -5.0,
    f32::MAX,
];

const DAMAGE: &[Damage] = &[
    ("untouched", |_| {}),
    ("a window in two workspaces", |s| {
        let w = s.windows[0].id;
        for ws in &mut s.workspaces {
            ws.windows.push(w);
            ws.floating.push(w);
        }
    }),
    ("one layout in every workspace", |s| {
        let state = s.workspaces.first().and_then(|ws| ws.layout_state.clone());
        for ws in &mut s.workspaces {
            ws.layout_state.clone_from(&state);
        }
    }),
    ("a missing workspace", |s| {
        s.workspaces.drain(..1.min(s.workspaces.len()));
    }),
    ("no workspaces", |s| s.workspaces.clear()),
    ("unlisted workspaces", |s| {
        for o in &mut s.outputs {
            o.workspaces.clear();
        }
    }),
    ("a focus on a window that is gone", |s| {
        s.focused_window = Some(WindowId(u64::MAX));
    }),
    ("a fullscreen window that is elsewhere", |s| {
        let w = s.windows.first().map(|w| w.id);
        for ws in &mut s.workspaces {
            ws.fullscreen_window = w;
        }
    }),
    ("duplicate workspace ids", |s| {
        let id = s
            .outputs
            .first()
            .map_or(WorkspaceId(7), |o| o.active_workspace);
        for ws in &mut s.workspaces {
            ws.id = id;
        }
    }),
    ("duplicate window ids", |s| {
        let id = s.windows[0].id;
        for w in &mut s.windows {
            w.id = id;
        }
    }),
    ("duplicate output ids", |s| {
        for o in &mut s.outputs {
            o.id = OutputId(7);
        }
    }),
    ("outputs of one name", |s| {
        for o in &mut s.outputs {
            o.name = "main".to_owned();
        }
    }),
    ("outputs that no longer exist", |s| {
        for o in &mut s.outputs {
            o.name.push_str(" (gone)");
        }
    }),
    ("no outputs", |s| s.outputs.clear()),
    ("an active workspace that is not there", |s| {
        for o in &mut s.outputs {
            o.active_workspace = WorkspaceId(u64::MAX);
        }
    }),
    ("no readable layout", |s| {
        for ws in &mut s.workspaces {
            ws.layout_state = Some(serde_json::json!({"columns": [{"panes": 3}]}));
        }
    }),
    ("columns and panes out of range", |s| {
        for ws in &mut s.workspaces {
            if let Some(state) = &mut ws.layout_state {
                state["active"] = serde_json::json!(99);
                state["came_from"] = serde_json::json!(98);
                state["prev_on_removal"] = serde_json::json!(97);
                for c in state["columns"].as_array_mut().into_iter().flatten() {
                    c["active"] = serde_json::json!(96);
                    c["preset"] = serde_json::json!(95);
                }
            }
        }
    }),
    ("corrupt and duplicate grid coords", |s| {
        for (i, ws) in s.workspaces.iter_mut().enumerate() {
            match i % 3 {
                0 => {
                    ws.grid_row = Some(usize::MAX);
                    ws.grid_col = Some(usize::MAX);
                }
                1 => {
                    ws.grid_row = Some(0);
                    ws.grid_col = Some(0);
                }
                _ => {
                    ws.grid_row = None;
                    ws.grid_col = Some(7);
                }
            }
        }
    }),
];

/// Every way to damage a snapshot above, alone and in pairs, then with each bad number.
fn damaged() -> Vec<(String, WmSnapshot, Vec<WindowId>)> {
    let (clean, ids) = saved();
    let mut all = Vec::new();
    for (a, hurt_a) in DAMAGE {
        for (b, hurt_b) in DAMAGE {
            let mut snap = clean.clone();
            hurt_a(&mut snap);
            if a != b {
                hurt_b(&mut snap);
            }
            all.push((format!("{a} + {b}"), snap, ids.clone()));
        }
    }
    for v in BAD {
        for field in 0..5 {
            let mut snap = clean.clone();
            for w in &mut snap.windows {
                let r = &mut w.local_rect;
                *[
                    &mut r.x,
                    &mut r.y,
                    &mut r.width,
                    &mut r.height,
                    &mut w.depth,
                ][field] = v;
            }
            for ws in &mut snap.workspaces {
                ws.view_offset = v;
            }
            all.push((format!("{v} in field {field}"), snap, ids.clone()));
        }
    }
    all
}

#[test]
fn a_damaged_snapshot_never_loses_a_window_or_leaves_a_state_that_does_not_hold() {
    for (case, snap, ids) in damaged() {
        for outputs in [&["main"][..], &["side", "main"], &["other"]] {
            let case = format!("{case} onto {outputs:?}");
            let (mut s, remap) = live(outputs, &ids);
            let windows: Vec<WindowId> = s.windows.keys().copied().collect();
            assert!(s.restore_snapshot(&snap, &remap), "{case}");
            assert_eq!(
                s.windows.keys().copied().collect::<Vec<_>>(),
                windows,
                "{case}"
            );
            assert_consistent(&s, &case);
        }
    }
}

#[test]
fn an_output_that_is_gone_does_not_choose_what_the_surviving_one_shows() {
    let (mut snap, ids) = saved();
    // "side" was saved first, showing its own workspace; only "main" is still here.
    snap.outputs.reverse();
    snap.focused_window = None;
    let main = snap.outputs.iter_mut().find(|o| o.name == "main");
    let main = main.expect("main was saved");
    let docs = snap.workspaces.iter().find(|ws| ws.name == "docs");
    main.active_workspace = docs.expect("docs was saved").id;
    let (mut s, remap) = live(&["main"], &ids);
    assert!(s.restore_snapshot(&snap, &remap));
    let active = s.active_workspace().expect("main shows one");
    assert_eq!(s.workspaces[&active].name, "docs");
}

#[test]
fn workspaces_saved_under_one_id_all_keep_their_layout() {
    let (mut snap, ids) = saved();
    let tiles: Vec<Vec<WindowId>> = snap.workspaces.iter().map(|w| w.windows.clone()).collect();
    for ws in &mut snap.workspaces {
        ws.id = WorkspaceId(7);
    }
    let (mut s, remap) = live(&["main", "side"], &ids);
    assert!(s.restore_snapshot(&snap, &remap));
    for saved in tiles.iter().filter(|t| !t.is_empty()) {
        let homes: BTreeSet<WorkspaceId> = saved
            .iter()
            .map(|w| s.window_workspace[&remap[w]])
            .collect();
        assert_eq!(homes.len(), 1, "{saved:?} stay together");
    }
    let used: BTreeSet<&WorkspaceId> = remap.values().map(|w| &s.window_workspace[w]).collect();
    assert_eq!(used.len(), tiles.iter().filter(|t| !t.is_empty()).count());
}

#[test]
fn leaving_a_restored_fullscreen_shows_the_strip() {
    let (mut snap, ids) = saved();
    for ws in &mut snap.workspaces {
        ws.view_offset = 40_000.0;
    }
    let (mut s, remap) = live(&["main"], &ids);
    assert!(s.restore_snapshot(&snap, &remap));
    let window = remap[&ids[4]];
    s.dispatch(WmAction::FocusWindow(window));
    s.set_window_fullscreen(window, false);
    s.snap_views();
    let ws = &s.workspaces[&s.window_workspace[&window]];
    let left = s.windows[&window].local_rect.x - ws.view_offset;
    assert!(
        (-1.0..SIZE.0).contains(&left),
        "the window is at {left} in the view"
    );
}

#[test]
fn snapshot_round_trip_preserves_z_stack_back_layers_and_remapped_z_stack_home() {
    let mut src = WmState::new();
    let _ = src.add_output("main", SIZE, 1.0);
    let term = src
        .open_window(WindowSpec::new(SurfaceId(1), "term", "term"))
        .unwrap();
    let chat = src
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(2), "chat", "chat"), false)
        .unwrap();
    let popped = src
        .open_window_in_z_stack(term, WindowSpec::new(SurfaceId(3), "pop", "chat"), false)
        .unwrap();
    // Pop out `popped` so we test both stacked `chat` AND popped-out `popped` with z_stack_home!
    src.dispatch(WmAction::PromoteZStackLayer(popped));
    src.dispatch(WmAction::ToggleZStackPopOut);
    assert_eq!(src.z_stack_siblings(term), vec![term, chat]);
    assert_eq!(src.z_stack_siblings(popped), vec![popped]);
    assert_eq!(src.windows[&chat].z_stack_home, Some(term));
    assert_eq!(src.windows[&popped].z_stack_home, Some(term));
    src.dispatch(WmAction::SetProjection(CameraProjection::Perspective));

    let json = src.save_json().expect("save_json");
    let snap: WmSnapshot = serde_json::from_str(&json).expect("valid v1 json");

    // 1. Full remap preserves Pane::back AND remaps z_stack_home onto live IDs.
    let (mut dst, remap) = live(&["main"], &[term, chat, popped]);
    assert!(dst.restore_snapshot(&snap, &remap));
    let l_term = remap[&term];
    let l_chat = remap[&chat];
    let l_popped = remap[&popped];
    assert_eq!(dst.z_stack_siblings(l_term), vec![l_term, l_chat]);
    assert_eq!(dst.z_stack_siblings(l_popped), vec![l_popped]);
    assert_eq!(dst.windows[&l_chat].z_stack_home, Some(l_term));
    assert_eq!(dst.windows[&l_popped].z_stack_home, Some(l_term));
    assert_eq!(dst.windows[&l_chat].z_stack_depth, 1);
    assert!(dst.windows[&l_chat].visible);
    assert_consistent(&dst, "full z-stack restore");

    // 2. Partial remap where `term` (front + home) did NOT survive: `chat` promotes to front of
    //    the pane and BOTH `chat` and `popped` have their stale `z_stack_home` cleared!
    let (mut partial, mut partial_remap) = live(&["main"], &[chat, popped]);
    partial_remap.remove(&term);
    assert!(partial.restore_snapshot(&snap, &partial_remap));
    let p_chat = partial_remap[&chat];
    let p_popped = partial_remap[&popped];
    assert_eq!(partial.z_stack_siblings(p_chat), vec![p_chat]);
    assert_eq!(partial.windows[&p_chat].z_stack_depth, 0);
    assert_eq!(partial.windows[&p_chat].z_stack_home, None);
    assert_eq!(partial.windows[&p_popped].z_stack_home, None);
    assert_consistent(&partial, "partial z-stack restore with missing home");
}
