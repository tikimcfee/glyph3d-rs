//! The history on a whole wall: verbs, termd's answers, barriers and agent bursts.

use wall_core::model::WallEffect;
use wall_core::wall::{TerminalAppeared, Wall, WallOptions};
use wall_history::LinearHistory;

fn wall_with(ids: &[&str]) -> Wall {
    let mut wall = Wall::in_memory(WallOptions::default());
    // Free canvas: these steps move terminals by hand, off any row slot.
    assert!(wall.run("wall.config strips false").text.starts_with("OK"));
    for id in ids {
        wall.terminal_appeared(TerminalAppeared::adopted(*id, 80, 24));
    }
    wall.set_history(Box::new(LinearHistory::new()));
    wall
}

fn at(wall: &Wall, id: &str) -> (f64, f64) {
    let p = wall.model().terminal(id).unwrap().position;
    (p.x, p.y)
}

fn size(wall: &Wall, id: &str) -> (u32, u32) {
    let t = wall.model().terminal(id).unwrap();
    (t.cols, t.rows)
}

/// The resizes the wall asked of termd since last drained.
fn asked(wall: &mut Wall) -> Vec<(String, u32, u32)> {
    wall.drain_effects()
        .into_iter()
        .filter_map(|e| match e {
            WallEffect::ResizeTerminal { id, cols, rows, .. } => Some((id, cols, rows)),
            _ => None,
        })
        .collect()
}

fn ok(wall: &mut Wall, line: &str) {
    let reply = wall.run(line);
    assert!(!reply.is_err(), "{line}: {}", reply.text);
}

#[test]
fn a_move_a_name_and_a_hide_undo_and_redo_one_verb_at_a_time() {
    let mut wall = wall_with(&["t1", "t2"]);
    let start = at(&wall, "t1");
    ok(&mut wall, "terminal.move t1 40 -10");
    ok(&mut wall, "wall.rename t1 build");
    ok(&mut wall, "wall.hide t2");
    ok(&mut wall, "wall.list"); // reads only: no step

    ok(&mut wall, "wall.undo");
    assert!(wall.model().is_shown("t2"));
    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().name("t1"), None);
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), start);
    assert!(
        wall.run("wall.undo").is_err(),
        "nothing older than the wall as it was"
    );

    ok(&mut wall, "wall.redo");
    assert_eq!(at(&wall, "t1"), (40.0, -10.0));
    ok(&mut wall, "wall.redo");
    assert_eq!(wall.store().name("t1"), Some("build"));
}

#[test]
fn undoing_a_resize_asks_termd_for_the_old_size_whatever_termd_rounded_to() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);
    ok(&mut wall, "terminal.resize t1 100 30");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 100, 30)]);
    // termd rounds the ask: the wall takes its answer, and that is no step.
    wall.terminal_resized("t1", 99, 30);
    assert_eq!(size(&wall, "t1"), (99, 30));

    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 80, 24)]);
    wall.terminal_resized("t1", 80, 24);
    assert_eq!(size(&wall, "t1"), (80, 24));
    let redo = wall.run("wall.redo");
    assert!(
        !redo.is_err(),
        "settling termd answer leaves redo: {}",
        redo.text
    );
    let again = asked(&mut wall);
    assert_eq!(again.len(), 1);
    assert!(again[0].1 == 99 || again[0].1 == 100, "{again:?}");
}

#[test]
fn a_closed_terminal_is_a_barrier_undo_steps_over() {
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "terminal.move t2 70 0");
    wall.terminal_ended("t1");
    assert!(wall.model().terminal("t1").is_none());
    ok(&mut wall, "wall.undo");
    assert_ne!(at(&wall, "t2"), (70.0, 0.0));
    assert!(
        wall.model().terminal("t1").is_none(),
        "a closed terminal does not come back"
    );
}

#[test]
fn an_agents_burst_undoes_as_one_and_the_history_says_whose_it_was() {
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "terminal.move t1 5 0");
    ok(&mut wall, "wall.history.begin agent wall-agent");
    ok(&mut wall, "terminal.move t1 10 0");
    ok(&mut wall, "terminal.move t2 20 0");
    ok(&mut wall, "wall.rename t2 logs");
    ok(&mut wall, "wall.history.end");

    let log = wall.run("wall.history 10 agent");
    assert!(!log.is_err(), "{}", log.text);
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    assert_eq!(
        whats,
        [
            "wall.rename t2 logs",
            "terminal.move t2 20 0",
            "terminal.move t1 10 0"
        ]
    );

    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), (5.0, 0.0));
    assert_eq!(wall.store().name("t2"), None);
    let t2 = at(&wall, "t2");
    assert_ne!(t2, (20.0, 0.0));
}

#[test]
fn another_viewers_take_never_reaches_the_history() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);
    // A phone takes the terminal at 48x28: termd says so, nobody on the wall asked.
    wall.terminal_resized("t1", 48, 28);
    assert_eq!(size(&wall, "t1"), (48, 28));
    let log = wall.run("wall.history 50");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    assert!(
        entries.iter().all(|e| e["what"] != "termd answered a size"),
        "an unasked size is not recorded: {entries:?}"
    );
    // A person's move after it undoes without asking termd for any size.
    ok(&mut wall, "terminal.move t1 9 9");
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), []);
}

#[test]
fn a_foreign_take_never_becomes_the_durable_size_and_unconfirmed_resize_never_enters_history() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);
    // Unconfirmed resize preempted by a foreign take (48x28) never enters wall-history.
    ok(&mut wall, "terminal.resize t1 100 30");
    asked(&mut wall);
    wall.terminal_resized("t1", 48, 28);
    assert_eq!(
        wall.model().terminal("t1").unwrap().durable_size(),
        (80, 24)
    );
    ok(&mut wall, "terminal.move t1 9 9");
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), []);
    assert!(
        wall.run("wall.undo").is_err(),
        "unconfirmed resize must not create a speculative history step"
    );

    // Once termd confirms 100x30, a later foreign take (48x28) still never becomes durable;
    // undoing a subsequent move asks for no size, and undoing the confirmed resize restores 80x24.
    ok(&mut wall, "terminal.resize t1 100 30");
    asked(&mut wall);
    wall.terminal_resized("t1", 100, 30);
    wall.terminal_resized("t1", 48, 28);
    ok(&mut wall, "terminal.move t1 9 9");
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), []);
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 80, 24)]);
    wall.terminal_resized("t1", 80, 24);
    ok(&mut wall, "wall.redo");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 100, 30)]);
}

#[test]
fn undo_steps_over_a_move_of_a_terminal_since_closed() {
    let mut wall = wall_with(&["t1", "t2"]);
    let t2_start = at(&wall, "t2");
    ok(&mut wall, "terminal.move t2 50 0");
    ok(&mut wall, "terminal.move t1 90 0");
    wall.terminal_ended("t1");
    let reply = wall.run("wall.undo");
    assert!(
        !reply.is_err(),
        "one undo reaches the t2 move: {}",
        reply.text
    );
    assert_eq!(at(&wall, "t2"), t2_start);
}

#[test]
fn a_close_as_a_verb_is_a_barrier_not_the_persons_step() {
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "wall.group t1 t2");
    ok(&mut wall, "terminal.move t2 50 0");
    ok(&mut wall, "wall.close t1");
    // termd confirms; nothing more for the person to undo than the move.
    wall.terminal_ended("t1");
    let log = wall.run("wall.history 20 person");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    assert!(!whats.contains(&"wall.close t1"), "{whats:?}");
}

#[test]
fn a_font_change_is_no_ones_step() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);
    let mut g = wall.model().geometry();
    g.stride.y *= 1.25;
    wall.set_geometry_preserving_panels(g);
    let rewrapped = asked(&mut wall);
    assert!(!rewrapped.is_empty(), "the font change re-wraps t1");
    // A person's move lands before termd has answered the re-wrap.
    ok(&mut wall, "terminal.move t1 5 5");
    for (id, c, r) in &rewrapped {
        wall.terminal_resized(id, *c, *r);
    }
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), [], "undoing the move asks for no size");
    assert!(
        wall.run("wall.undo").is_err(),
        "the font change is not undoable"
    );
}

#[test]
fn passive_resize_carried_across_fullscreen_never_records_user_step() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);

    // Passive font re-wrap leaves an unanswered passive canvas ask on t1.
    let mut g = wall.model().geometry();
    g.stride.y *= 1.25;
    wall.set_geometry_preserving_panels(g);
    let rewrapped = asked(&mut wall);
    assert_eq!(rewrapped.len(), 1);
    let (_, rw_cols, rw_rows) = rewrapped[0];

    // Enter fullscreen BEFORE termd answers the passive re-wrap, answer fullscreen, then exit.
    ok(&mut wall, "wall.fullscreen on t1");
    let fs_asks = asked(&mut wall);
    assert_eq!(fs_asks.len(), 1);
    wall.terminal_resized("t1", fs_asks[0].1, fs_asks[0].2);

    ok(&mut wall, "wall.fullscreen off");
    let exit_asks = asked(&mut wall);
    assert_eq!(exit_asks, [("t1".to_string(), rw_cols, rw_rows)]);
    wall.terminal_resized("t1", rw_cols, rw_rows);

    // Settling the carried passive re-wrap MUST NOT fabricate a person `terminal.resize` step (N9).
    let log = wall.run("wall.history 20 person");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    assert!(
        entries.is_empty(),
        "passive re-wrap carried across fullscreen must not record a person step: {entries:?}"
    );
    assert!(wall.run("wall.undo").is_err());
}

#[test]
fn an_undo_mid_burst_leaves_the_agents_group_open() {
    let mut wall = wall_with(&["t1"]);
    ok(&mut wall, "wall.history.begin agent x");
    ok(&mut wall, "terminal.move t1 10 0");
    ok(&mut wall, "wall.undo");
    ok(&mut wall, "terminal.move t1 20 0");
    ok(&mut wall, "terminal.move t1 30 0");
    ok(&mut wall, "wall.history.end agent x");
    let log = wall.run("wall.history 10 agent");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    assert_eq!(
        whats,
        [
            "terminal.move t1 30 0",
            "terminal.move t1 20 0",
            "terminal.move t1 10 0"
        ]
    );
    // What the agent did after the undo is one step.
    let start = at(&wall_with(&["t1"]), "t1");
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), start);
}

#[test]
fn undo_passes_over_a_closed_terminals_step_after_another_terminal_appeared() {
    // The reviewer's case: move t1, move t2, t2 closes, t3 appears.
    let mut wall = wall_with(&["t1", "t2"]);
    let t1_start = at(&wall, "t1");
    ok(&mut wall, "terminal.move t1 40 0");
    ok(&mut wall, "terminal.move t2 50 0");
    wall.terminal_ended("t2");
    wall.terminal_appeared(TerminalAppeared::adopted("t3", 80, 24));
    let reply = wall.run("wall.undo");
    assert!(!reply.is_err(), "{}", reply.text);
    assert!(reply.text.contains("terminal.move t1"), "{}", reply.text);
    assert_eq!(at(&wall, "t1"), t1_start);
}

#[test]
fn undo_keeps_a_terminal_that_appeared_since_in_its_column() {
    let mut wall = wall_with(&["t1"]);
    ok(&mut wall, "wall.rename t1 build");
    ok(&mut wall, "wall.split down t1");
    // termd answers the split's spawn: the new terminal joins t1's column.
    let request = wall
        .drain_effects()
        .into_iter()
        .find_map(|e| match e {
            WallEffect::SpawnTerminal { request, .. } => Some(request),
            _ => None,
        })
        .expect("the split asks for a terminal");
    wall.terminal_appeared(TerminalAppeared::new("t2", 40, 24).answering(request));
    let gid = wall.groups().group_of("t2").expect("t2 joined the split");
    let t2_at = at(&wall, "t2");
    asked(&mut wall);

    ok(&mut wall, "wall.undo"); // the rename
    assert_eq!(wall.store().name("t1"), None);
    let g = wall.groups().group(&gid).expect("the split is still there");
    assert!(
        g.members.contains(&"t1".to_string()) && g.members.contains(&"t2".to_string()),
        "{g:?}"
    );
    assert_eq!(at(&wall, "t2"), t2_at, "the new pane stays where it is");
    assert!(
        asked(&mut wall).is_empty(),
        "nothing in the split is resized back"
    );
}

#[test]
fn passing_over_every_step_says_so_and_leaves_the_history_on_the_wall_as_it_is() {
    // The reviewer's probe: move t1, split t1 (t2 appears), undo.
    let mut wall = wall_with(&["t1"]);
    ok(&mut wall, "terminal.move t1 40 0");
    ok(&mut wall, "wall.split down t1");
    let request = wall
        .drain_effects()
        .into_iter()
        .find_map(|e| match e {
            WallEffect::SpawnTerminal { request, .. } => Some(request),
            _ => None,
        })
        .expect("the split asks for a terminal");
    wall.terminal_appeared(TerminalAppeared::new("t2", 40, 24).answering(request));
    let t1_now = at(&wall, "t1");
    let reply = wall.run("wall.undo");
    assert!(reply.is_err(), "{}", reply.text);
    assert!(
        reply
            .text
            .contains("passed over: person: terminal.move t1 40 0"),
        "{}",
        reply.text
    );
    assert!(
        reply.text.contains("nothing else to undo"),
        "{}",
        reply.text
    );
    assert_eq!(at(&wall, "t1"), t1_now);
    // The next step starts from the wall as it is, not the passed-over state.
    ok(&mut wall, "wall.rename t1 build");
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), t1_now, "undoing the rename moves nothing");
    let log = wall.run("wall.history 5 sys:resync");
    assert!(!log.data.unwrap()["entries"].as_array().unwrap().is_empty());
}

#[test]
fn moving_a_terminal_between_groups_undoes_and_redoes_whole() {
    let mut wall = wall_with(&["t1", "t2", "t3", "t4", "t5"]);
    ok(&mut wall, "wall.group t1 t2 t5");
    ok(&mut wall, "wall.group t3 t4");
    let g1 = wall.store().group_of("t1").unwrap().to_owned();
    let g2 = wall.store().group_of("t3").unwrap().to_owned();
    ok(&mut wall, &format!("wall.group.move {g2} 300 0"));
    let before = wall.store().groups().clone();

    ok(&mut wall, &format!("wall.group.add {g2} t1"));
    assert_eq!(wall.store().group_of("t1"), Some(g2.as_str()));
    let moved = wall.store().groups().clone();

    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().group_of("t1"), Some(g1.as_str()));
    assert_eq!(
        wall.store().group(&g2).unwrap().members,
        before[&g2].members
    );
    assert_eq!(
        wall_core::split::leaves(
            &wall
                .store()
                .group(&g2)
                .unwrap()
                .split
                .as_ref()
                .unwrap()
                .tree
        ),
        ["t3", "t4"]
    );
    ok(&mut wall, "wall.redo");
    assert_eq!(wall.store().group_of("t1"), Some(g2.as_str()));
    assert_eq!(wall.store().group(&g2).unwrap().split, moved[&g2].split);
}

#[test]
fn merging_a_group_into_another_undoes_and_redoes_whole() {
    let mut wall = wall_with(&["t1", "t2", "t3", "t4"]);
    ok(&mut wall, "wall.group t1 t2");
    ok(&mut wall, "wall.group t3 t4");
    let (g1, g2) = ("g-1", "g-2");
    ok(&mut wall, &format!("wall.group.move {g2} 300 0"));
    let before = wall.store().groups().clone();
    let t3_before = wall.terminal("t3").unwrap().position;

    // Named as a member, a group gives its terminals: columns are one level.
    ok(&mut wall, &format!("wall.group.add {g1} {g2}"));
    let merged = wall.store().groups().clone();
    assert_eq!(merged[g1].members, ["t1", "t2", "t3", "t4"]);
    assert!(!merged.contains_key(g2), "g2, emptied, is gone");
    assert_ne!(wall.terminal("t3").unwrap().position, t3_before);

    ok(&mut wall, "wall.undo");
    assert_eq!(
        wall.store().groups(),
        &before,
        "one step takes the merge back whole"
    );
    assert_eq!(wall.terminal("t3").unwrap().position, t3_before);

    ok(&mut wall, "wall.redo");
    assert_eq!(wall.store().groups(), &merged);
}

#[test]
fn undo_past_a_column_members_close_keeps_the_column() {
    let mut wall = wall_with(&["t1", "t2", "t3"]);
    ok(&mut wall, "wall.group t1 t2 t3");
    let gid = wall.store().group_of("t1").unwrap().to_owned();
    ok(&mut wall, &format!("wall.group.layout {gid} tabs"));
    wall.terminal_ended("t3");
    ok(&mut wall, "wall.undo");
    let g = wall.store().group(&gid).expect("the column is still there");
    assert_eq!(g.members, ["t1", "t2"]);
    assert_eq!(
        g.layout,
        wall_core::config::GroupLayout::Stack,
        "the tabs change was undone"
    );
    assert_eq!(
        wall_core::split::leaves(&g.split.as_ref().unwrap().tree),
        ["t1", "t2"]
    );
}

#[test]
fn pending_resize_entering_fullscreen_records_no_fullscreen_or_revert_step() {
    let mut wall = wall_with(&["t1"]);
    asked(&mut wall);

    // Resize t1 on the canvas, but enter fullscreen BEFORE termd answers.
    ok(&mut wall, "terminal.resize t1 100 30");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 100, 30)]);

    ok(&mut wall, "wall.fullscreen on t1");
    let fs_asks = asked(&mut wall);
    assert_eq!(
        fs_asks.len(),
        1,
        "entering fullscreen resizes t1: {fs_asks:?}"
    );
    let (_, fs_cols, fs_rows) = fs_asks[0];
    assert_ne!((fs_cols, fs_rows), (100, 30));

    // A step while in fullscreen must keep the pending 100x30 canvas size.
    ok(&mut wall, "wall.rename t1 focus");
    // termd answers the fullscreen size while still in fullscreen.
    wall.terminal_resized("t1", fs_cols, fs_rows);

    ok(&mut wall, "wall.fullscreen off");
    let exit_asks = asked(&mut wall);
    assert_eq!(exit_asks, [("t1".to_string(), 100, 30)]);
    // A late rounded fullscreen answer before 100x30 lands must not become durable.
    wall.terminal_resized("t1", fs_cols.saturating_sub(1), fs_rows);
    wall.terminal_resized("t1", 100, 30);

    let log = wall.run("wall.history 20 person");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    // History records only confirmed sizes: `terminal.resize` lands once `termd` confirms 100x30
    // after fullscreen exit, and neither fullscreen entry/exit nor the late fs_cols-1 answer is recorded.
    assert_eq!(
        whats,
        ["terminal.resize", "wall.rename t1 focus"],
        "entering/exiting fullscreen must not record layout steps: {whats:?}"
    );

    // First undo undoes the confirmed 100x30 canvas resize back to 80x24.
    ok(&mut wall, "wall.undo");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 80, 24)]);
    wall.terminal_resized("t1", 80, 24);

    // Second undo undoes the rename and asks for no resize.
    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().name("t1"), None);
    assert_eq!(asked(&mut wall), []);
    assert!(
        wall.run("wall.undo").is_err(),
        "no fullscreen step left to undo"
    );

    // Redo restores the rename, then the confirmed 100x30 size (never the fullscreen size).
    ok(&mut wall, "wall.redo");
    assert_eq!(wall.store().name("t1"), Some("focus"));
    assert_eq!(asked(&mut wall), []);
    ok(&mut wall, "wall.redo");
    assert_eq!(asked(&mut wall), [("t1".to_string(), 100, 30)]);
}

#[test]
fn leaving_fullscreen_group_with_pending_fullscreen_resize_never_records_fullscreen_size() {
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "wall.group t1 t2");
    let gid = wall.groups().group_of("t1").expect("t1 in group");
    asked(&mut wall);

    ok(&mut wall, &format!("wall.maximize on {gid}"));
    let fs_asks = asked(&mut wall);
    assert!(
        !fs_asks.is_empty(),
        "a maximized column resizes its members"
    );
    let (_, fs_cols, fs_rows) = fs_asks[0];
    assert_ne!((fs_cols, fs_rows), (80, 24));

    // Dissolve the group while the fullscreen resize is still pending.
    ok(&mut wall, &format!("wall.ungroup {gid}"));
    // termd answers the stale fullscreen resize after t1 is no longer in fullscreen.
    wall.terminal_resized("t1", fs_cols, fs_rows);

    let log = wall.run("wall.history 20 person");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    assert_eq!(
        whats,
        [
            format!("wall.ungroup {gid}"),
            "wall.group t1 t2".to_string()
        ],
        "entering group fullscreen must not record a step: {whats:?}"
    );

    // Move t1 and undo: must not ask termd for the fullscreen size.
    ok(&mut wall, "terminal.move t1 15 15");
    asked(&mut wall);
    ok(&mut wall, "wall.undo");
    assert_eq!(
        asked(&mut wall),
        [],
        "undoing move must not re-ask fullscreen size"
    );

    // Undoing ungroup must not ask termd for the fullscreen size either.
    ok(&mut wall, "wall.undo");
    let undo_asks = asked(&mut wall);
    assert!(
        undo_asks
            .iter()
            .all(|(_, c, r)| (*c, *r) != (fs_cols, fs_rows)),
        "undo asked for fullscreen size: {undo_asks:?}"
    );
}

#[test]
fn ending_an_agents_burst_after_undoing_all_its_steps_redoes_as_one_step() {
    let mut wall = wall_with(&["t1"]);
    let start = at(&wall, "t1");

    ok(&mut wall, "wall.history.begin agent wall-agent");
    ok(&mut wall, "terminal.move t1 10 0");
    ok(&mut wall, "terminal.move t1 20 0");
    ok(&mut wall, "terminal.move t1 30 0");
    ok(&mut wall, "wall.undo");
    ok(&mut wall, "wall.undo");
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), start);

    ok(&mut wall, "wall.history.end");

    // One redo must replay the entire burst at once.
    let redone = wall.run("wall.redo");
    assert!(!redone.is_err(), "{}", redone.text);
    assert_eq!(at(&wall, "t1"), (30.0, 0.0));
    assert!(
        wall.run("wall.redo").is_err(),
        "undone burst must be a single redo step, not separate steps"
    );

    // And one undo reverts it back to start.
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), start);
}

#[test]
fn a_verb_that_closes_and_moves_undoes_the_move_and_notes_the_unrestored_close() {
    let mut wall = wall_with(&["t1", "t2", "t3"]);
    let t2_start = at(&wall, "t2");
    let t3_start = at(&wall, "t3");

    // 1. Compound verb that closes t1 AND moves t2 in one step.
    let replies = wall.run_batch(
        "close t1 and move t2",
        &["wall.close t1", "terminal.move t2 50 0"],
    );
    assert!(replies.iter().all(|r| !r.is_err()), "{replies:?}");
    assert!(wall.model().terminal("t1").is_none());
    assert_eq!(at(&wall, "t2"), (50.0, 0.0));
    // termd confirms t1 ended; that must not block undoing the move.
    wall.terminal_ended("t1");

    // The close is logged as sys:terminals AND the survivor move as person.
    let sys_log = wall.run("wall.history 20 sys:terminals");
    let sys_whats: Vec<String> = sys_log.data.unwrap()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["what"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        sys_whats.iter().any(|w| w == "close t1 and move t2"),
        "{sys_whats:?}"
    );

    // Undo restores t2's position, leaves t1 closed, and notes the unrestored close.
    let undo_reply = wall.run("wall.undo");
    assert!(!undo_reply.is_err(), "{}", undo_reply.text);
    assert_eq!(at(&wall, "t2"), t2_start, "survivor t2 must move back");
    assert!(
        wall.model().terminal("t1").is_none(),
        "closed terminal t1 must stay closed"
    );
    assert!(
        undo_reply
            .text
            .contains("closed terminal(s) not restored: t1"),
        "undo should report that t1 was not restored: {}",
        undo_reply.text
    );

    // Redo re-applies the survivor move cleanly.
    ok(&mut wall, "wall.redo");
    assert_eq!(at(&wall, "t2"), (50.0, 0.0));
    assert!(wall.model().terminal("t1").is_none());

    // 2. Also works in reverse order (move first, then close) inside an agent burst.
    ok(&mut wall, "wall.history.begin agent tidy");
    let replies2 = wall.run_batch(
        "move t3 and close t2",
        &["terminal.move t3 90 10", "wall.close t2"],
    );
    assert!(replies2.iter().all(|r| !r.is_err()), "{replies2:?}");
    ok(&mut wall, "wall.history.end");
    assert!(wall.model().terminal("t2").is_none());
    assert_eq!(at(&wall, "t3"), (90.0, 10.0));

    let burst_undo = wall.run("wall.undo");
    assert!(!burst_undo.is_err(), "{}", burst_undo.text);
    assert_eq!(at(&wall, "t3"), t3_start, "survivor t3 must move back");
    assert!(
        wall.model().terminal("t2").is_none(),
        "closed terminal t2 must stay closed"
    );
    assert!(
        burst_undo
            .text
            .contains("closed terminal(s) not restored: t2"),
        "burst undo should report unrestored t2: {}",
        burst_undo.text
    );
}

#[test]
fn pure_wall_close_in_a_three_member_group_stays_a_barrier() {
    let mut wall = wall_with(&["t1", "t2", "t3"]);
    ok(&mut wall, "wall.group t1 t2 t3");
    ok(&mut wall, "wall.rename t2 build");
    ok(&mut wall, "wall.close t1");
    wall.terminal_ended("t1");

    let log = wall.run("wall.history 20 person");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let whats: Vec<&str> = entries
        .iter()
        .map(|e| e["what"].as_str().unwrap())
        .collect();
    assert!(
        !whats.contains(&"wall.close t1"),
        "pure close must stay a barrier: {whats:?}"
    );

    // Undo reaches the rename directly instead of a no-op close step.
    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().name("t2"), None);
}

#[test]
fn closing_a_grouped_terminal_logs_sys_terminals_once() {
    let mut wall = wall_with(&["t1", "t2", "t3"]);
    ok(&mut wall, "wall.group t1 t2");
    ok(&mut wall, "wall.close t1");
    wall.terminal_ended("t1");
    ok(&mut wall, "wall.close t2");
    wall.terminal_ended("t2");

    let log = wall.run("wall.history 30 sys:terminals");
    let entries = log.data.unwrap()["entries"].as_array().unwrap().clone();
    let close_t1 = entries
        .iter()
        .filter(|e| e["what"].as_str() == Some("wall.close t1"))
        .count();
    let close_t2 = entries
        .iter()
        .filter(|e| e["what"].as_str() == Some("wall.close t2"))
        .count();
    assert_eq!(
        close_t1, 1,
        "wall.close t1 must be logged once, not duplicated for group membership cleanup: {entries:?}"
    );
    assert_eq!(
        close_t2, 1,
        "wall.close t2 must be logged once, not duplicated for group dissolution: {entries:?}"
    );
}

#[test]
fn dragging_a_terminal_out_of_a_column_undoes_in_one_step() {
    use wall_core::geom::Point;
    use wall_core::input::{Button, Mods};
    use wall_core::pointer::{Buttons, PointerEvent};
    use wall_core::wall::NoScreens;

    let drag_bar = |wall: &mut Wall, id: &str, to_world: Point| {
        let frame = wall.frame();
        let bar = frame
            .title_bars
            .iter()
            .find(|b| b.terminal_id == id)
            .expect("title bar")
            .rect;
        let from_world = Point::new((bar.min_x + bar.max_x) * 0.5, (bar.min_y + bar.max_y) * 0.5);
        let from = wall.model().camera().to_screen(from_world);
        let to = wall.model().camera().to_screen(to_world);
        let nest_mods = Mods {
            ctrl: true,
            alt: true,
            ..Mods::default()
        };
        let ev = |p: Point, btn, btns, mods| PointerEvent {
            pointer_id: 1,
            x: p.x,
            y: p.y,
            button: btn,
            buttons: btns,
            mods,
            time_ms: 0.0,
        };
        wall.pointer_down(
            &ev(from, Some(Button::Left), Buttons::LEFT, Mods::default()),
            &NoScreens,
        );
        for k in 1..=3 {
            let f = f64::from(k) / 3.0;
            let p = Point::new(from.x + (to.x - from.x) * f, from.y + (to.y - from.y) * f);
            wall.pointer_move(&ev(p, None, Buttons::LEFT, nest_mods), &NoScreens);
        }
        wall.pointer_up(
            &ev(to, Some(Button::Left), Buttons::NONE, nest_mods),
            &NoScreens,
        );
    };

    let mut wall = wall_with(&["t1", "t2", "t3"]);
    ok(&mut wall, "wall.snap off");
    ok(&mut wall, "wall.group t1 t2 t3");
    let g1 = wall.groups().group_of("t1").unwrap();
    // Close enough that t3's title bar is taller than the frame's edge band.
    ok(&mut wall, "wall.reveal t3");
    for step in 0..64 {
        if !wall.tick(0.25, f64::from(step + 1) * 250.0) {
            break;
        }
    }

    let t3_before = at(&wall, "t3");
    let frame = wall
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let outside = Point::new(frame.max_x + 140.0, (frame.min_y + frame.max_y) * 0.5);

    drag_bar(&mut wall, "t3", outside);
    assert_eq!(wall.groups().group_of("t3"), None, "t3 left its column");
    assert_eq!(wall.groups().group(&g1).unwrap().members, ["t1", "t2"]);

    // One undo puts t3 back in its column at its pre-drag spot.
    ok(&mut wall, "wall.undo");
    assert_eq!(
        wall.groups().group_of("t3").as_deref(),
        Some(g1.as_str()),
        "t3 restored to g1"
    );
    assert_eq!(
        at(&wall, "t3"),
        t3_before,
        "t3 returned to its pre-drag position"
    );
}

#[test]
fn clip_ops_are_steps_undo_puts_a_clip_back_and_takes_one_away() {
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "terminal.move t2 200 0");
    ok(&mut wall, "wall.graph.link t1 t2");
    ok(&mut wall, "wall.clip.add 100 0 0 t1 t2");
    ok(&mut wall, "wall.clip.rotate c-1 +15");
    assert_eq!(wall.store().clips()["c-1"].angle, 15.0);

    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().clips()["c-1"].angle, 0.0, "the turn undone");
    ok(&mut wall, "wall.undo");
    assert!(wall.store().clips().is_empty(), "the clip undone");
    ok(&mut wall, "wall.redo");
    assert_eq!(wall.store().clips()["c-1"].strands.len(), 1);
    ok(&mut wall, "wall.clip.remove c-1");
    assert!(wall.store().clips().is_empty());
    ok(&mut wall, "wall.undo");
    assert_eq!(
        wall.store().clips()["c-1"].strands[0],
        wall_core::clips::Pair::new("t1", "t2"),
        "a removed clip comes back with its strands"
    );
}

#[test]
fn undo_after_an_unlink_does_not_bring_back_the_strand_that_left_with_it() {
    let mut wall = wall_with(&["t1", "t2", "t3"]);
    ok(&mut wall, "terminal.move t2 200 0");
    ok(&mut wall, "terminal.move t3 200 -60");
    ok(&mut wall, "wall.graph.link t1 t2");
    ok(&mut wall, "wall.graph.link t1 t3");
    ok(&mut wall, "wall.clip.add 100 0 0 t1 t2 t1 t3");
    let start = at(&wall, "t1");
    ok(&mut wall, "terminal.move t1 -20 0");
    assert_ne!(at(&wall, "t1"), start);
    // The unlink takes t1-t2's strand out with its edge: no one's step.
    ok(&mut wall, "wall.graph.unlink t1 t2");
    let held = |wall: &Wall| wall.store().clips().get("c-1").map(|c| c.strands.clone());
    let only_t3 = Some(vec![wall_core::clips::Pair::new("t1", "t3")]);
    assert_eq!(held(&wall), only_t3);
    // Undo steps back over the move, and the strand stays out.
    ok(&mut wall, "wall.undo");
    assert_eq!(at(&wall, "t1"), start, "the move undone");
    assert_eq!(held(&wall), only_t3, "no strand without its edge");
    // Undoing the clip and redoing it: the strand still stays out.
    ok(&mut wall, "wall.undo");
    assert_eq!(held(&wall), None);
    ok(&mut wall, "wall.redo");
    assert_eq!(held(&wall), only_t3);
    // The edge back, a strand can be tied again.
    ok(&mut wall, "wall.graph.link t1 t2");
    ok(&mut wall, "wall.clip.tie c-1 t1 t2");
    assert_eq!(held(&wall).map(|s| s.len()), Some(2));
}

fn fleet(wall: &mut Wall, gen: u64, ui_parent: &str) {
    use wall_core::bus::{AgentRecord, AgentsSnapshot};
    let agent = |name: &str, parent: &str| AgentRecord {
        name: name.to_owned(),
        host: Some("m2".to_owned()),
        parent: parent.to_owned(),
        live: true,
        ..Default::default()
    };
    wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen,
            host: Some("m2".to_owned()),
            agents: vec![agent("lead", ""), agent("ui", ui_parent)],
            ..Default::default()
        }),
        "",
    );
}

#[test]
fn a_pair_removed_on_purpose_then_back_keeps_its_strand_through_a_feed_gap_and_an_undo() {
    let mut wall = wall_with(&["t1", "t2"]);
    fleet(&mut wall, 1, "");
    ok(&mut wall, "wall.graph.link t1 t2");
    ok(&mut wall, "wall.graph.link lead@m2 ui@m2");
    ok(&mut wall, "wall.clip.add 100 0 0 t1 t2 lead@m2 ui@m2");
    // A step whose layout holds the strand, then the pair removed on purpose.
    ok(&mut wall, "terminal.move t2 30 0");
    ok(&mut wall, "wall.graph.unlink lead@m2 ui@m2");
    let pair = wall_core::clips::Pair::new("lead@m2", "ui@m2");
    let holds = |wall: &Wall| wall.store().clips()["c-1"].holds(&pair);
    assert!(!holds(&wall));
    // The fleet shows the pair a moment (drawn) and drops it, nobody tying
    // it: undoing the older step does not bring the strand back.
    fleet(&mut wall, 2, "lead");
    let _ = wall.frame();
    fleet(&mut wall, 3, "");
    ok(&mut wall, "wall.undo");
    assert!(!holds(&wall), "seen drawn is not tied again");
    ok(&mut wall, "wall.redo");
    // A refused tie (no such clip) un-forgets nothing either.
    assert!(wall.run("wall.clip.tie c-9 lead@m2 ui@m2").is_err());
    ok(&mut wall, "wall.undo");
    assert!(!holds(&wall), "a refused tie is no tie");
    ok(&mut wall, "wall.redo");
    // Back as a spawn, and tied in again on purpose.
    fleet(&mut wall, 4, "lead");
    ok(&mut wall, "wall.clip.tie c-1 lead ui");
    assert!(holds(&wall));
    // The feed drops it a moment: no edge, and an unrelated undo must not
    // take the strand.
    fleet(&mut wall, 5, "");
    ok(&mut wall, "terminal.move t1 -20 0");
    ok(&mut wall, "wall.undo");
    assert!(holds(&wall), "absence alone never takes a strand");
}

#[test]
fn bare_agent_names_tie_once_the_bus_is_read_or_when_the_graph_has_them() {
    use wall_core::bus::{AgentRecord, AgentsSnapshot};
    // Read, with agents the bus names without a host.
    let mut wall = wall_with(&["t1"]);
    let agent = |name: &str| AgentRecord {
        name: name.to_owned(),
        live: true,
        ..Default::default()
    };
    wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            agents: vec![agent("solo"), agent("duo")],
            ..Default::default()
        }),
        "",
    );
    ok(&mut wall, "wall.graph.link solo duo");
    ok(&mut wall, "wall.clip.add 0 0 0 solo duo");
    // Not read (no agent CLI at all): a link drawn with bare names can be tied.
    let mut bare = wall_with(&["t1"]);
    ok(&mut bare, "wall.graph.link lead ui");
    ok(&mut bare, "wall.clip.add 0 0 0 lead ui");
    // Not read, and a name the graph has not got: refused.
    assert!(bare.run("wall.clip.add 0 0 0 lead stranger").is_err());
}

/// `gx-lead` and `gx-ui`, the terminals of agents lead and ui on m2: the pair
/// linked, then unlinked on purpose, then back as a spawn and drawn.
fn agents_forgotten_then_back() -> (Wall, wall_core::geom::Point) {
    let mut wall = wall_with(&["gx-lead", "gx-ui"]);
    ok(&mut wall, "wall.agents.teams off");
    ok(&mut wall, "terminal.move gx-ui 300 0");
    fleet(&mut wall, 1, "");
    ok(&mut wall, "wall.graph.link lead@m2 ui@m2");
    ok(&mut wall, "wall.graph.unlink lead@m2 ui@m2");
    fleet(&mut wall, 2, "lead");
    let f = wall.frame();
    let e = f.graph_edges.first().expect("the spawn is drawn");
    (wall, e.points[e.points.len() / 2])
}

/// The feed drops the spawn a moment, and an unrelated step is undone.
fn gap_and_undo(wall: &mut Wall) {
    fleet(wall, 3, "");
    ok(wall, "terminal.move gx-lead -20 0");
    ok(wall, "wall.undo");
}

#[test]
fn a_tie_line_or_a_gather_ties_a_forgotten_pair_on_purpose() {
    let pair = wall_core::clips::Pair::new("lead@m2", "ui@m2");
    // A tie line across the wire.
    let (mut wall, mid) = agents_forgotten_then_back();
    ok(
        &mut wall,
        &format!(
            "wall.clip.cut {} {} {} {}",
            mid.x,
            mid.y + 10.0,
            mid.x,
            mid.y - 10.0
        ),
    );
    assert!(wall.store().clips()["c-1"].holds(&pair));
    gap_and_undo(&mut wall);
    assert!(
        wall.store().clips()["c-1"].holds(&pair),
        "tied by a tie line: kept"
    );
    // A clip dropped across it, gathering it.
    let (mut wall, mid) = agents_forgotten_then_back();
    ok(&mut wall, &format!("wall.clip.add {} {} 90", mid.x, mid.y));
    ok(&mut wall, "wall.clip.gather c-1");
    assert!(wall.store().clips()["c-1"].holds(&pair));
    gap_and_undo(&mut wall);
    assert!(
        wall.store().clips()["c-1"].holds(&pair),
        "tied by a gather: kept"
    );
}

#[test]
fn a_clip_drag_is_one_undo_step() {
    use wall_core::input::{Button, Mods};
    use wall_core::pointer::{Buttons, PointerEvent};
    use wall_core::wall::NoScreens;
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "terminal.move t2 300 0");
    ok(&mut wall, "wall.graph.link t1 t2");
    let mid = {
        let f = wall.frame();
        let e = &f.graph_edges[0];
        e.points[e.points.len() / 2]
    };
    ok(
        &mut wall,
        &format!("wall.clip.add {} {} 90 t1 t2", mid.x, mid.y),
    );
    let _ = wall.frame();
    // The undo depth, as `wall.history` reports it ("· undo N ·").
    let depth = |wall: &mut Wall| -> usize {
        let text = wall.run("wall.history").text;
        let at = text.find("undo ").expect("an undo count") + 5;
        text[at..]
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let before = depth(&mut wall);
    let start = wall.store().clips()["c-1"].clone();
    let ev = |at: wall_core::geom::Point, button: Option<Button>, buttons: Buttons, t: f64| {
        PointerEvent {
            x: at.x,
            y: at.y,
            button,
            buttons,
            mods: Mods::default(),
            pointer_id: 1,
            time_ms: t,
        }
    };
    let s0 = wall.camera().to_screen(mid);
    let path: Vec<_> = (1..=5)
        .map(|i| wall_core::geom::Point::new(s0.x + 8.0 * i as f64, s0.y))
        .collect();
    wall.pointer_down(&ev(s0, Some(Button::Left), Buttons::LEFT, 10.0), &NoScreens);
    for (i, p) in path.iter().enumerate() {
        wall.pointer_move(&ev(*p, None, Buttons::LEFT, 20.0 + i as f64), &NoScreens);
    }
    wall.pointer_up(
        &ev(path[4], Some(Button::Left), Buttons::NONE, 40.0),
        &NoScreens,
    );
    assert_ne!(wall.store().clips()["c-1"].x, start.x, "it moved");
    assert_eq!(depth(&mut wall), before + 1, "the whole drag is one step");
    ok(&mut wall, "wall.undo");
    assert_eq!(wall.store().clips()["c-1"], start, "one undo puts it back");
}

#[test]
fn a_clip_drag_cancelled_after_a_mid_drag_step_is_recorded_put_back() {
    use wall_core::input::{Button, Mods};
    use wall_core::pointer::{Buttons, PointerEvent};
    use wall_core::wall::NoScreens;
    let mut wall = wall_with(&["t1", "t2"]);
    ok(&mut wall, "terminal.move t2 300 0");
    ok(&mut wall, "wall.graph.link t1 t2");
    let mid = {
        let f = wall.frame();
        let e = &f.graph_edges[0];
        e.points[e.points.len() / 2]
    };
    ok(
        &mut wall,
        &format!("wall.clip.add {} {} 90 t1 t2", mid.x, mid.y),
    );
    let _ = wall.frame();
    let start = wall.store().clips()["c-1"].clone();
    let ev = |x: f64, y: f64, button: Option<Button>, buttons: Buttons, t: f64| PointerEvent {
        x,
        y,
        button,
        buttons,
        mods: Mods::default(),
        pointer_id: 1,
        time_ms: t,
    };
    let s0 = wall.camera().to_screen(mid);
    wall.pointer_down(
        &ev(s0.x, s0.y, Some(Button::Left), Buttons::LEFT, 10.0),
        &NoScreens,
    );
    wall.pointer_move(
        &ev(s0.x + 40.0, s0.y, None, Buttons::LEFT, 20.0),
        &NoScreens,
    );
    // Something records the layout mid-drag (a verb from the CLI), the clip
    // where the drag has it.
    ok(&mut wall, "terminal.move t1 -10 0");
    // The drag is cancelled: the clip goes back, and that is recorded.
    wall.blur();
    assert_eq!(wall.store().clips()["c-1"], start);
    // A later step undone leaves the clip where the cancel put it.
    ok(&mut wall, "terminal.move t2 320 0");
    ok(&mut wall, "wall.undo");
    assert_eq!(
        wall.store().clips()["c-1"],
        start,
        "the put-back was recorded"
    );
}

#[test]
fn rejected_optimistic_terminal_resize_records_rollback_so_undo_stays_in_sync() {
    use wall_core::conn::ResizeRejectReason;

    let mut wall = wall_with(&["t1"]);
    assert_eq!(
        wall.model().terminal("t1").unwrap().durable_size(),
        (80, 24)
    );

    // Optimistic `terminal.resize` records 140x42 in history, then termd rejects it with too_large.
    ok(&mut wall, "terminal.resize t1 140 42");
    wall.drain_effects();
    assert!(wall.terminal_resize_rejected("t1", ResizeRejectReason::TooLarge));
    assert_eq!(
        wall.model().terminal("t1").unwrap().durable_size(),
        (80, 24)
    );

    // Perform an unrelated move and undo it: undo MUST restore position while keeping t1 at 80x24
    // (never jumping back to the rejected 140x42!).
    let orig_pos = wall.model().terminal("t1").unwrap().position;
    ok(&mut wall, "terminal.move t1 250 120");
    wall.drain_effects();
    ok(&mut wall, "wall.undo");
    let undo_effs = wall.drain_effects();
    assert_eq!(wall.model().terminal("t1").unwrap().position, orig_pos);
    assert_eq!(
        wall.model().terminal("t1").unwrap().durable_size(),
        (80, 24)
    );
    assert!(
        !undo_effs.iter().any(|e| matches!(
            e,
            wall_core::model::WallEffect::ResizeTerminal {
                cols: 140,
                rows: 42,
                ..
            }
        )),
        "undo after a rejected resize must never replay the rejected 140x42 size: {undo_effs:?}"
    );
}

#[test]
fn undo_and_redo_group_add_restores_non_owner_box_without_resize() {
    use wall_core::conn::Role;

    let mut wall = wall_with(&["own"]);
    // Another device owns it (a vacant one the layout would take for the wall).
    wall.terminal_appeared(
        TerminalAppeared::adopted("att", 100, 30)
            .with_role(Role::Attach)
            .with_owner(Some(wall_core::conn::OwnerInfo {
                conn: 7,
                client: "rmuxai-input/handset".into(),
                transient: false,
            })),
    );
    wall.set_history(Box::new(LinearHistory::new()));
    wall.drain_effects();

    ok(&mut wall, "wall.group own");
    let sgid = wall.groups().group_of("own").expect("column seed");
    wall.drain_effects();

    // Add non-owner Attach panel into smaller split group -> fits box via fit_ratio < 1.0.
    ok(&mut wall, &format!("wall.group.add {sgid} att"));
    let add_effs = wall.drain_effects();
    assert!(
        !add_effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal { id, .. } | WallEffect::TakeTerminal { id, .. } if id == "att"
        )),
        "adding Attach panel must never emit Resize/Take: {add_effs:?}"
    );
    let fitted = wall.model().terminal("att").unwrap();
    assert!(
        fitted.box_size().0 < 100 && fitted.fit_ratio() < 1.0,
        "expected Attach panel fitted into split pane, got box={:?} fit={}",
        fitted.box_size(),
        fitted.fit_ratio()
    );

    // Undo the group add -> `att` leaves the group and MUST restore its durable box (100x30, fit=1.0).
    ok(&mut wall, "wall.undo");
    let undo_effs = wall.drain_effects();
    assert!(
        !undo_effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal { id, .. } | WallEffect::TakeTerminal { id, .. } if id == "att"
        )),
        "undoing group add must never emit Resize/Take for Attach panel: {undo_effs:?}"
    );
    assert_eq!(wall.groups().group_of("att"), None);
    let after_undo = wall.model().terminal("att").unwrap();
    assert_eq!(
        after_undo.box_size(),
        (100, 30),
        "undoing group add must restore non-owner box to durable 100x30"
    );
    assert_eq!(after_undo.fit_ratio(), 1.0);

    // Redo puts `att` back into the split pane -> re-fitted cleanly via Groups::relayout_all.
    ok(&mut wall, "wall.redo");
    let after_redo = wall.model().terminal("att").unwrap();
    assert_eq!(
        wall.groups().group_of("att").as_deref(),
        Some(sgid.as_str())
    );
    assert!(after_redo.box_size().0 < 100 && after_redo.fit_ratio() < 1.0);
}

#[test]
fn undo_back_to_tile_group_with_closed_bottom_row_scales_height_via_groups() {
    let mut wall = wall_with(&["t1", "t2", "t3", "t4"]);
    ok(&mut wall, "wall.snap off");
    ok(&mut wall, "wall.group t1 t2 t3");
    let gid = wall.groups().group_of("t1").expect("tile group");
    let r0 = wall.model().terminal("t1").unwrap().rows;
    let h_two_rows = wall.groups().group(&gid).unwrap().split.as_ref().unwrap().h;

    // Make a later layout step (move standalone t4), then close bottom-row member t3.
    ok(&mut wall, "terminal.move t4 320 -40");
    wall.terminal_ended("t3");
    assert!(wall.model().terminal("t3").is_none());

    // Undo steps back over the close barrier to the snapshot where `gid` still named [t1, t2, t3]:
    // `apply_layout` must delegate tile tree + height scaling to `Groups::tile_grid`, shrinking
    // `split.h` from 2 rows to 1 row instead of stretching t1 and t2 to 2x height.
    ok(&mut wall, "wall.undo");
    let h_after = wall.groups().group(&gid).unwrap().split.as_ref().unwrap().h;
    assert!(
        h_after < h_two_rows * 0.75,
        "undoing back to tile group with closed bottom row must shrink split.h to 1 row: before={h_two_rows} after={h_after}"
    );
    assert_eq!(
        wall.model().terminal("t1").unwrap().rows,
        r0,
        "t1 must keep its 1-row height instead of stretching to 2x"
    );
}

// ── With the rows on (`strips`, the wall's default) ─────────────────────────

/// A wall with the rows on, `ids` adopted in order, and a history.
fn rows_wall(ids: &[&str]) -> Wall {
    let mut wall = Wall::in_memory(WallOptions::default());
    for id in ids {
        wall.terminal_appeared(TerminalAppeared::adopted(*id, 80, 24));
    }
    wall.set_history(Box::new(LinearHistory::new()));
    wall
}

fn rows(wall: &Wall) -> Vec<Vec<String>> {
    wall.store()
        .strips()
        .rows
        .iter()
        .map(|r| r.slots.clone())
        .collect()
}

fn person_whats(wall: &mut Wall) -> Vec<String> {
    let log = wall.run("wall.history 20 person");
    log.data.unwrap()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["what"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn with_rows_undo_passes_over_a_step_whose_terminal_closed() {
    let mut wall = rows_wall(&["t1", "t2"]);
    assert!(wall.config().strips);
    ok(&mut wall, "wall.rename t2 build");
    ok(&mut wall, "wall.close t2");
    wall.terminal_ended("t2");
    let reply = wall.run("wall.undo");
    assert!(reply.is_err(), "nothing left to undo: {}", reply.text);
    assert!(reply.text.contains("passed over"), "{}", reply.text);
}

#[test]
fn with_rows_a_close_that_closes_up_its_row_is_a_barrier_not_the_persons_step() {
    let mut wall = rows_wall(&["t1", "t2"]);
    assert_eq!(rows(&wall), [["t1", "t2"]]);
    let t2_before = at(&wall, "t2");
    ok(&mut wall, "wall.close t1");
    wall.terminal_ended("t1");
    assert_ne!(at(&wall, "t2"), t2_before, "the row closed up");
    let whats = person_whats(&mut wall);
    assert!(!whats.iter().any(|w| w == "wall.close t1"), "{whats:?}");
    let reply = wall.run("wall.undo");
    assert!(reply.is_err(), "no step of the person's: {}", reply.text);
}

#[test]
fn with_rows_an_older_step_keeps_a_newer_units_place() {
    let mut wall = rows_wall(&["t1", "t2"]);
    ok(&mut wall, "wall.focus t1");
    ok(&mut wall, "wall.strip.move right");
    assert_eq!(rows(&wall), [["t2", "t1"]]);
    // t3, asked for at a point, floats there; then the move is undone.
    ok(&mut wall, "wall.spawn 400 -400");
    let request = wall
        .drain_effects()
        .into_iter()
        .find_map(|e| match e {
            WallEffect::SpawnTerminal { request, .. } => Some(request),
            _ => None,
        })
        .expect("the spawn asks for a terminal");
    wall.terminal_appeared(TerminalAppeared::new("t3", 80, 24).answering(request));
    assert!(wall.store().strips().floating.contains("t3"));
    let reply = wall.run("wall.undo");
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(rows(&wall), [["t1", "t2"]]);
    assert!(
        wall.store().strips().floating.contains("t3"),
        "t3 still floats: the undo knew nothing of it"
    );
}

#[test]
fn with_rows_a_rows_only_step_is_logged() {
    let mut wall = rows_wall(&["t1", "t2"]);
    ok(&mut wall, "wall.strip.float on t2");
    let whats = person_whats(&mut wall);
    assert!(
        whats.iter().any(|w| w == "wall.strip.float on t2"),
        "{whats:?}"
    );
}

/// A close that dissolves a column, made while the rows were not being kept
/// (turned off after they were used, or something fullscreen): the barrier
/// alone, as on a wall that never had rows.
#[test]
fn a_close_dissolving_a_column_while_the_rows_wait_is_a_barrier() {
    for wait in ["strips off", "fullscreen"] {
        let mut wall = rows_wall(&["t1", "t2", "t3"]);
        ok(&mut wall, "wall.group t1 t2");
        match wait {
            "strips off" => ok(&mut wall, "wall.config strips false"),
            _ => ok(&mut wall, "wall.fullscreen on t3"),
        }
        ok(&mut wall, "wall.close t1");
        wall.terminal_ended("t1");
        let whats = person_whats(&mut wall);
        assert!(
            !whats.iter().any(|w| w == "wall.close t1"),
            "{wait}: {whats:?}"
        );
    }
}

/// Floating units have no order: a close that dissolves one floating column into
/// a lone terminal is still the barrier alone.
#[test]
fn with_rows_a_close_dissolving_a_floating_column_is_a_barrier() {
    let mut wall = rows_wall(&["t1", "t2", "t3", "t4"]);
    ok(&mut wall, "wall.group t1 t2");
    ok(&mut wall, "wall.group t3 t4");
    let g1 = wall.groups().group_of("t1").unwrap();
    let g2 = wall.groups().group_of("t3").unwrap();
    ok(&mut wall, &format!("wall.strip.float on {g1}"));
    ok(&mut wall, &format!("wall.strip.float on {g2}"));
    ok(&mut wall, "wall.close t2");
    wall.terminal_ended("t2");
    let floating = &wall.store().strips().floating;
    assert!(
        floating.contains("t1") && floating.contains(&g2),
        "{floating:?}"
    );
    let whats = person_whats(&mut wall);
    assert!(!whats.iter().any(|w| w == "wall.close t2"), "{whats:?}");
}
