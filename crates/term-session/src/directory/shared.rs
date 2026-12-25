//! Shared synchronized state, snapshot publishing, and lifecycle transitions for
//! [`super::TerminalDirectory`].

use local_sock::sync::Locked;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use termd_client::{Error, Target, TermInfo, TerminalsFollow};

use super::jobs::Outcome;
use super::namespace_list::{Edit, NamespaceList};
use super::types::{
    label, Acked, AttemptStart, Captured, Done, NsState, PlaceConn, Refresh, RefreshHandoff,
    Snapshot, Ticket,
};
use crate::bus_links::BusLinkWatcher;
use crate::fs_watch::WatchWake;
use crate::hub::{HubOptions, SessionHub};

pub(super) struct Shared {
    pub(super) options: HubOptions,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    pub(super) state: Mutex<State>,
    pub(super) changed: Condvar,
    pub(super) snapshot_version: AtomicU64,
    pub(super) has_done: AtomicBool,
    pub(super) has_acked: AtomicBool,
    pub(super) has_captured: AtomicBool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) closed: bool,
    pub(super) suspended: bool,
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) places: BTreeMap<Target, Place>,
    pub(super) links: BTreeMap<PathBuf, BusLinkWatcher>,
    pub(super) done: Vec<Done>,
    pub(super) captured: Vec<Captured>,
    pub(super) acked: Vec<Acked>,
    pub(super) next_ticket: u64,
    /// The last [`Place::generation`] handed out.
    pub(super) next_generation: u64,
    /// Ends the local group discovery thread when dropped.
    pub(super) groups_watch: Option<WatchWake>,
}

/// The directory's side of one namespace. `hub` is `Some` exactly while the namespace is `Live`.
#[derive(Default)]
pub(super) struct Place {
    /// Which `watch` made this place; its controller passes it back, so a controller of an
    /// earlier place under the same key (a group that ended and came back) changes nothing.
    pub(super) generation: u64,
    pub(super) hub: Option<SessionHub>,
    /// Counts connections, so a refresh finishing late cannot touch a newer one.
    pub(super) conn: u64,
    /// Pure sans-IO namespace list and label state mirrored into [`Snapshot::namespaces`].
    pub(super) list: NamespaceList,
    pub(super) refresh: Refresh,
    /// A refresh's new follow and its pre-RPC sequence watermark, for the controller to take
    /// over when the old feed ends.
    pub(super) handoff: Option<RefreshHandoff>,
    /// Wakes the namespace's controller (`None`: it has none, its target cannot be watched).
    pub(super) nudge: Option<WatchWake>,
    pub(super) start_wanted: bool,
    /// Connection attempts are numbered as they begin; `attempt_done` is the number of the
    /// last one that finished (went live or down). A start still waiting for its daemon to bind
    /// has not finished.
    pub(super) attempts_begun: u64,
    pub(super) attempt_done: u64,
    /// Asked for by name (`TerminalDirectory::watch`), so it stays when its daemon ends,
    /// until `TerminalDirectory::release`. A group only found by discovery leaves with it.
    pub(super) pinned: bool,
    /// Discovery lists it now (its socket is in the local scan, or its host serves it).
    pub(super) found: bool,
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.locked()
    }

    /// Records `next` for `key` under the lock; returns whether the snapshot changed.
    pub(super) fn publish(&self, st: &mut State, key: &Target, next: NsState) -> bool {
        if st.snapshot.namespaces.get(key) == Some(&next) {
            return false;
        }
        let snap = Arc::make_mut(&mut st.snapshot);
        snap.version += 1;
        snap.namespaces.insert(key.clone(), next);
        self.snapshot_version.store(snap.version, Ordering::Release);
        true
    }

    /// Discovery lists `found` among the groups `scope` covers. Each unpinned group it no
    /// longer lists leaves the snapshot and its controller ends. A down group it lists again
    /// gets one fresh attempt: a remote group's socket is the bus's, which does not change when
    /// the group comes back.
    pub(super) fn discovered(&self, found: &BTreeSet<Target>, scope: impl Fn(&Target) -> bool) {
        let mut st = self.lock();
        if st.closed {
            return;
        }
        let State {
            places, snapshot, ..
        } = &mut *st;
        for (k, place) in places.iter_mut().filter(|(k, _)| scope(k)) {
            let listed = found.contains(k);
            let down = matches!(snapshot.namespaces.get(k), Some(NsState::Down(_)));
            if listed && !place.found && down {
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
            place.found = listed;
        }
        self.prune(st, scope);
    }

    /// Drops each group `scope` covers that is neither pinned nor listed by discovery: its
    /// controller ends and it leaves the snapshot.
    pub(super) fn prune(&self, mut st: MutexGuard<'_, State>, scope: impl Fn(&Target) -> bool) {
        let gone: Vec<Target> = st
            .places
            .iter()
            .filter(|(k, p)| scope(k) && !p.pinned && !p.found)
            .map(|(k, _)| k.clone())
            .collect();
        let mut hubs = Vec::new();
        for k in &gone {
            if let Some(mut place) = st.places.remove(k) {
                hubs.extend(place.hub.take());
            }
            let snap = Arc::make_mut(&mut st.snapshot);
            snap.namespaces.remove(k);
            snap.version += 1;
            self.snapshot_version.store(snap.version, Ordering::Release);
        }
        drop(st);
        for hub in &hubs {
            hub.shutdown();
        }
        self.after_change(!gone.is_empty());
    }

    pub(super) fn after_change(&self, changed: bool) {
        self.changed.notify_all();
        if changed {
            (self.wake)();
        }
    }

    /// Numbers the attempt about to begin and takes the start request for it; `None` once
    /// closed.
    pub(super) fn begin_attempt(&self, key: &Target, generation: u64) -> Option<AttemptStart> {
        let mut st = self.lock();
        let place = st.place(key, generation)?;
        place.attempts_begun += 1;
        Some(AttemptStart {
            attempt: place.attempts_begun,
            start_wanted: std::mem::take(&mut place.start_wanted),
            as_of: place.list.seq(),
        })
    }

    /// The namespace is live on `hub`; `None` once closed or replaced (the caller drops `hub`).
    pub(super) fn go_live(
        &self,
        key: &Target,
        generation: u64,
        hub: &SessionHub,
        terms: Vec<TermInfo>,
        attempt: u64,
        as_of: u64,
    ) -> Option<u64> {
        let (conn, changed) = {
            let mut st = self.lock();
            let suspended = st.suspended;
            let place = st.place(key, generation)?;
            if suspended {
                hub.send_suspend_all(true);
            }
            place.hub = Some(hub.clone());
            place.conn += 1;
            let conn = place.conn;
            place.attempt_done = attempt;
            place.list.go_live(conn, terms, as_of);
            let next = place.list.state().clone();
            (conn, self.publish(&mut st, key, next))
        };
        self.after_change(changed);
        Some(conn)
    }

    /// The namespace is down. A "not running" failure keeps an earlier `Down` reason, which says
    /// more. `false` once closed or replaced.
    pub(super) fn go_down(
        &self,
        key: &Target,
        generation: u64,
        err: &Error,
        attempt: Option<u64>,
    ) -> bool {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation) else {
                return false;
            };
            place.hub = None;
            if let Some(attempt) = attempt {
                place.attempt_done = attempt;
            }
            if place.list.go_down(err.to_string(), err.is_not_running()) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
        true
    }

    /// Applies one follow event to a namespace; `false` once closed or replaced.
    pub(super) fn edit(&self, key: &Target, generation: u64, edit: Edit) -> bool {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation) else {
                return false;
            };
            if place.list.apply_edit(edit) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
        true
    }

    /// Records the completion of a local `set_label` RPC against connection `conn`.
    pub(super) fn complete_set_label(
        &self,
        key: &Target,
        generation: u64,
        conn: u64,
        ticket: Ticket,
        result: Result<(String, String), ()>,
    ) {
        let changed = {
            let mut st = self.lock();
            let Some(place) = st.place(key, generation).filter(|p| p.conn == conn) else {
                return;
            };
            if place.list.complete_local_label(ticket, result) {
                let next = place.list.state().clone();
                self.publish(&mut st, key, next)
            } else {
                false
            }
        };
        self.after_change(changed);
    }

    pub(super) fn list_seq(&self, key: &Target, place_conn: PlaceConn) -> Option<u64> {
        let mut st = self.lock();
        st.place(key, place_conn.generation)
            .filter(|p| p.conn == place_conn.conn)
            .map(|p| p.list.seq())
    }

    /// A started daemon has not bound yet: keep the start request for the next attempt.
    pub(super) fn start_pending(&self, key: &Target, generation: u64) -> bool {
        let mut st = self.lock();
        let Some(place) = st.place(key, generation) else {
            return false;
        };
        place.start_wanted = true;
        true
    }

    /// When a feed ends, a refresh may be replacing it: waits for that refresh and returns its
    /// follow and pre-RPC sequence watermark (`Ok(None)`: no refresh, the feed really ended;
    /// `Err`: the directory closed or the place was replaced).
    pub(super) fn take_handoff(
        &self,
        key: &Target,
        generation: u64,
    ) -> Result<Option<RefreshHandoff>, ()> {
        let mut st = self.lock();
        loop {
            let Some(place) = st.place(key, generation) else {
                return Err(());
            };
            if let Some(handoff) = place.handoff.take() {
                return Ok(Some(handoff));
            }
            if place.refresh == Refresh::Idle {
                return Ok(None);
            }
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Waits until `key` is live and returns its hub. A request on a down namespace asks its
    /// controller for one fresh attempt (a spawn into a local one also starts its daemon) and
    /// waits for it; concurrent requests share an attempt.
    pub(super) fn wait_for_hub(&self, key: &Target, start: bool) -> Result<SessionHub, String> {
        let mut st = self.lock();
        let mut asked: Option<u64> = None;
        loop {
            if st.closed {
                return Err("the terminal directory closed".into());
            }
            let down = match st.snapshot.namespaces.get(key) {
                Some(NsState::Down(reason)) => Some(reason.clone()),
                _ => None,
            };
            let Some(place) = st.places.get_mut(key) else {
                return Err(format!("{} is not watched", label(key)));
            };
            if let Some(hub) = &place.hub {
                return Ok(hub.clone());
            }
            if let Some(reason) = down {
                match (asked, &place.nudge) {
                    (None, Some(nudge)) => {
                        // Every attempt numbered after this one begins after this request.
                        asked = Some(place.attempts_begun);
                        place.start_wanted |= start;
                        nudge.trigger();
                    }
                    (Some(begun), _) if place.attempt_done > begun => return Err(reason),
                    (None, None) => return Err(reason),
                    (Some(_), _) => {}
                }
            }
            st = self
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The live hub of `key`, without waiting or asking for a connection.
    pub(super) fn live_hub(&self, key: &Target) -> Result<SessionHub, String> {
        let st = self.lock();
        let hub = st.places.get(key).and_then(|p| p.hub.clone());
        hub.ok_or_else(|| format!("{} is not live", label(key)))
    }

    /// The live hub of `key` together with its `(generation, conn)`.
    pub(super) fn live_hub_with_meta(
        &self,
        key: &Target,
    ) -> Result<(SessionHub, PlaceConn), String> {
        let st = self.lock();
        st.places
            .get(key)
            .and_then(|p| {
                p.hub.clone().map(|h| {
                    (
                        h,
                        PlaceConn {
                            generation: p.generation,
                            conn: p.conn,
                        },
                    )
                })
            })
            .ok_or_else(|| format!("{} is not live", label(key)))
    }

    /// Hands a job's outcome to the app; once closed it is dropped here, after the lock.
    pub(super) fn finish(&self, ticket: Ticket, target: Target, outcome: Outcome) {
        let refused = {
            let mut st = self.lock();
            if st.closed {
                Some(outcome)
            } else {
                match outcome {
                    Outcome::Session(result) => {
                        st.done.push(Done {
                            ticket,
                            target,
                            result,
                        });
                        self.has_done.store(true, Ordering::Release);
                    }
                    Outcome::Capture(result) => {
                        st.captured.push(Captured {
                            ticket,
                            target,
                            result,
                        });
                        self.has_captured.store(true, Ordering::Release);
                    }
                    Outcome::Ack(result) => {
                        st.acked.push(Acked {
                            ticket,
                            target,
                            result,
                        });
                        self.has_acked.store(true, Ordering::Release);
                    }
                }
                None
            }
        };
        if refused.is_none() {
            (self.wake)();
        }
    }

    /// Hands a refresh's follow to the place `place_conn.generation` made, if it is still on
    /// connection `place_conn.conn`; returns the next pre-RPC sequence watermark when another
    /// pass (`Again`) should run. A place replaced since is not touched.
    pub(super) fn refreshed(
        &self,
        key: &Target,
        place_conn: PlaceConn,
        fresh: Result<TerminalsFollow, Error>,
        as_of: u64,
    ) -> Option<u64> {
        let mut stale = None;
        let next_as_of = {
            let mut st = self.lock();
            let place = st.place(key, place_conn.generation)?;
            let current = place.conn == place_conn.conn && place.hub.is_some();
            match fresh {
                Ok(follow) if current => {
                    place.handoff = Some(RefreshHandoff { follow, as_of });
                }
                Ok(follow) => stale = Some(follow),
                Err(err) => log::info!("term-session: refreshing {} failed: {err}", label(key)),
            }
            let again = current && place.refresh == Refresh::Again;
            place.refresh = if again {
                Refresh::Running
            } else {
                Refresh::Idle
            };
            again.then(|| place.list.seq())
        };
        self.changed.notify_all();
        drop(stale);
        next_as_of
    }

    /// Nudges the down remote namespaces behind `socket` whose host (or every host, for `None`)
    /// just came up.
    pub(super) fn link_up(&self, socket: &Path, host: Option<&str>) {
        let st = self.lock();
        for (target, place) in &st.places {
            let Target::BusStream {
                socket_path,
                host: h,
                ..
            } = target
            else {
                continue;
            };
            let host_matches = host.is_none_or(|up| up.eq_ignore_ascii_case(h));
            if socket_path == socket && host_matches && place.hub.is_none() {
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
        }
    }
}

impl State {
    /// The place `generation` made under `key`, unless closed or replaced since.
    pub(super) fn place(&mut self, key: &Target, generation: u64) -> Option<&mut Place> {
        if self.closed {
            return None;
        }
        self.places
            .get_mut(key)
            .filter(|p| p.generation == generation)
    }
}
