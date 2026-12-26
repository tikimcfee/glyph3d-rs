//! Headless multi-output focus memory, cross-output window move, restore seeding, and output
//! removal tests for [`WmState`].

use std::collections::BTreeMap;

use super::*;

fn open_on(wm: &mut WmState, ws: WorkspaceId, surface_id: u64, title: &str) -> WindowId {
    let mut spec = WindowSpec::new(SurfaceId(surface_id), title, "glyph.term");
    spec.workspace = Some(ws);
    wm.open_window(spec).expect("open window")
}

#[test]
fn output_focus_memory_survives_past_history_cap() {
    let mut wm = WmState::new();
    let (out_a, ws_a) = wm.add_output("output-1", (1440.0, 900.0), 1.0);
    let (out_b, ws_b) = wm.add_output("output-2", (1440.0, 900.0), 1.0);

    let a1 = open_on(&mut wm, ws_a, 1, "a1");
    let a2 = open_on(&mut wm, ws_a, 2, "a2");
    // Focus `a1` specifically (not the last-opened `a2`) on `out_a`.
    wm.dispatch(WmAction::FocusWindow(a1));
    assert_eq!(wm.seat.keyboard_focus, Some(a1));

    // Switch to `out_b` and churn > Seat::HISTORY_CAP (64) distinct windows on `out_b` so `a1`
    // is completely evicted from `seat.focus_history`.
    wm.dispatch(WmAction::FocusOutput(out_b));
    assert_eq!(wm.seat.output_focus.get(&out_a), Some(&a1));
    assert_eq!(wm.seat.keyboard_focus, None);

    let mut b_wins = Vec::new();
    for i in 0..(Seat::HISTORY_CAP + 8) {
        let wid = open_on(&mut wm, ws_b, 100 + i as u64, &format!("b-{i}"));
        b_wins.push(wid);
    }
    let last_b = *b_wins.last().unwrap();
    assert_eq!(wm.seat.keyboard_focus, Some(last_b));
    assert!(
        !wm.seat.focus_history.contains(&a1),
        "a1 must be evicted from bounded focus_history"
    );
    assert_ne!(a1, a2);

    // Returning to `out_a` restores `a1` from `seat.output_focus`, and remembers `last_b` on `out_b`.
    wm.dispatch(WmAction::FocusOutput(out_a));
    assert_eq!(wm.seat.active_output, Some(out_a));
    assert_eq!(wm.seat.keyboard_focus, Some(a1));
    assert_eq!(wm.seat.output_focus.get(&out_b), Some(&last_b));

    // Switching back to `out_b` restores `last_b`.
    wm.dispatch(WmAction::FocusOutput(out_b));
    assert_eq!(wm.seat.active_output, Some(out_b));
    assert_eq!(wm.seat.keyboard_focus, Some(last_b));
}

#[test]
fn focusing_empty_output_sets_keyboard_focus_to_none_and_emits_focus_changed() {
    let mut wm = WmState::new();
    let (out_a, ws_a) = wm.add_output("output-1", (1280.0, 800.0), 1.0);
    let (out_b, _ws_b) = wm.add_output("output-2", (1280.0, 800.0), 1.0);

    let a1 = open_on(&mut wm, ws_a, 1, "a1");
    assert_eq!(wm.seat.keyboard_focus, Some(a1));
    let _ = wm.drain_effects();

    wm.dispatch(WmAction::FocusOutput(out_b));
    assert_eq!(wm.seat.active_output, Some(out_b));
    assert_eq!(wm.seat.keyboard_focus, None);
    assert_eq!(wm.focused_window_for_output(out_b), None);
    let effects = wm.drain_effects();
    assert!(
        effects.iter().any(|e| matches!(
            e,
            WmEffect::FocusChanged {
                previous: Some(p),
                current: None,
            } if *p == a1
        )),
        "focusing empty output must emit FocusChanged(Some(a1) -> None): {effects:?}"
    );

    // Focusing back to `out_a` restores `a1`.
    wm.dispatch(WmAction::FocusOutput(out_a));
    assert_eq!(wm.seat.keyboard_focus, Some(a1));
}

#[test]
fn closed_remembered_window_falls_back_to_history_then_focus_target() {
    let mut wm = WmState::new();
    let (out_a, ws_a) = wm.add_output("output-1", (1280.0, 800.0), 1.0);
    let (out_b, ws_b) = wm.add_output("output-2", (1280.0, 800.0), 1.0);

    let a1 = open_on(&mut wm, ws_a, 1, "a1");
    let a2 = open_on(&mut wm, ws_a, 2, "a2");
    let a3 = open_on(&mut wm, ws_a, 3, "a3");
    let _b1 = open_on(&mut wm, ws_b, 4, "b1");

    // Focus order on `out_a`: a1 -> a2 -> a3 (so history has a2 newer than a1, output_focus = a3).
    wm.dispatch(WmAction::FocusWindow(a1));
    wm.dispatch(WmAction::FocusWindow(a2));
    wm.dispatch(WmAction::FocusWindow(a3));
    wm.dispatch(WmAction::FocusOutput(out_b));
    assert_eq!(wm.seat.output_focus.get(&out_a), Some(&a3));

    // Close remembered `a3` while working on `out_b` -> falls back to newest in history (`a2`).
    wm.dispatch(WmAction::CloseWindow(a3));
    assert_eq!(wm.focused_window_for_output(out_a), Some(a2));
    wm.dispatch(WmAction::FocusOutput(out_a));
    assert_eq!(wm.seat.keyboard_focus, Some(a2));

    // Switch back to `out_b`, clear focus_history to test Tier-3 `Workspace::focus_target()`.
    wm.dispatch(WmAction::FocusOutput(out_b));
    wm.dispatch(WmAction::CloseWindow(a2));
    wm.seat.focus_history.retain(|&w| w != a1);
    assert_eq!(wm.focused_window_for_output(out_a), Some(a1));
    wm.dispatch(WmAction::FocusOutput(out_a));
    assert_eq!(wm.seat.keyboard_focus, Some(a1));
}

#[test]
fn focus_next_output_cycles_forward_and_backward() {
    let mut wm = WmState::new();
    let (out1, ws1) = wm.add_output("output-1", (1280.0, 800.0), 1.0);
    let (out2, ws2) = wm.add_output("output-2", (1280.0, 800.0), 1.0);
    let (out3, _ws3) = wm.add_output("output-3", (1280.0, 800.0), 1.0);

    let w1 = open_on(&mut wm, ws1, 1, "w1");
    let w2 = open_on(&mut wm, ws2, 2, "w2");
    wm.dispatch(WmAction::FocusOutput(out1));
    assert_eq!(wm.seat.active_output, Some(out1));
    assert_eq!(wm.seat.keyboard_focus, Some(w1));

    wm.dispatch(WmAction::FocusNextOutput { forward: true });
    assert_eq!(wm.seat.active_output, Some(out2));
    assert_eq!(wm.seat.keyboard_focus, Some(w2));

    wm.dispatch(WmAction::FocusNextOutput { forward: true });
    assert_eq!(wm.seat.active_output, Some(out3));
    assert_eq!(wm.seat.keyboard_focus, None);

    wm.dispatch(WmAction::FocusNextOutput { forward: true });
    assert_eq!(wm.seat.active_output, Some(out1));
    assert_eq!(wm.seat.keyboard_focus, Some(w1));

    wm.dispatch(WmAction::FocusNextOutput { forward: false });
    assert_eq!(wm.seat.active_output, Some(out3));
    assert_eq!(wm.seat.keyboard_focus, None);
}

#[test]
fn move_window_to_output_preserves_tiled_and_floating_clamps_rect_and_updates_focus() {
    let mut wm = WmState::new();
    let (out_big, ws_big) = wm.add_output("output-1", (2560.0, 1440.0), 1.0);
    let (out_small, ws_small) = wm.add_output("output-2", (1000.0, 700.0), 1.0);

    let t1 = open_on(&mut wm, ws_big, 1, "tiled-1");
    let t2 = open_on(&mut wm, ws_big, 2, "tiled-2");
    let f1 = open_on(&mut wm, ws_big, 3, "float-1");

    // Float `f1` near the far right of the 2560x1440 output.
    wm.dispatch(WmAction::FocusWindow(f1));
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: f1,
        x: 1900.0,
        y: 900.0,
        width: 1400.0,
        height: 900.0,
    });
    assert!(wm.is_floating_window(f1));

    // Move floating `f1` to smaller 1000x700 `out_small`.
    wm.dispatch(WmAction::MoveWindowToOutput {
        window: f1,
        output: out_small,
    });
    assert_eq!(wm.window_workspace.get(&f1), Some(&ws_small));
    assert!(
        wm.is_floating_window(f1),
        "floating state must be preserved"
    );
    assert_eq!(wm.seat.active_output, Some(out_small));
    assert_eq!(wm.seat.keyboard_focus, Some(f1));
    assert_eq!(wm.seat.output_focus.get(&out_small), Some(&f1));
    assert!(
        matches!(wm.seat.output_focus.get(&out_big), Some(&w) if w == t1 || w == t2),
        "source output must remember a surviving window on out_big"
    );

    let clamped = wm.floating_rect(f1).expect("floating rect on out_small");
    assert!(
        clamped.width <= 1000.0 && clamped.height <= 700.0,
        "floating size must clamp to target output bounds: {clamped:?}"
    );
    let wa_small = wm.working_area(out_small);
    assert!(
        clamped.x <= wa_small.right() - FLOAT_MIN_VISIBLE_PX + 0.5
            && clamped.y >= wa_small.y - 0.5
            && clamped.y <= wa_small.bottom() - FLOAT_MIN_VISIBLE_PX + 0.5,
        "floating origin must stay reachable on target output: {clamped:?}, wa={wa_small:?}"
    );

    // Move tiled `t1` via `MoveFocusedToOutput` to `out_small`: stays tiled and focused there.
    wm.dispatch(WmAction::FocusWindow(t1));
    wm.dispatch(WmAction::MoveFocusedToOutput { forward: true });
    assert_eq!(wm.window_workspace.get(&t1), Some(&ws_small));
    assert!(!wm.is_floating_window(t1), "tiled state must be preserved");
    assert_eq!(wm.seat.active_output, Some(out_small));
    assert_eq!(wm.seat.keyboard_focus, Some(t1));
    assert_eq!(wm.seat.output_focus.get(&out_big), Some(&t2));
    assert_eq!(wm.seat.output_focus.get(&out_small), Some(&t1));
    // Returning to `out_big` focuses remaining `t2`.
    wm.dispatch(WmAction::FocusOutput(out_big));
    assert_eq!(wm.seat.keyboard_focus, Some(t2));
}

#[test]
fn remove_output_cleans_output_focus_and_restores_surviving_focus() {
    let mut wm = WmState::new();
    let (out1, ws1) = wm.add_output("output-1", (1280.0, 800.0), 1.0);
    let (out2, ws2) = wm.add_output("output-2", (1280.0, 800.0), 1.0);

    let w1 = open_on(&mut wm, ws1, 1, "w1");
    let _w2 = open_on(&mut wm, ws1, 2, "w2");
    wm.dispatch(WmAction::FocusWindow(w1));
    wm.dispatch(WmAction::FocusOutput(out2));
    let w3 = open_on(&mut wm, ws2, 3, "w3");
    assert_eq!(wm.seat.output_focus.get(&out1), Some(&w1));
    assert_eq!(wm.seat.keyboard_focus, Some(w3));

    wm.dispatch(WmAction::RemoveOutput(out2));
    assert!(!wm.seat.output_focus.contains_key(&out2));
    assert_eq!(wm.seat.active_output, Some(out1));
    assert_eq!(
        wm.seat.keyboard_focus,
        Some(w1),
        "surviving output must restore its remembered focus w1"
    );
    assert_eq!(
        wm.window_workspace
            .get(&w3)
            .and_then(|ws| wm.workspaces.get(ws))
            .map(|ws| ws.output),
        Some(out1),
        "non-empty workspace from removed output must migrate to out1"
    );
}

#[test]
fn restore_snapshot_seeds_per_output_focus_for_every_live_output() {
    let mut src = WmState::new();
    let (s_out1, s_ws1) = src.add_output("output-1", (1440.0, 900.0), 1.0);
    let (s_out2, s_ws2) = src.add_output("output-2", (1280.0, 800.0), 1.0);
    let sw1 = open_on(&mut src, s_ws1, 1, "one");
    let sw2 = open_on(&mut src, s_ws2, 2, "two");
    src.dispatch(WmAction::FocusWindow(sw1));
    assert_eq!(src.seat.active_output, Some(s_out1));
    assert_eq!(src.outputs[&s_out2].active_workspace, s_ws2);
    let snap = src.snapshot();

    let mut dst = WmState::new();
    let (d_out1, d_ws1) = dst.add_output("output-1", (1440.0, 900.0), 1.0);
    let (d_out2, _d_ws2) = dst.add_output("output-2", (1280.0, 800.0), 1.0);
    let dw1 = open_on(&mut dst, d_ws1, 11, "one");
    let dw2 = open_on(&mut dst, d_ws1, 12, "two");
    let remap = BTreeMap::from([(sw1, dw1), (sw2, dw2)]);

    assert!(dst.restore_snapshot(&snap, &remap));
    assert_eq!(dst.seat.active_output, Some(d_out1));
    assert_eq!(dst.seat.keyboard_focus, Some(dw1));
    assert_eq!(dst.seat.output_focus.get(&d_out1), Some(&dw1));
    assert_eq!(dst.seat.output_focus.get(&d_out2), Some(&dw2));

    dst.dispatch(WmAction::FocusOutput(d_out2));
    assert_eq!(dst.seat.keyboard_focus, Some(dw2));
}

#[test]
fn move_fullscreen_floating_window_arrives_floating_and_clears_target_state() {
    let mut wm = WmState::new();
    let (out1, ws1) = wm.add_output("output-1", (1600.0, 900.0), 1.0);
    let (out2, ws2) = wm.add_output("output-2", (1280.0, 800.0), 1.0);

    let f1 = open_on(&mut wm, ws1, 1, "float-fs");
    let t2a = open_on(&mut wm, ws2, 2, "t2a");
    let _t2b = open_on(&mut wm, ws2, 3, "t2b");

    // Put `out2` into a full-width restored state AND start a resize drag on `out2` so we verify
    // both are cleanly cleared on cross-output arrival (J6).
    wm.dispatch(WmAction::FocusWindow(t2a));
    wm.dispatch(WmAction::ToggleFullWidth);
    assert!(wm.workspaces[&ws2].full_width_restore.is_some());
    wm.dispatch(WmAction::BeginResizeColumnSeam { left_col: 0 });
    assert!(wm.has_active_resize_drag());

    // Float `f1` on `out1`, then fullscreen it (so `is_floating_window(f1)` becomes false while
    // `fullscreen_restore.was_floating == true`).
    wm.dispatch(WmAction::FocusWindow(f1));
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ResizeFloating {
        window: f1,
        x: 120.0,
        y: 80.0,
        width: 640.0,
        height: 420.0,
    });
    assert!(wm.is_floating_window(f1));
    wm.dispatch(WmAction::ToggleFullscreen);
    assert_eq!(wm.workspaces[&ws1].fullscreen_window, Some(f1));
    assert!(wm.workspaces[&ws1]
        .fullscreen_restore
        .as_ref()
        .is_some_and(|r| r.was_floating));

    // Move fullscreened floating `f1` from `out1` to `out2` (D5).
    wm.dispatch(WmAction::MoveWindowToOutput {
        window: f1,
        output: out2,
    });
    assert_eq!(wm.window_workspace.get(&f1), Some(&ws2));
    assert!(
        wm.is_floating_window(f1),
        "fullscreen floating window must arrive floating on target output"
    );
    assert!(!wm.windows[&f1].flags.fullscreen);
    assert_eq!(wm.workspaces[&ws1].fullscreen_window, None);
    assert_eq!(wm.workspaces[&ws1].fullscreen_restore, None);
    assert_eq!(wm.workspaces[&ws2].fullscreen_window, None);
    assert_eq!(
        wm.workspaces[&ws2].full_width_restore, None,
        "target workspace full_width_restore must clear on cross-output move"
    );
    assert!(
        !wm.has_active_resize_drag(),
        "target workspace resize drag must clear on cross-output move"
    );
    let rect = wm.floating_rect(f1).expect("preserved floating rect");
    assert!((rect.width - 640.0).abs() < 1.0 && (rect.height - 420.0).abs() < 1.0);
    let _ = out1;
}

#[test]
fn move_window_to_output_without_follow_preserves_source_seat_focus() {
    let mut wm = WmState::new();
    let (out1, ws1) = wm.add_output("output-1", (1280.0, 800.0), 1.0);
    let (out2, ws2) = wm.add_output("output-2", (1280.0, 800.0), 1.0);

    let w1 = open_on(&mut wm, ws1, 1, "w1");
    let w2 = open_on(&mut wm, ws1, 2, "w2");
    let w_mid = open_on(&mut wm, ws1, 4, "w-mid");
    let w3 = open_on(&mut wm, ws2, 3, "w3");
    // Focus `w1`, then `w_mid` (leaving `w2` as strip neighbor of `w_mid` while `w1` is newer in
    // focus_history) so non-following move of `w_mid` tests N2: strip active syncs to `w1` too!
    wm.dispatch(WmAction::FocusWindow(w1));
    wm.dispatch(WmAction::FocusWindow(w_mid));
    assert_eq!(wm.seat.active_output, Some(out1));
    assert_eq!(wm.seat.keyboard_focus, Some(w_mid));

    // Non-following move (Wayland mode): `w_mid` moves to `out2` and is remembered in
    // `seat.output_focus[out2]`, while seat stays on `out1` focused on `w1` (history fallback)
    // AND `ws1.layout.active_window()` stays aligned with `w1` (N2).
    assert!(wm.move_window_to_output_with_follow(w_mid, out2, false));
    assert_eq!(wm.window_workspace.get(&w_mid), Some(&ws2));
    assert_eq!(wm.seat.active_output, Some(out1));
    assert_eq!(wm.seat.keyboard_focus, Some(w1));
    assert_eq!(
        wm.workspaces[&ws1].layout.active_window(),
        Some(w1),
        "strip active window must match history-fallback keyboard focus (N2)"
    );
    assert_eq!(wm.seat.output_focus.get(&out1), Some(&w1));
    assert_eq!(wm.seat.output_focus.get(&out2), Some(&w_mid));

    // When OS later focuses `out2`, `w_mid` (not old `w3`) receives focus.
    wm.dispatch(WmAction::FocusOutput(out2));
    assert_eq!(wm.seat.active_output, Some(out2));
    assert_eq!(wm.seat.keyboard_focus, Some(w_mid));
    assert_ne!(w3, w_mid);

    // "Move Here" while already active on `out2`: moving `w2` from `out1` onto active `out2`
    // focuses `w2` immediately even with `follow_focus = false`.
    assert!(wm.move_window_to_output_with_follow(w2, out2, false));
    assert_eq!(wm.seat.active_output, Some(out2));
    assert_eq!(wm.seat.keyboard_focus, Some(w2));
}
