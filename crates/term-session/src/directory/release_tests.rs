use std::path::Path;
use std::sync::Arc;

use super::*;

fn directory() -> TerminalDirectory {
    TerminalDirectory::new(HubOptions::default(), Arc::new(|| {}))
}

/// A released group leaves at once when discovery does not list it, and only once
/// discovery stops listing it when it does.
#[test]
fn a_released_group_leaves_with_discovery() {
    let dir = directory();
    let sock = Path::new("/nonexistent/g3d-release/stream.sock");
    let held = Target::bus_stream(sock, "box", "held");
    let served = Target::bus_stream(sock, "box", "served");
    let listed = |dir: &TerminalDirectory, t: &Target| dir.snapshot().namespaces.contains_key(t);

    dir.watch(&held);
    dir.release(&held);
    assert!(!listed(&dir, &held), "unlisted: leaves at once");

    dir.set_remote_groups(sock, "box", &["served".into()]);
    dir.watch(&served);
    dir.set_remote_groups(sock, "box", &[]);
    assert!(
        listed(&dir, &served),
        "pinned: stays when its host stops serving it"
    );
    dir.set_remote_groups(sock, "box", &["served".into()]);
    dir.release(&served);
    assert!(listed(&dir, &served), "released but served: stays");
    dir.set_remote_groups(sock, "box", &[]);
    assert!(!listed(&dir, &served), "released: leaves with its host");
    assert!(dir.shared.lock().places.is_empty());
}
