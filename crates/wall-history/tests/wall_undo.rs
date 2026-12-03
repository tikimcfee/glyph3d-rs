//! The history on a whole wall: verbs, termd's answers, barriers and agent bursts.

use wall_core::model::WallEffect;
use wall_core::wall::{TerminalAppeared, Wall, WallOptions};
use wall_history::LoroHistory;

fn wall_with(ids: &[&str]) -> Wall {
    let mut wall = Wall::in_memory(WallOptions::default());
    for id in ids {
        wall.terminal_appeared(TerminalAppeared::adopted(*id, 80, 24));
    }
    wall.set_history(Box::new(LoroHistory::new()));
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
            WallEffect::ResizeTerminal { id, cols, rows } => Some((id, cols, rows)),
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
    assert!(wall.run("wall.undo").is_err(), "nothing older than the wall as it was");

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
    assert!(!redo.is_err(), "settling termd answer leaves redo: {}", redo.text);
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
    assert!(wall.model().terminal("t1").is_none(), "a closed terminal does not come back");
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
    let whats: Vec<&str> = entries.iter().map(|e| e["what"].as_str().unwrap()).collect();
    assert_eq!(whats, ["wall.rename t2 logs", "terminal.move t2 20 0", "terminal.move t1 10 0"]);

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
