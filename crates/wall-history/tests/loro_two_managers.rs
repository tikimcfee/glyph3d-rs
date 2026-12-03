//! Why the wall's undo is its own and not Loro's `UndoManager` (2026-12-03):
//! the two behaviours measured here. If a Loro release changes either, this
//! file says so by going red.

use loro::{LoroDoc, UndoManager};

fn set(doc: &LoroDoc, key: &str, v: i64, origin: &str) {
    doc.get_map("m").insert(key, v).unwrap();
    doc.set_next_commit_origin(origin);
    doc.commit();
}

fn get(doc: &LoroDoc, key: &str) -> Option<i64> {
    doc.get_map("m")
        .get(key)
        .and_then(|v| v.into_value().ok())
        .and_then(|v| v.into_i64().ok())
}

/// A group splits when another commit lands inside it, even one the
/// manager excludes and on a key the group never touches: an agent's burst
/// interrupted by a person's drag would be two undo items.
#[test]
fn a_loro_group_splits_around_an_excluded_commit() {
    let doc = LoroDoc::new();
    let mut agent = UndoManager::new(&doc);
    agent.add_exclude_origin_prefix("person");
    agent.group_start().unwrap();
    set(&doc, "b", 1, "agent");
    set(&doc, "z", 9, "person");
    set(&doc, "c", 1, "agent");
    agent.group_end();
    assert_eq!(agent.undo_count(), 2);
}

/// Undoing a map change puts the old value back even when someone changed
/// the field since: undoing an agent's move would drop the person's later one.
#[test]
fn a_loro_map_undo_overwrites_a_later_change() {
    let doc = LoroDoc::new();
    let mut agent = UndoManager::new(&doc);
    agent.add_exclude_origin_prefix("person");
    set(&doc, "x", 0, "person");
    set(&doc, "x", 10, "agent");
    set(&doc, "x", 20, "person");
    assert!(agent.undo().unwrap());
    assert_eq!(get(&doc, "x"), Some(0));
}
