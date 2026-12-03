use super::*;
use loro::ExportMode;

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

#[test]
fn a_move_undoes_and_redoes_and_an_unchanged_layout_makes_no_step() {
    let mut h = LoroHistory::new();
    let a = layout(&[("t1", term(0.0, 80))]);
    assert!(!h.record(&a, "start", &ivan()), "a terminal appearing is a barrier, not a step");
    let b = layout(&[("t1", term(10.0, 80))]);
    assert!(h.record(&b, "wall.move t1 10 0", &ivan()));
    assert!(!h.record(&b, "app.where", &ivan()));
    assert_eq!(h.depth(), (1, 0));

    assert_eq!(h.undo().unwrap(), Some(a.clone()));
    assert_eq!(h.depth(), (0, 1));
    assert_eq!(h.undo().unwrap(), None, "the appearing terminal is not undoable");
    assert_eq!(h.redo().unwrap(), Some(b));
}

#[test]
fn termds_rounded_answer_is_kept_but_undo_returns_to_the_size_before_the_ask() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    h.record(&layout(&[("t1", term(0.0, 100))]), "wall.resize t1 100 24", &ivan());
    // termd answers 99: the wall settles the document without a step.
    assert!(!h.record(&layout(&[("t1", term(0.0, 99))]), "termd answered", &Actor::System("termd".into())));
    assert_eq!(h.depth(), (1, 0));

    assert_eq!(h.undo().unwrap().unwrap().terminals["t1"].cols, 80);
    // The wall applies it: termd answers 80, nothing to settle.
    assert!(!h.record(&layout(&[("t1", term(0.0, 80))]), "undo applied", &Actor::System("apply".into())));
    assert_eq!(h.depth(), (0, 1), "settling an undo leaves redo alone");
    let redone = h.redo().unwrap().unwrap().terminals["t1"].cols;
    assert!(redone == 100 || redone == 99, "redo asks for the resize again, got {redone}");
}

#[test]
fn a_closed_terminal_is_a_barrier_and_undo_steps_over_it() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80)), ("t2", term(50.0, 80))]), "start", &ivan());
    h.record(&layout(&[("t1", term(0.0, 80)), ("t2", term(70.0, 80))]), "move t2", &ivan());
    assert!(!h.record(&layout(&[("t2", term(70.0, 80))]), "wall.close t1", &ivan()));

    let back = h.undo().unwrap().unwrap();
    assert_eq!(back.terminals["t2"].x, 50.0);
    assert!(!back.terminals.contains_key("t1"), "a closed terminal does not come back");
}

#[test]
fn an_agents_burst_is_one_step_and_the_log_says_who_did_what() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    h.record(&layout(&[("t1", term(5.0, 80))]), "wall.move t1 5 0", &ivan());
    let bot = Actor::Agent("wall-agent".into());
    h.begin(&bot).unwrap();
    for x in [10.0, 20.0, 30.0] {
        h.record(&layout(&[("t1", term(x, 80))]), &format!("wall.move t1 {x} 0"), &bot);
    }
    h.end();
    assert_eq!(h.depth(), (2, 0));
    assert_eq!(h.undo().unwrap().unwrap().terminals["t1"].x, 5.0);

    let mine = h.log(10, Some("agent"));
    let whats: Vec<&str> = mine.iter().map(|e| e.what.as_str()).collect();
    assert_eq!(whats, ["wall.move 30 0", "wall.move 20 0", "wall.move 10 0"].map(|w| w.replacen("move", "move t1", 1)).iter().map(String::as_str).collect::<Vec<_>>());
    assert!(mine.iter().all(|e| e.by == "agent:wall-agent"));
    let all = h.log(100, None);
    assert!(all.iter().any(|e| e.by == "undo"), "the undo is in the log too: {all:?}");
}

#[test]
fn undo_on_one_device_keeps_what_another_device_changed() {
    let mut a = LoroHistory::new();
    a.doc().set_peer_id(1).unwrap();
    let mut b = LoroHistory::new();
    b.doc().set_peer_id(2).unwrap();

    a.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    b.doc().import(&a.doc().export(ExportMode::all_updates()).unwrap()).unwrap();

    // A moves t1; B names it; each sees the other's.
    a.record(&layout(&[("t1", term(40.0, 80))]), "move t1", &ivan());
    let mut named = b.layout();
    named.terminals.get_mut("t1").unwrap().name = Some("build".into());
    b.record(&named, "wall.rename t1 build", &ivan());
    a.doc().import(&b.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    b.doc().import(&a.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    assert_eq!(a.layout(), b.layout());

    let back = a.undo().unwrap().unwrap();
    assert_eq!(back.terminals["t1"].x, 0.0, "A's own move is undone");
    assert_eq!(back.terminals["t1"].name.as_deref(), Some("build"), "B's rename stays");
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
    // One wall's record never deletes another's terminals.
    mac.record(&layout(&[("t1", term(1.0, 80))]), "move", &ivan());
    hub.doc().import(&mac.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    assert_eq!(hub.layout().terminals["t1"].x, 99.0);
    assert_eq!(hub.doc().get_map(TERMINALS).len(), 2);
}

#[test]
fn a_persons_change_inside_an_agents_burst_is_its_own_step_and_the_burst_stays_one() {
    let mut h = LoroHistory::new();
    let two = |a: f64, b: f64| layout(&[("t1", term(a, 80)), ("t2", term(b, 80))]);
    h.record(&two(0.0, 0.0), "start", &ivan());
    let bot = Actor::Agent("wall-agent".into());
    h.begin(&bot).unwrap();
    h.record(&two(10.0, 0.0), "move t1", &bot);
    h.record(&two(10.0, 5.0), "drag t2", &ivan()); // the person, mid-burst
    h.record(&two(20.0, 5.0), "move t1 again", &bot);
    h.end();
    assert_eq!(h.depth(), (2, 0), "the burst is one step, the drag another");

    // Undo the newest step: the agent's whole burst; the person's drag stays.
    let back = h.undo().unwrap().unwrap();
    assert_eq!((back.terminals["t1"].x, back.terminals["t2"].x), (0.0, 5.0));
    let back = h.undo().unwrap().unwrap();
    assert_eq!(back.terminals["t2"].x, 0.0);
}

#[test]
fn undo_leaves_a_field_someone_changed_since() {
    let mut h = LoroHistory::new();
    h.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    let bot = Actor::Agent("wall-agent".into());
    h.begin(&bot).unwrap();
    h.record(&layout(&[("t1", term(10.0, 100))]), "agent moves and widens t1", &bot);
    h.end();
    h.record(&layout(&[("t1", term(20.0, 100))]), "person moves t1", &ivan());
    // Undo the person's move, then the agent's step: the agent's width goes,
    // and x, which the person's undo put back to the agent's 10, goes too.
    h.undo().unwrap();
    let back = h.undo().unwrap().unwrap();
    assert_eq!((back.terminals["t1"].x, back.terminals["t1"].cols), (0.0, 80));

    // But a field another device changed since is left alone.
    let mut a = LoroHistory::new();
    a.doc().set_peer_id(1).unwrap();
    let b = LoroHistory::new();
    b.doc().set_peer_id(2).unwrap();
    a.record(&layout(&[("t1", term(0.0, 80))]), "start", &ivan());
    a.record(&layout(&[("t1", term(10.0, 80))]), "move", &ivan());
    b.doc().import(&a.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    let terms = b.doc().get_map(TERMINALS);
    let m = child_map(&terms, "local/-/t1").unwrap();
    m.insert("x", 30.0).unwrap();
    b.doc().commit();
    a.doc().import(&b.doc().export(ExportMode::all_updates()).unwrap()).unwrap();
    assert_eq!(a.undo().unwrap(), None, "x is the other device's now: nothing to undo");
    assert_eq!(a.layout().terminals["t1"].x, 30.0);
}
