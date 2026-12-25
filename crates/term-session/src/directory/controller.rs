//! Per-namespace watch registration, controller reconnect/follow loop, and refresh execution.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::thread;

use termd_client::{
    namespace_left, Error, Target, Termd, TerminalsFollow, TerminalsFollowEvent, WelcomeExt,
};

use super::namespace_list::{Edit, NamespaceList};
use super::shared::{Place, Shared};
use super::types::{label, Failure, NsState, PlaceConn, RefreshTask};
use crate::bus_links::{path_signature, BusLinkEvent, BusLinkWatcher};
use crate::fs_watch::{SocketWatcher, WatchEvent};
use crate::hub::{DaemonState, SessionHub};

/// Watches `key` unless it already is; `pin` marks it asked for by name ([`Place::pinned`]),
/// and `start` asks its controller to start a local daemon if it is not running yet, all
/// under the same lock so discovery cannot drop it in between.
pub(super) fn watch(shared: &Arc<Shared>, key: &Target, pin: bool, start: bool) {
    let changed = {
        let mut st = shared.lock();
        if st.closed {
            return;
        }
        if let Some(place) = st.places.get_mut(key) {
            place.pinned |= pin;
            if start && place.hub.is_none() && !place.start_wanted {
                place.start_wanted = true;
                if let Some(nudge) = &place.nudge {
                    nudge.trigger();
                }
            }
            return;
        }
        st.next_generation += 1;
        let generation = st.next_generation;
        let mut place = Place {
            generation,
            pinned: pin,
            start_wanted: start,
            ..Place::default()
        };
        let state = match key.resolve_socket() {
            Err(err) => NsState::Down(err),
            Ok(socket) => match SocketWatcher::new(socket.clone(), None) {
                Err(err) => NsState::Down(format!("cannot watch {}: {err}", socket.display())),
                Ok((watcher, nudge)) => {
                    let ctl_shared = Arc::clone(shared);
                    let ctl_key = key.clone();
                    let ctl_socket = socket.clone();
                    let spawned = thread::Builder::new()
                        .name(format!("term-dir:{}", label(key)))
                        .spawn(move || {
                            NamespaceController {
                                shared: &ctl_shared,
                                key: &ctl_key,
                                generation,
                            }
                            .run(&ctl_socket, watcher);
                        });
                    match spawned {
                        Ok(_) => {
                            place.nudge = Some(nudge);
                            NsState::Connecting
                        }
                        Err(err) => NsState::Down(format!("cannot start a controller: {err}")),
                    }
                }
            },
        };
        place.list = NamespaceList::new(state.clone());
        st.places.insert(key.clone(), place);
        if let Target::BusStream { socket_path, .. } = key {
            if !st.links.contains_key(socket_path) {
                let weak = Arc::downgrade(shared);
                let socket = socket_path.clone();
                match BusLinkWatcher::start(socket_path.clone(), link_handler(weak, socket)) {
                    Ok(links) => {
                        st.links.insert(socket_path.clone(), links);
                    }
                    Err(err) => log::warn!(
                        "term-session: cannot watch bus links on {}: {err}",
                        socket_path.display()
                    ),
                }
            }
        }
        shared.publish(&mut st, key, state)
    };
    shared.after_change(changed);
}

fn link_handler(weak: Weak<Shared>, socket: PathBuf) -> Arc<dyn Fn(BusLinkEvent) + Send + Sync> {
    Arc::new(move |ev| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        match ev {
            BusLinkEvent::HostLink { host, up: true, .. } => shared.link_up(&socket, Some(&host)),
            BusLinkEvent::Bus { up: true } => shared.link_up(&socket, None),
            BusLinkEvent::HostLink { .. } | BusLinkEvent::Bus { .. } => {}
        }
    })
}

/// Controller loop identity for one watched namespace generation.
struct NamespaceController<'a> {
    shared: &'a Arc<Shared>,
    key: &'a Target,
    generation: u64,
}

impl NamespaceController<'_> {
    /// One namespace's controller: connect (starting the daemon when asked), follow until the
    /// connection ends, then sleep until the socket changes or a nudge arrives.
    fn run(&self, socket: &Path, mut watcher: SocketWatcher) {
        loop {
            // Armed before connecting, so a daemon binding during the attempt stays queued.
            watcher.arm();
            let sig = path_signature(socket);
            let Some(attempt) = self.shared.begin_attempt(self.key, self.generation) else {
                return;
            };
            match self.connect(attempt.start_wanted) {
                Ok((hub, mut follow)) => {
                    let Some(conn) = self.shared.go_live(
                        self.key,
                        self.generation,
                        &hub,
                        follow.take_initial(),
                        attempt.attempt,
                        attempt.as_of,
                    ) else {
                        hub.shutdown();
                        return;
                    };
                    let Some(err) = self.follow_until_down(conn, &hub, follow) else {
                        return;
                    };
                    // Another instance answered the reconnect: it is up now, and a remote group's
                    // socket (the bus's) will not change to say so.
                    let reset = replaced(&hub, &err);
                    if !self.shared.go_down(self.key, self.generation, &err, None) {
                        return;
                    }
                    if reset {
                        continue;
                    }
                }
                Err(Failure::Error(err)) => {
                    if !self
                        .shared
                        .go_down(self.key, self.generation, &err, Some(attempt.attempt))
                    {
                        return;
                    }
                }
                Err(Failure::StartPending) => {
                    if !self.shared.start_pending(self.key, self.generation) {
                        return;
                    }
                }
            }
            // `sig` is from before the attempt, so a socket replaced while we were live or
            // connecting wakes us at once; a stale or refusing socket waits for its next change.
            loop {
                match watcher.wait() {
                    WatchEvent::Closed => return,
                    WatchEvent::Woken => break,
                    WatchEvent::Changed if path_signature(socket) != sig => break,
                    WatchEvent::Changed => watcher.arm(),
                }
            }
        }
    }

    fn connect(&self, start: bool) -> Result<(SessionHub, TerminalsFollow), Failure> {
        let dial = || {
            SessionHub::connect_with(
                self.key,
                self.shared.options.clone(),
                Arc::clone(&self.shared.wake),
            )
        };
        let hub = match dial() {
            Err(err) if start && err.is_not_running() => {
                let (bin, out) = Termd::start_daemon(self.key, &self.shared.options.connect)
                    .map_err(Failure::Error)?;
                match dial() {
                    Ok(hub) => hub,
                    Err(err) if out.status.success() && err.is_not_running() => {
                        return Err(Failure::StartPending)
                    }
                    Err(err) => {
                        return Err(Failure::Error(Error::Start(format!(
                            "{} --daemon exited {}{}; then: {err}",
                            bin.display(),
                            out.status,
                            String::from_utf8_lossy(&out.stderr)
                                .lines()
                                .find(|l| !l.trim().is_empty())
                                .map(|l| format!(" ({})", l.trim()))
                                .unwrap_or_default(),
                        ))))
                    }
                }
            }
            other => other.map_err(Failure::Error)?,
        };
        let welcome = hub.welcome();
        if !welcome.has_feature("terminals_follow") {
            hub.shutdown();
            return Err(Failure::Error(Error::Start(format!(
                "g3d-termd {}.{} at {} does not offer terminals_follow",
                welcome.proto[0],
                welcome.proto[1],
                label(self.key)
            ))));
        }
        match hub.client().terminals_follow() {
            Ok(follow) => Ok((hub, follow)),
            Err(err) => {
                hub.shutdown();
                Err(Failure::Error(err))
            }
        }
    }

    /// Mirrors the follow feed into the snapshot until the connection ends; returns why, or `None`
    /// once the directory closed.
    fn follow_until_down(
        &self,
        conn: u64,
        hub: &SessionHub,
        mut follow: TerminalsFollow,
    ) -> Option<Error> {
        let place_conn = PlaceConn {
            generation: self.generation,
            conn,
        };
        let mut leaving: Option<String> = None;
        loop {
            let edit = match follow.recv() {
                Ok(TerminalsFollowEvent::Snapshot(list)) => Edit::Replace { list, as_of: None },
                Ok(TerminalsFollowEvent::Created(info)) => Edit::Upsert(*info),
                Ok(TerminalsFollowEvent::Labeled { id, handle, label }) => {
                    Edit::Relabel { id, handle, label }
                }
                Ok(TerminalsFollowEvent::Closed { id, .. }) => Edit::Remove(id),
                Ok(TerminalsFollowEvent::Exited { .. }) => continue,
                Ok(TerminalsFollowEvent::NamespaceExiting { exit_reason }) => {
                    leaving = Some(namespace_left(exit_reason.as_deref()));
                    continue;
                }
                Ok(TerminalsFollowEvent::Lagged) => {
                    let as_of = self.shared.list_seq(self.key, place_conn);
                    match refollow(hub, &mut follow, as_of) {
                        Ok(edit) => edit,
                        Err(err) => return Some(err),
                    }
                }
                Err(_) => {
                    // A refresh's reply replaced this feed: everything before it has been applied,
                    // its list comes next, and its feed carries what follows.
                    match self.shared.take_handoff(self.key, self.generation) {
                        Err(()) => return None,
                        Ok(Some(handoff)) => {
                            follow = handoff.follow;
                            Edit::Replace {
                                list: follow.take_initial(),
                                as_of: Some(handoff.as_of),
                            }
                        }
                        Ok(None) => {
                            let as_of = self.shared.list_seq(self.key, place_conn);
                            match ended(hub, leaving.take(), &mut follow, as_of) {
                                Ok(edit) => edit,
                                Err(err) => return Some(err),
                            }
                        }
                    }
                }
            };
            if !self.shared.edit(self.key, self.generation, edit) {
                return None;
            }
        }
    }
}

impl RefreshTask {
    /// One refresh run for `self.key` on connection `self.place_conn`, repeated once per `Again`.
    pub(super) fn run(mut self, shared: &Shared) {
        while let Some(next_as_of) = shared.refreshed(
            &self.key,
            self.place_conn,
            self.hub.client().terminals_follow(),
            self.as_of,
        ) {
            self.as_of = next_as_of;
        }
    }
}

/// Whether the connection ended because a different daemon instance answered its reconnect.
/// The feed can end on that before the hub's state says so, with the reason in `err`.
fn replaced(hub: &SessionHub, err: &Error) -> bool {
    let reset = Some(termd_client::code::NAMESPACE_RESET);
    matches!(err, Error::Disconnected { code, .. } if code.as_deref() == reset)
        || matches!(hub.daemon_state(), DaemonState::Gone { code, .. } if code.as_deref() == reset)
}

/// The feed ended with no refresh behind it: the namespace left, the connection is gone, or the
/// connection lives on without its feed (a reconnect that could not resume following), in which
/// case it follows again.
fn ended(
    hub: &SessionHub,
    leaving: Option<String>,
    follow: &mut TerminalsFollow,
    as_of: Option<u64>,
) -> Result<Edit, Error> {
    if let Some(why) = leaving {
        return Err(Error::Start(why));
    }
    match hub.daemon_state() {
        DaemonState::Gone { message, .. } => Err(Error::Start(message)),
        DaemonState::Connected { .. } | DaemonState::Reconnecting { .. } => {
            refollow(hub, follow, as_of)
        }
    }
}

fn refollow(
    hub: &SessionHub,
    follow: &mut TerminalsFollow,
    as_of: Option<u64>,
) -> Result<Edit, Error> {
    *follow = hub.client().terminals_follow()?;
    Ok(Edit::Replace {
        list: follow.take_initial(),
        as_of,
    })
}
