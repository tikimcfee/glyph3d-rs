use super::*;
use loro::ExportMode;
use wall_core::config::GroupLayout;

fn term(x: f64, cols: u32) -> TermLayout {
    TermLayout { x, y: 0.0, cols, rows: 24, name: None, hidden: false }
}

fn layout(terms: &[(&str, TermLayout)]) -> LayoutProjection {
    LayoutProjection {
        terminals: terms.iter().map(|(id, t)| (id.to_string(), t.clone())).collect(),
        groups: Default::default(),
    }
}

fn ivan() -> Actor {
    Actor::Person(String::new())
}

fn bot() -> Actor {
    Actor::Agent("wall-agent".into())
}

fn undo(h: &mut LoroHistory) -> Option<LayoutProjection> {
    h.undo().unwrap().map(|u| u.layout)
}

fn redo(h: &mut LoroHistory) -> Option<LayoutProjection> {
    h.redo().unwrap().map(|u| u.layout)
}

#[test]
fn a_move_undoes_and_redoes_and_an_unchanged_layout_makes_no_step() {
    let mut h = LoroHistory::new();
    let a = layout(&[("t1", term(0.0, 80))]);
    assert!(!h.record(&a, "start", &Actor::System("start".into())));
    let b = layout(&[("t1", term(10.0, 80))]);
    assert!(h.record(&b, "wall.move t1 10 0", &ivan()));
    assert!(!h.record(&b, "app.where", &ivan()));
    assert_eq!(h.depth(), (1, 0));

    assert_eq!(undo(&mut h), Some(a.clone()));
    assert_eq!(h.depth(), (0, 1));
    assert_eq!(undo(&mut h), None);
    assert_eq!(redo(&mut h), Some(b));
}

#[test]
fn termds_rounded_answer_is_part_of_the_next_steps_before_and_undo_returns_to_the_ask_before() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &Actor::System("start".into()));
    h.record(&layout(&[("t1", term(0.0, 100))]), "wall.resize t1 100 24", &ivan());
    assert!(!h.record(&layout(&[("t1", term(0.0, 99))]), "termd answered", &Actor::System("termd".into())));
    assert_eq!(h.depth(), (1, 0));
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].cols, 80);
    assert!(!h.record(&layout(&[("t1", term(0.0, 80))]), "undo applied", &Actor::System("apply".into())));
    assert_eq!(h.depth(), (0, 1), "settling an undo leaves redo alone");
    assert_eq!(redo(&mut h).unwrap().terminals["t1"].cols, 100);
}

#[test]
fn an_agents_burst_is_one_step_and_the_log_says_who_did_what() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &Actor::System("start".into()));
    h.record(&layout(&[("t1", term(5.0, 80))]), "wall.move t1 5 0", &ivan());
    h.begin(&bot()).unwrap();
    for x in [10.0, 20.0, 30.0] {
        h.record(&layout(&[("t1", term(x, 80))]), &format!("wall.move t1 {x} 0"), &bot());
    }
    h.end();
    assert_eq!(h.depth(), (2, 0));
    let undone = h.undo().unwrap().unwrap();
    assert_eq!(undone.layout.terminals["t1"].x, 5.0);
    assert_eq!(undone.said, "agent:wall-agent's burst (3 change(s))");

    let mine = h.log(10, Some("agent"));
    let whats: Vec<&str> = mine.iter().map(|e| e.what.as_str()).collect();
    assert_eq!(whats, ["wall.move t1 30 0", "wall.move t1 20 0", "wall.move t1 10 0"]);
    assert!(h.log(100, None).iter().any(|e| e.by == "undo"));
}

#[test]
fn undoing_a_burst_takes_back_the_persons_steps_made_during_it_and_says_so() {
    let mut h = LoroHistory::new();
    let two = |a: f64, b: f64| layout(&[("t1", term(a, 80)), ("t2", term(b, 80))]);
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.begin(&bot()).unwrap();
    h.record(&two(10.0, 0.0), "move t1", &bot());
    h.record(&two(10.0, 5.0), "drag t2", &ivan());
    h.record(&two(20.0, 5.0), "move t1 again", &bot());
    h.end();
    assert_eq!(h.depth(), (1, 0));
    let undone = h.undo().unwrap().unwrap();
    assert_eq!(undone.layout, two(0.0, 0.0));
    assert_eq!(undone.said, "agent:wall-agent's burst (2 change(s)), and 1 change(s) by person made during it");
    assert_eq!(redo(&mut h), Some(two(20.0, 5.0)));
}

#[test]
fn a_partial_undo_never_puts_a_terminal_in_two_groups() {
    // The reviewer's case: the agent moves b from g1 to g2, a person drags f
    // into g2, the agent moves again. Undo restores a whole layout only.
    let group = |members: &[&str]| WallGroup {
        name: "g".into(),
        layout: GroupLayout::Tile,
        columns: 0,
        gap: 2.0,
        origin: None,
        members: members.iter().map(|m| m.to_string()).collect(),
        split: None,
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
    let mut h = LoroHistory::new();
    h.record(&with(&["a", "b"], &["c"], 0.0), "start", &Actor::System("start".into()));
    h.begin(&bot()).unwrap();
    h.record(&with(&["a"], &["c", "b"], 0.0), "move b to g2", &bot());
    h.record(&with(&["a"], &["c", "b", "f"], 0.0), "drag f into g2", &ivan());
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
    let mut h = LoroHistory::new();
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.record(&two(0.0, 3.0), "P0", &ivan());
    h.record(&two(1.0, 3.0), "A1", &bot());
    h.record(&two(5.0, 3.0), "P1", &ivan());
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
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &Actor::System("start".into()));
    h.begin(&bot()).unwrap();
    h.record(&layout(&[("t1", term(10.0, 80))]), "m1", &bot());
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 0.0);
    h.record(&layout(&[("t1", term(0.0, 80))]), "undo applied", &Actor::System("apply".into()));
    h.record(&layout(&[("t1", term(20.0, 80))]), "m2", &bot());
    h.record(&layout(&[("t1", term(30.0, 80))]), "m3", &bot());
    h.end();
    assert_eq!(h.depth(), (1, 0));
    assert_eq!(undo(&mut h).unwrap().terminals["t1"].x, 0.0);
}

#[test]
fn another_begin_ends_an_open_burst_and_the_log_says_whose() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &Actor::System("start".into()));
    h.begin(&Actor::Agent("x".into())).unwrap();
    h.record(&layout(&[("t1", term(10.0, 80))]), "m1", &Actor::Agent("x".into()));
    h.begin(&Actor::Agent("y".into())).unwrap();
    h.record(&layout(&[("t1", term(20.0, 80))]), "m2", &Actor::Agent("y".into()));
    h.end();
    assert_eq!(h.depth(), (2, 0));
    assert!(h
        .log(20, Some("sys:history"))
        .iter()
        .any(|e| e.what == "agent:x's burst ended by agent:y's begin"));
}

#[test]
fn a_closed_terminal_is_a_barrier_and_undo_steps_over_it() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80)), ("t2", term(50.0, 80))]), "start", &Actor::System("start".into()));
    h.record(&layout(&[("t1", term(0.0, 80)), ("t2", term(70.0, 80))]), "move t2", &ivan());
    assert!(!h.record(&layout(&[("t2", term(70.0, 80))]), "t1 ended", &Actor::System("terminals".into())));
    let back = undo(&mut h).unwrap();
    assert_eq!(back.terminals["t2"].x, 50.0);
}

#[test]
fn each_wall_keeps_to_its_own_host_and_namespace_keys_in_a_shared_doc() {
    let mut mac = LoroHistory::for_wall("IL-Air-M2", "rs-wall");
    let mut hub = LoroHistory::for_wall("monolith1", "rs-wall");
    mac.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    hub.record(&layout(&[("t1", term(99.0, 120))]), "start", &ivan());
    hub.doc().import(&mac.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    mac.doc().import(&hub.doc().export(ExportMode::all_updates()).unwrap()).unwrap();

    assert_eq!(mac.layout().terminals["t1"].x, 0.0);
    assert_eq!(hub.layout().terminals["t1"].x, 99.0);
    let keys: Vec<String> = mac.doc().get_map(TERMINALS).keys().map(|k| k.to_string()).collect();
    assert!(keys.contains(&"IL-Air-M2/rs-wall/t1".to_string()), "{keys:?}");
    assert!(keys.contains(&"monolith1/rs-wall/t1".to_string()), "{keys:?}");
    mac.record(&layout(&[("t1", term(1.0, 80))]), "move", &ivan());
    hub.doc().import(&mac.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    assert_eq!(hub.layout().terminals["t1"].x, 99.0);
    assert_eq!(hub.doc().get_map(TERMINALS).len(), 2);
}

#[test]
fn the_steps_kept_are_capped_by_their_snapshots_memory() {
    let mut h = LoroHistory::new();
    let big = |x: f64| {
        let terms: Vec<(String, TermLayout)> = (0..400).map(|i| (format!("t{i}"), term(x, 80))).collect();
        LayoutProjection { terminals: terms.into_iter().collect(), groups: Default::default() }
    };
    h.record(&big(0.0), "start", &Actor::System("start".into()));
    for i in 1..=500 {
        h.record(&big(f64::from(i)), "move all", &ivan());
    }
    let (kept, _) = h.depth();
    assert!(kept < 500 && kept > 50, "kept {kept}");
    assert_eq!(undo(&mut h).unwrap().terminals["t0"].x, 499.0, "the newest steps are the ones kept");
}

#[test]
fn a_step_redone_inside_a_burst_is_not_folded_into_it() {
    // The reviewer's case: P0 moves t2; begin; undo; redo; the agent moves t1; end.
    let two = |t1: f64, t2: f64| layout(&[("t1", term(t1, 80)), ("t2", term(t2, 80))]);
    let mut h = LoroHistory::new();
    h.record(&two(0.0, 0.0), "start", &Actor::System("start".into()));
    h.record(&two(0.0, 7.0), "P0", &ivan());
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
