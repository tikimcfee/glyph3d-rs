//! Public [`TerminalDirectory`] handle and request/discovery dispatch.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use termd_client::{Capture, Target};

use super::controller::watch;
use super::jobs::{run_job, Job, Outcome, SessionJob};
use super::shared::{Shared, State};
use super::types::{
    label, Acked, Captured, Done, PlaceConn, Refresh, RefreshTask, Snapshot, Ticket,
};
use crate::fs_watch::{SocketWatcher, WatchEvent};
use crate::hub::{HubOptions, SpawnOptions};

/// The one owner of an app's termd connections (see the module docs).
pub struct TerminalDirectory {
    pub(super) shared: Arc<Shared>,
}

impl TerminalDirectory {
    /// A directory whose hubs use `options`; `wake` is called after every snapshot change and
    /// every finished request (and, through the hubs, on terminal output).
    pub fn new(options: HubOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            shared: Arc::new(Shared {
                options,
                wake,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                snapshot_version: AtomicU64::new(0),
                has_done: AtomicBool::new(false),
                has_acked: AtomicBool::new(false),
                has_captured: AtomicBool::new(false),
            }),
        }
    }

    /// Starts following `target` (idempotent). Never starts a daemon.
    pub fn watch(&self, target: &Target) {
        watch(&self.shared, target, true, false);
    }

    /// Starts following `target` (idempotent) and asks its controller to start a local daemon
    /// once if it is not running yet. Remote (`BusStream`) targets are only watched.
    pub fn watch_and_start(&self, target: &Target) {
        let start = target.bus_stream_target().is_none();
        watch(&self.shared, target, true, start);
    }

    /// Lists every local group (idempotent): scans the termd socket directory now, then follows
    /// it, watching each group as its daemon's socket appears. A group found this way whose
    /// socket goes leaves the snapshot; one asked for by [`Self::watch`], [`Self::spawn`] or
    /// [`Self::attach`] stays, `Down`. Works
    /// when the socket directory does not exist yet. `dir` names the socket directory, as in
    /// `scan_local_namespaces` (`None`: the standard one).
    pub fn watch_local_groups(&self, dir: Option<&Path>) {
        let in_dir = dir.map(Path::to_path_buf);
        let dir = in_dir
            .clone()
            .unwrap_or_else(termd_client::paths::socket_dir);
        let (mut watcher, wake) = match SocketWatcher::any_in(&dir) {
            Ok(pair) => pair,
            Err(err) => {
                log::warn!("term-session: cannot watch {}: {err}", dir.display());
                return;
            }
        };
        {
            let mut st = self.shared.lock();
            if st.closed || st.groups_watch.is_some() {
                return;
            }
            st.groups_watch = Some(wake);
        }
        let weak = Arc::downgrade(&self.shared);
        let spawned = thread::Builder::new()
            .name("term-dir:groups".into())
            .spawn(move || loop {
                watcher.arm();
                let found: BTreeSet<Target> =
                    termd_client::paths::scan_local_namespaces(Some(&dir))
                        .into_iter()
                        .map(|ns| match &in_dir {
                            Some(d) => Target::namespace_in(d, ns),
                            None => Target::namespace(ns),
                        })
                        .collect();
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                for target in &found {
                    watch(&shared, target, false, false);
                }
                shared.discovered(&found, |k| {
                    matches!(k, Target::Namespace(_) | Target::NamespaceIn { .. })
                });
                drop(shared);
                if watcher.wait() == WatchEvent::Closed {
                    return;
                }
            });
        if let Err(err) = spawned {
            log::warn!("term-session: cannot start local group discovery: {err}");
            self.shared.lock().groups_watch = None;
        }
    }

    /// Sets the groups `host` serves through the bus at `socket` (its `termd_namespaces`;
    /// empty when its link is down): each is watched, an unpinned one it no longer serves
    /// leaves the snapshot, and a down one it serves again gets a fresh attempt.
    pub fn set_remote_groups(&self, socket: &Path, host: &str, groups: &[String]) {
        let found: BTreeSet<Target> = groups
            .iter()
            .map(|ns| Target::bus_stream(socket, host, ns))
            .collect();
        for target in &found {
            watch(&self.shared, target, false, false);
        }
        let host = host.to_ascii_lowercase();
        self.shared.discovered(&found, |k| {
            matches!(k, Target::BusStream { socket_path, host: h, .. }
                if socket_path == socket && *h == host)
        });
    }

    /// Undoes the pin of [`Self::watch`], [`Self::spawn`] and [`Self::attach`] on `target`, for
    /// when nothing holds a terminal there any more: it stays while discovery lists it, and
    /// leaves (now, or when discovery stops listing it) like a group only discovered.
    pub fn release(&self, target: &Target) {
        let mut st = self.shared.lock();
        if st.closed {
            return;
        }
        if let Some(place) = st.places.get_mut(target) {
            place.pinned = false;
        }
        self.shared.prune(st, |k| k == target);
    }

    /// Stops the whole group `target` through termd's own `stop`: every terminal in it ends,
    /// then the daemon. Off the caller's thread; termd's answer comes through
    /// [`Self::take_acked`] and the snapshot changes as the daemon goes. `Err` when the group
    /// is not live.
    pub fn stop(&self, target: &Target) -> Result<Ticket, String> {
        self.shared.live_hub(target)?;
        Ok(self.request(target, Job::Stop))
    }

    /// The latest snapshot's monotonic version (lock-free fast path for per-tick polling).
    #[must_use]
    pub fn snapshot_version(&self) -> u64 {
        self.shared.snapshot_version.load(Ordering::Acquire)
    }

    /// Whether any finished `done`, `acked`, or `captured` outcome is queued (lock-free fast path).
    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.shared.has_done.load(Ordering::Acquire)
            || self.shared.has_acked.load(Ordering::Acquire)
            || self.shared.has_captured.load(Ordering::Acquire)
    }

    /// The current view; readers never change it.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.shared.lock().snapshot)
    }

    /// Creates a terminal in `target` (watching it first). When a local namespace is down, its
    /// daemon is started first.
    pub fn spawn(&self, target: &Target, opts: SpawnOptions) -> Ticket {
        self.request(target, Job::Session(SessionJob::Spawn(Box::new(opts))))
    }

    /// Subscribes to terminal `id` in `target` as `attach`, or `watch` when another client owns
    /// it or it is read-only.
    pub fn attach(&self, target: &Target, id: &str) -> Ticket {
        self.attach_with_pace(target, id, None)
    }

    /// Subscribes to terminal `id` in `target` with an optional initial `pace_hz` override for
    /// `Mode::Cells` (`None` uses [`HubOptions::pace_hz`]).
    pub fn attach_with_pace(&self, target: &Target, id: &str, pace_hz: Option<u16>) -> Ticket {
        self.request(
            target,
            Job::Session(SessionJob::Attach {
                id: id.to_owned(),
                pace_hz,
            }),
        )
    }

    /// Captures a terminal's screen (and history) as text, off the caller's thread; the reply
    /// comes through [`Self::take_captured`]. Fails at once when `target` is not live: a capture
    /// never asks for a connection attempt.
    pub fn capture(&self, target: &Target, req: Capture) -> Ticket {
        self.request(target, Job::Capture(Box::new(req)))
    }

    /// Kills terminal `id`, off the caller's thread; termd's answer comes through
    /// [`Self::take_acked`], and the list changes when termd reports the terminal closed.
    /// `Err` when the group is not live.
    pub fn kill(&self, target: &Target, id: &str) -> Result<Ticket, String> {
        self.shared
            .live_hub(target)
            .map_err(|err| format!("{err}; cannot kill {id:?}"))?;
        Ok(self.request(target, Job::Kill(id.to_owned())))
    }

    /// (1.13) Sets or clears (`""`) terminal `id`'s shared label off the caller's thread;
    /// termd's answer comes through [`Self::take_acked`], and the snapshot updates live from the
    /// `labeled` follow event. `Err` when the group is not live.
    pub fn set_label(&self, target: &Target, id: &str, label_text: &str) -> Result<Ticket, String> {
        let key = target.clone();
        let clean = termd_client::sanitize_label(label_text);
        let (ticket, place_conn) = {
            let mut st = self.shared.lock();
            if st.closed {
                return Err(format!(
                    "{} is not live; cannot label {id:?}",
                    label(target)
                ));
            }
            let Some(place) = st.places.get(target).filter(|p| p.hub.is_some()) else {
                return Err(format!(
                    "{} is not live; cannot label {id:?}",
                    label(target)
                ));
            };
            let place_conn = PlaceConn {
                generation: place.generation,
                conn: place.conn,
            };
            st.next_ticket += 1;
            let ticket = Ticket(st.next_ticket);
            if let Some(place) = st.places.get_mut(target) {
                place.list.queue_local_label(ticket, id, &clean);
            }
            (ticket, place_conn)
        };
        let job = Job::SetLabel {
            id: id.to_owned(),
            label: label_text.to_owned(),
            place_conn,
            ticket,
        };
        self.spawn_job(ticket, key, job);
        Ok(ticket)
    }

    /// Suspends (or resumes) output on every connection, now and on those made later.
    pub fn suspend_all(&self, suspended: bool) {
        let mut st = self.shared.lock();
        st.suspended = suspended;
        for hub in st.places.values().filter_map(|p| p.hub.as_ref()) {
            hub.send_suspend_all(suspended);
        }
    }

    /// Asks every live namespace for a fresh list, off the caller's thread, and every down one
    /// for one fresh connection attempt. The fresh list replaces the current one in order with
    /// the namespace's other events; a refresh that fails leaves the list as it is.
    pub fn refresh(&self) {
        let runs: Vec<RefreshTask> = {
            let mut st = self.shared.lock();
            st.places
                .iter_mut()
                .filter_map(|(key, place)| {
                    let Some(hub) = place.hub.as_ref() else {
                        // Down: one fresh attempt instead.
                        if let Some(nudge) = &place.nudge {
                            nudge.trigger();
                        }
                        return None;
                    };
                    match place.refresh {
                        Refresh::Idle => {
                            place.refresh = Refresh::Running;
                            Some(RefreshTask {
                                key: key.clone(),
                                hub: hub.clone(),
                                place_conn: PlaceConn {
                                    generation: place.generation,
                                    conn: place.conn,
                                },
                                as_of: place.list.seq(),
                            })
                        }
                        Refresh::Running | Refresh::Again => {
                            place.refresh = Refresh::Again;
                            None
                        }
                    }
                })
                .collect()
        };
        for task in runs {
            let shared = Arc::clone(&self.shared);
            let fallback_key = task.key.clone();
            let fallback_gen = task.place_conn.generation;
            let spawned = thread::Builder::new()
                .name("term-dir-refresh".into())
                .spawn(move || task.run(&shared));
            if spawned.is_err() {
                if let Some(place) = self.shared.lock().place(&fallback_key, fallback_gen) {
                    place.refresh = Refresh::Idle;
                }
                self.shared.changed.notify_all();
            }
        }
    }

    /// Drains finished spawns and attaches.
    pub fn take_done(&self) -> Vec<Done> {
        if !self.shared.has_done.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.done);
        self.shared.has_done.store(false, Ordering::Release);
        out
    }

    /// Drains finished kills and stops.
    pub fn take_acked(&self) -> Vec<Acked> {
        if !self.shared.has_acked.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.acked);
        self.shared.has_acked.store(false, Ordering::Release);
        out
    }

    /// Drains finished captures.
    pub fn take_captured(&self) -> Vec<Captured> {
        if !self.shared.has_captured.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut st = self.shared.lock();
        let out = std::mem::take(&mut st.captured);
        self.shared.has_captured.store(false, Ordering::Release);
        out
    }

    fn request(&self, target: &Target, job: Job) -> Ticket {
        let key = target.clone();
        // Whoever holds a terminal there is told when its group goes, and gets it back. A
        // capture, kill or stop only uses a live connection: it watches nothing.
        if matches!(job, Job::Session(_)) {
            self.watch(&key);
        }
        let ticket = {
            let mut st = self.shared.lock();
            st.next_ticket += 1;
            Ticket(st.next_ticket)
        };
        self.spawn_job(ticket, key, job);
        ticket
    }

    fn spawn_job(&self, ticket: Ticket, key: Target, job: Job) {
        let set_label_meta = match &job {
            Job::SetLabel { place_conn, .. } => Some(*place_conn),
            _ => None,
        };
        let failed: fn(String) -> Outcome = match job {
            Job::Capture(_) => |e| Outcome::Capture(Err(e)),
            Job::Session(_) => |e| Outcome::Session(Err(e)),
            Job::Kill(_) | Job::SetLabel { .. } | Job::Stop => |e| Outcome::Ack(Err(e)),
        };
        let shared = Arc::clone(&self.shared);
        let job_key = key.clone();
        let spawned = thread::Builder::new()
            .name("term-dir-job".into())
            .spawn(move || {
                let outcome = run_job(&shared, &job_key, job);
                shared.finish(ticket, job_key, outcome);
            });
        if let Err(err) = spawned {
            if let Some(place_conn) = set_label_meta {
                self.shared.complete_set_label(
                    &key,
                    place_conn.generation,
                    place_conn.conn,
                    ticket,
                    Err(()),
                );
            }
            let outcome = failed(format!("cannot start a job thread: {err}"));
            self.shared.finish(ticket, key, outcome);
        }
    }
}

impl Drop for TerminalDirectory {
    fn drop(&mut self) {
        let (hubs, nudges, links) = {
            let mut st = self.shared.lock();
            st.closed = true;
            let mut hubs = Vec::new();
            let mut nudges = Vec::new();
            for place in st.places.values_mut() {
                hubs.extend(place.hub.take());
                nudges.extend(place.nudge.take());
            }
            nudges.extend(st.groups_watch.take());
            (hubs, nudges, std::mem::take(&mut st.links))
        };
        self.shared.changed.notify_all();
        for hub in &hubs {
            hub.shutdown();
        }
        // Without a wake handle each controller's watcher reports `Closed`.
        drop(nudges);
        drop(links);
    }
}
