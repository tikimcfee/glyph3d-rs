use super::*;
use wall_core::config::GroupLayout;
use wall_core::history::TermLayout;
use wall_core::store::WallGroup;

fn term(x: f64, cols: u32) -> TermLayout {
    TermLayout {
        x,
        y: 0.0,
        cols,
        rows: 24,
        name: None,
        hidden: false,
    }
}

fn layout(terms: &[(&str, TermLayout)]) -> LayoutProjection {
    LayoutProjection {
        terminals: terms
            .iter()
            .map(|(id, t)| (id.to_string(), t.clone()))
            .collect(),
        groups: Default::default(),
        clips: Default::default(),
        strips: Default::default(),
    }
}

fn person() -> Actor {
    Actor::Person(String::new())
}

fn bot() -> Actor {
    Actor::Agent("wall-agent".into())
}

fn undo(h: &mut LinearHistory) -> Option<LayoutProjection> {
    h.undo().unwrap().map(|u| u.layout)
}

fn redo(h: &mut LinearHistory) -> Option<LayoutProjection> {
    h.redo().unwrap().map(|u| u.layout)
}

#[test]
fn a_move_undoes_and_redoes_and_an_unchanged_layout_makes_no_step() {
    let mut h = LinearHistory::new();
    let a = layout(&[("t1", term(0.0, 80))]);
    assert!(!h.record(&a, "start", &Actor::System("start".into())));
    let b = layout(&[("t1", term(10.0, 80))]);
    assert!(h.record(&b, "wall.move t1 10 0", &person()));
    assert!(!h.record(&b, "app.where", &person()));
    assert_eq!(h.depth(), (1, 0));

    assert_eq!(undo(&mut h), Some(a.clone()));
    assert_eq!(h.depth(), (0, 1));
    assert_eq!(undo(&mut h), None);
    assert_eq!(redo(&mut h), Some(b));
}

#[test]
fn termds_rounded_answer_is_part_of_the_next_steps_before_and_undo_returns_to_the_ask_before() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.record(
        &layout(&[("t1", term(0.0, 100))]),
        "wall.resize t1 100 24",
        &person(),
    );
    assert!(!h.record(
        &layout(&[("t1", term(0.0, 99))]),
        "termd answered",
        &Actor::System("termd".into())
    ));
    assert_eq!(h.depth(), (1, 0));
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].cols, 80);
    assert!(!h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "undo applied",
        &Actor::System("apply".into())
    ));
    assert_eq!(h.depth(), (0, 1), "settling an undo leaves redo alone");
    assert_eq!(redo(&mut h).unwrap().terminals["t1"].cols, 100);
}

#[test]
fn an_agents_burst_is_one_step_and_the_log_says_who_did_what() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.record(
        &layout(&[("t1", term(5.0, 80))]),
        "wall.move t1 5 0",
        &person(),
    );
    h.begin(&bot()).unwrap();
    for x in [10.0, 20.0, 30.0] {
        h.record(
            &layout(&[("t1", term(x, 80))]),
            &format!("wall.move t1 {x} 0"),
            &bot(),
        );
    }
    h.end();
    assert_eq!(h.depth(), (2, 0));
    let undone = h.undo().unwrap().unwrap();
    assert_eq!(undone.layout.terminals["t1"].x, 5.0);
    assert_eq!(undone.said, "agent:wall-agent's burst (3 change(s))");

    let mine = h.log(10, Some("agent"));
    let whats: Vec<&str> = mine.iter().map(|e| e.what.as_str()).collect();
    assert_eq!(
        whats,
        [
            "wall.move t1 30 0",
            "wall.move t1 20 0",
            "wall.move t1 10 0"
        ]
    );
    assert!(h.log(100, None).iter().any(|e| e.by == "undo"));
}

#[test]
fn undoing_a_burst_takes_back_the_persons_steps_made_during_it_and_says_so() {
    let mut h = LinearHistory::new();
    let two = |a: f64, b: f64| layout(&[("t1", term(a, 80)), ("t2", term(b, 80))]);
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.begin(&bot()).unwrap();
    h.record(&two(10.0, 0.0), "move t1", &bot());
    h.record(&two(10.0, 5.0), "drag t2", &person());
    h.record(&two(20.0, 5.0), "move t1 again", &bot());
    h.end();
    assert_eq!(h.depth(), (1, 0));
    let undone = h.undo().unwrap().unwrap();
    assert_eq!(undone.layout, two(0.0, 0.0));
    assert_eq!(
        undone.said,
        "agent:wall-agent's burst (2 change(s)), and 1 change(s) by person made during it"
    );
    assert_eq!(redo(&mut h), Some(two(20.0, 5.0)));
}

#[test]
fn a_partial_undo_never_puts_a_terminal_in_two_groups() {
    // The reviewer's case: the agent moves b from g1 to g2, a person drags f
    // into g2, the agent moves again. Undo restores a whole layout only.
    let group = |members: &[&str]| WallGroup {
        desk: Default::default(),
        name: "g".into(),
        layout: GroupLayout::Stack,
        columns: 0,
        gap: 2.0,
        origin: None,
        members: members.iter().map(|m| m.to_string()).collect(),
        split: None,
        team: None,
        active: None,
    };
    let with = |g1: &[&str], g2: &[&str], x: f64| {
        let mut l = layout(&[
            ("a", term(0.0, 80)),
            ("b", term(x, 80)),
            ("c", term(0.0, 80)),
            ("f", term(0.0, 80)),
        ]);
        l.groups.insert("g1".into(), group(g1));
        l.groups.insert("g2".into(), group(g2));
        l
    };
    let mut h = LinearHistory::new();
    h.record(
        &with(&["a", "b"], &["c"], 0.0),
        "start",
        &Actor::System("start".into()),
    );
    h.begin(&bot()).unwrap();
    h.record(&with(&["a"], &["c", "b"], 0.0), "move b to g2", &bot());
    h.record(
        &with(&["a"], &["c", "b", "f"], 0.0),
        "drag f into g2",
        &person(),
    );
    h.record(&with(&["a"], &["c", "b", "f"], 9.0), "move b", &bot());
    for _ in 0..3 {
        let Some(l) = undo(&mut h) else { break };
        let mut seen = std::collections::HashSet::new();
        for g in l.groups.values() {
            for m in &g.members {
                assert!(seen.insert(m.clone()), "{m} in two groups: {:?}", l.groups);
            }
        }
    }
}

#[test]
fn every_undo_reverts_exactly_the_newest_step_and_redo_keeps_them_all() {
    // The reviewer's case: P0 moves t2; the agent moves t1 to 1; a person
    // moves t1 to 5 (P1); the agent moves t1 to 8. No step is dropped.
    let two = |t1: f64, t2: f64| layout(&[("t1", term(t1, 80)), ("t2", term(t2, 80))]);
    let mut h = LinearHistory::new();
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.record(&two(0.0, 3.0), "P0", &person());
    h.record(&two(1.0, 3.0), "A1", &bot());
    h.record(&two(5.0, 3.0), "P1", &person());
    h.record(&two(8.0, 3.0), "A2", &bot());
    assert_eq!(undo(&mut h), Some(two(5.0, 3.0)));
    assert_eq!(undo(&mut h), Some(two(1.0, 3.0)));
    assert_eq!(undo(&mut h), Some(two(0.0, 3.0)));
    assert_eq!(undo(&mut h), Some(two(0.0, 0.0)));
    for want in [two(0.0, 3.0), two(1.0, 3.0), two(5.0, 3.0), two(8.0, 3.0)] {
        assert_eq!(redo(&mut h), Some(want));
    }
}

#[test]
fn undo_inside_an_open_burst_is_a_plain_undo_and_the_burst_folds_what_remains() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.begin(&bot()).unwrap();
    h.record(&layout(&[("t1", term(10.0, 80))]), "m1", &bot());
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 0.0);
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "undo applied",
        &Actor::System("apply".into()),
    );
    h.record(&layout(&[("t1", term(20.0, 80))]), "m2", &bot());
    h.record(&layout(&[("t1", term(30.0, 80))]), "m3", &bot());
    h.end();
    assert_eq!(h.depth(), (1, 0));
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 0.0);
}

#[test]
fn another_begin_ends_an_open_burst_and_the_log_says_whose() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.begin(&Actor::Agent("x".into())).unwrap();
    h.record(
        &layout(&[("t1", term(10.0, 80))]),
        "m1",
        &Actor::Agent("x".into()),
    );
    h.begin(&Actor::Agent("y".into())).unwrap();
    h.record(
        &layout(&[("t1", term(20.0, 80))]),
        "m2",
        &Actor::Agent("y".into()),
    );
    h.end();
    assert_eq!(h.depth(), (2, 0));
    assert!(h
        .log(20, Some("sys:history"))
        .iter()
        .any(|e| e.what == "agent:x's burst ended by agent:y's begin"));
}

#[test]
fn a_closed_terminal_is_a_barrier_and_undo_steps_over_it() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80)), ("t2", term(50.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.record(
        &layout(&[("t1", term(0.0, 80)), ("t2", term(70.0, 80))]),
        "move t2",
        &person(),
    );
    assert!(!h.record(
        &layout(&[("t2", term(70.0, 80))]),
        "t1 ended",
        &Actor::System("terminals".into())
    ));
    let back = undo(&mut h).unwrap();
    assert_eq!(back.terminals["t2"].x, 50.0);
}

#[test]
fn the_log_keeps_the_newest_entries_up_to_its_bound() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    for i in 1..=(MAX_LOG + 10) {
        h.record(
            &layout(&[("t1", term(i as f64, 80))]),
            &format!("move {i}"),
            &person(),
        );
    }
    let all = h.log(usize::MAX, None);
    assert_eq!(all.len(), MAX_LOG);
    assert_eq!(
        all[0].what,
        format!("move {}", MAX_LOG + 10),
        "newest first"
    );
    assert_eq!(all[MAX_LOG - 1].what, "move 11", "the oldest went first");
    assert!(all
        .windows(2)
        .all(|w| w[0].id.parse::<u64>().unwrap() > w[1].id.parse::<u64>().unwrap()));
    assert_eq!(h.log(3, Some("person")).len(), 3);
}

#[test]
fn terminals_coming_and_going_are_logged_apart_from_the_change_they_came_with() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    h.record(
        &layout(&[("t1", term(5.0, 80)), ("t2", term(0.0, 80))]),
        "spawn and move",
        &person(),
    );
    let log: Vec<(String, String)> = h
        .log(10, None)
        .into_iter()
        .map(|e| (e.by, e.what))
        .collect();
    assert_eq!(
        log,
        [
            ("person".to_string(), "spawn and move".to_string()),
            ("sys:terminals".to_string(), "spawn and move".to_string()),
            ("sys:terminals".to_string(), "start".to_string()),
        ]
    );
}

#[test]
fn the_steps_kept_are_capped_by_their_snapshots_memory() {
    let mut h = LinearHistory::new();
    let big = |x: f64| {
        let terms: Vec<(String, TermLayout)> =
            (0..400).map(|i| (format!("t{i}"), term(x, 80))).collect();
        LayoutProjection {
            terminals: terms.into_iter().collect(),
            groups: Default::default(),
            clips: Default::default(),
            strips: Default::default(),
        }
    };
    h.record(&big(0.0), "start", &Actor::System("start".into()));
    for i in 1..=500 {
        h.record(&big(f64::from(i)), "move all", &person());
    }
    let (kept, _) = h.depth();
    assert!(kept < 500 && kept > 50, "kept {kept}");
    assert_eq!(
        undo(&mut h).unwrap().terminals["t0"].x,
        499.0,
        "the newest steps are the ones kept"
    );
}

#[test]
fn a_step_redone_inside_a_burst_is_not_folded_into_it() {
    // The reviewer's case: P0 moves t2; begin; undo; redo; the agent moves t1; end.
    let two = |t1: f64, t2: f64| layout(&[("t1", term(t1, 80)), ("t2", term(t2, 80))]);
    let mut h = LinearHistory::new();
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.record(&two(0.0, 7.0), "P0", &person());
    h.begin(&bot()).unwrap();
    undo(&mut h);
    redo(&mut h);
    h.record(&two(9.0, 7.0), "A1", &bot());
    h.end();
    assert_eq!(h.depth(), (2, 0));
    let undone = h.undo().unwrap().unwrap();
    assert_eq!(undone.layout, two(0.0, 7.0), "t2 keeps P0's move");
    assert_eq!(undone.said, "agent:wall-agent's burst (1 change(s))");
}

#[test]
fn ending_a_burst_after_all_its_steps_were_undone_keeps_them_one_step_in_redo() {
    let one = |x: f64| layout(&[("t1", term(x, 80))]);
    let mut h = LinearHistory::new();
    h.record(&one(0.0), "start", &Actor::System("start".into()));
    h.begin(&bot()).unwrap();
    h.record(&one(10.0), "m1", &bot());
    h.record(&one(20.0), "m2", &bot());
    h.record(&one(30.0), "m3", &bot());
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 20.0);
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 10.0);
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 0.0);
    h.end();

    assert_eq!(h.depth(), (0, 1), "undone burst folds into one redo step");
    let redone = h.redo().unwrap().unwrap();
    assert_eq!(redone.layout, one(30.0));
    assert_eq!(redone.said, "agent:wall-agent's burst (3 change(s))");
    assert_eq!(h.depth(), (1, 0));
    assert_eq!(undo(&mut h).unwrap(), one(0.0));

    // Also when an earlier step before the burst was undone too (so the burst
    // sits below it in the redo stack when end runs).
    let mut h2 = LinearHistory::new();
    h2.record(&one(0.0), "start", &Actor::System("start".into()));
    h2.record(&one(5.0), "P0", &person());
    h2.begin(&bot()).unwrap();
    h2.record(&one(15.0), "m1", &bot());
    h2.record(&one(25.0), "m2", &bot());
    assert_eq!(undo(&mut h2).unwrap(), one(15.0));
    assert_eq!(undo(&mut h2).unwrap(), one(5.0));
    assert_eq!(undo(&mut h2).unwrap(), one(0.0));
    h2.end();

    assert_eq!(h2.depth(), (0, 2), "P0 plus one folded burst in redo");
    assert_eq!(redo(&mut h2).unwrap(), one(5.0));
    let burst = h2.redo().unwrap().unwrap();
    assert_eq!(burst.layout, one(25.0));
    assert_eq!(burst.said, "agent:wall-agent's burst (2 change(s))");
    assert_eq!(h2.depth(), (2, 0));
}

#[test]
fn a_step_that_both_closes_and_moves_restores_survivors_and_notes_the_close() {
    let mut h = LinearHistory::new();
    h.record(
        &layout(&[("t1", term(0.0, 80)), ("t2", term(10.0, 80))]),
        "start",
        &Actor::System("start".into()),
    );
    assert!(h.record(
        &layout(&[("t2", term(50.0, 80))]),
        "close t1 and move t2",
        &person(),
    ));
    let log_after_record: Vec<(String, String)> = h
        .log(10, None)
        .into_iter()
        .map(|e| (e.by, e.what))
        .collect();
    assert_eq!(
        log_after_record,
        [
            ("person".to_string(), "close t1 and move t2".to_string()),
            (
                "sys:terminals".to_string(),
                "close t1 and move t2".to_string()
            ),
            ("sys:terminals".to_string(), "start".to_string()),
        ]
    );

    let undone = h.undo().unwrap().expect("step is undoable");
    assert_eq!(undone.layout.terminals["t2"].x, 10.0);
    assert!(
        undone.said.contains("closed terminal(s) not restored: t1"),
        "undo reply should note the unrestored close: {:?}",
        undone.said
    );
    // Undoing must not emit a bogus sys:terminals entry pretending t1 respawned.
    let newest = h.log(1, None);
    assert_eq!(newest[0].by, "undo");
    assert_eq!(h.log(10, Some("sys:terminals")).len(), 2);

    let redone = h.redo().unwrap().expect("step is redoable");
    assert_eq!(redone.layout.terminals["t2"].x, 50.0);
}
