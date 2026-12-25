use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Condvar, Mutex};

use termd_client::Error;

use super::controller::watch;
use super::types::{AttemptStart, PlaceConn, Refresh};
use super::*;

fn shared() -> Shared {
    Shared {
        options: HubOptions::default(),
        wake: Arc::new(|| {}),
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        snapshot_version: AtomicU64::new(0),
        has_done: AtomicBool::new(false),
        has_acked: AtomicBool::new(false),
        has_captured: AtomicBool::new(false),
    }
}

/// Makes a place under `key` as `watch` does; returns its generation.
fn place_at(sh: &Shared, key: &Target) -> u64 {
    let mut st = sh.lock();
    st.next_generation += 1;
    let generation = st.next_generation;
    st.places.insert(
        key.clone(),
        Place {
            generation,
            ..Place::default()
        },
    );
    sh.publish(&mut st, key, NsState::Connecting);
    generation
}

fn state(sh: &Shared, key: &Target) -> Option<NsState> {
    sh.lock().snapshot.namespaces.get(key).cloned()
}

/// A group that ends and comes back fast gets a new place; its old controller (or refresh),
/// finishing late, changes nothing there and is told to stop.
#[test]
fn a_replaced_places_old_controller_changes_nothing() {
    let sh = shared();
    let key = Target::Socket("/nonexistent/g3d-gen.sock".into());
    let old = place_at(&sh, &key);
    assert!(sh.begin_attempt(&key, old).is_some());
    sh.lock().places.remove(&key);
    let new = place_at(&sh, &key);
    let err = Error::Start("the old connection ended".into());
    assert!(!sh.go_down(&key, old, &err, Some(1)));
    assert!(!sh.edit(&key, old, Edit::Remove("t1".into())));
    assert!(!sh.start_pending(&key, old));
    assert!(sh.begin_attempt(&key, old).is_none());
    assert!(sh.take_handoff(&key, old).is_err());
    // Both places are on their first connection: only the generation tells them apart.
    sh.lock().places.get_mut(&key).unwrap().refresh = Refresh::Running;
    let failed = Err(Error::Start("the old refresh failed".into()));
    assert!(sh
        .refreshed(
            &key,
            PlaceConn {
                generation: old,
                conn: 0,
            },
            failed,
            0,
        )
        .is_none());
    assert!(sh.lock().places[&key].refresh == Refresh::Running);
    assert_eq!(state(&sh, &key), Some(NsState::Connecting));
    assert!(sh.go_down(&key, new, &err, None));
    assert!(matches!(state(&sh, &key), Some(NsState::Down(_))));
}

#[test]
fn watch_and_start_requests_start_for_local_and_updates_existing_place() {
    let sh = Arc::new(shared());
    let local = Target::Socket("/nonexistent/g3d-watch-start.sock".into());
    let gen = place_at(&sh, &local);
    assert!(!sh.lock().places[&local].start_wanted);
    watch(&sh, &local, true, true);
    assert!(sh.lock().places[&local].pinned);
    assert!(sh.lock().places[&local].start_wanted);
    assert_eq!(
        sh.begin_attempt(&local, gen),
        Some(AttemptStart {
            attempt: 1,
            start_wanted: true,
            as_of: 0,
        })
    );
    // Consumed by begin_attempt.
    assert!(!sh.lock().places[&local].start_wanted);

    // Remote BusStream targets never ask to start a local daemon.
    // Seed the place directly (no controller thread) so begin_attempt cannot race the assert.
    let remote = Target::bus_stream("/nonexistent/stream.sock", "peer", "agents");
    let dir = TerminalDirectory::new(HubOptions::default(), Arc::new(|| {}));
    place_at(&dir.shared, &remote);
    dir.watch_and_start(&remote);
    assert!(!dir.shared.lock().places[&remote].start_wanted);
}
