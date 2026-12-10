//! Shared test helpers: a fake bus with a `WallAgents` and a `Wall` on it, event-driven waits
//! (on the wall's own wake callback, never a sleep), and test views.

use std::sync::Condvar;
use std::time::Instant;

use agent_manager_core::{AgentRow, HostView, Slice};

use super::*;
use crate::fake_bus::{FakeBus, CEILING};

/// Counts the wall's wake-ups and lets a test wait for the next one.
#[derive(Default)]
pub(super) struct Wakes {
    /// The wall's wake-ups.
    count: Mutex<u64>,
    /// The wall's wake-ups plus the fake bus's changes: what `pump_until` waits on.
    any: Mutex<u64>,
    cvar: Condvar,
}

impl Wakes {
    pub(super) fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let me = Arc::clone(self);
        Arc::new(move || {
            *me.count.lock().unwrap() += 1;
            *me.any.lock().unwrap() += 1;
            me.cvar.notify_all();
        })
    }

    /// Counts a fake bus change (not a wall wake-up).
    pub(super) fn bus_callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let me = Arc::clone(self);
        Arc::new(move || {
            *me.any.lock().unwrap() += 1;
            me.cvar.notify_all();
        })
    }

    fn any(&self) -> u64 {
        *self.any.lock().unwrap()
    }

    pub(super) fn count(&self) -> u64 {
        *self.count.lock().unwrap()
    }

    /// Waits for a wall wake or bus change after `seen` (an `any` count), or until `deadline`.
    fn wait_past(&self, seen: u64, deadline: Instant) -> u64 {
        let mut c = self.any.lock().unwrap();
        while *c <= seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            c = self.cvar.wait_timeout(c, left).unwrap().0;
        }
        *c
    }
}

/// A fake bus, the wall's agent feed on it, and a wall to pump into.
pub(super) struct Rig {
    pub(super) bus: FakeBus,
    pub(super) agents: WallAgents,
    pub(super) wall: Wall,
    pub(super) wakes: Arc<Wakes>,
}

impl Rig {
    /// A rig whose bus is host `local` serving `view`, with `filter`.
    pub(super) fn new(local: &str, view: View, filter: HostFilter) -> Self {
        Self::with_bus(local, view, filter, |_| {})
    }

    /// [`Self::new`], with `setup` run on the bus before the wall dials it.
    pub(super) fn with_bus(
        local: &str,
        view: View,
        filter: HostFilter,
        setup: impl FnOnce(&FakeBus),
    ) -> Self {
        let bus = FakeBus::start(local);
        bus.set_view(view);
        setup(&bus);
        let wakes = Arc::new(Wakes::default());
        bus.observe(wakes.bus_callback());
        let agents = WallAgents::with_options(
            WallAgentsOptions {
                control_socket: Some(bus.control_path()),
                host_filter: filter,
                ..WallAgentsOptions::default()
            },
            wakes.callback(),
        );
        let mut wall = Wall::in_memory(RulesOptions::default());
        // These tests hold the feed's on/off rules for the old layout; the new one (on by
        // default) keeps the feed on for its activity bar, which `shell_keeps_the_feed_on`
        // holds.
        wall.run("wall.config uiShell false");
        assert!(!wall.config().ui_shell);
        Self {
            bus,
            agents,
            wall,
            wakes,
        }
    }

    pub(super) fn pump(&mut self) -> bool {
        let now = self.wall.now_ms();
        self.agents.pump(&mut self.wall, now)
    }

    /// Pumps, then waits for wake-ups and pumps again, until `pred` holds; panics after the
    /// ceiling with `what`.
    pub(super) fn pump_until(&mut self, what: &str, mut pred: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + CEILING;
        loop {
            let seen = self.wakes.any();
            self.pump();
            if pred(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.wakes.wait_past(seen, deadline);
        }
    }

    /// Bus notes the worker has handled so far.
    pub(super) fn handled_notes(&self) -> u64 {
        self.agents.feed_state.lock().unwrap().handled_notes
    }

    /// Spins (yielding, never sleeping) until the worker has handled `n` notes: the way to see
    /// that events which wake nobody were consumed.
    pub(super) fn wait_notes(&self, n: u64) {
        let deadline = Instant::now() + CEILING;
        while self.handled_notes() < n {
            assert!(
                Instant::now() < deadline,
                "worker handled {} notes, never {n}",
                self.handled_notes()
            );
            std::thread::yield_now();
        }
    }

    /// Spins (yielding, never sleeping) until `pred` holds for the published feed state: for
    /// worker states that wake nobody (reads settling).
    pub(super) fn wait_feed(&self, what: &str, pred: impl Fn(&FeedState) -> bool) {
        let deadline = Instant::now() + CEILING;
        while !pred(&self.agents.feed_state.lock().unwrap()) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }

    /// Waits (spinning) until the wall's control client has its `hello` answer: before that,
    /// requests fail as "not connected".
    pub(super) fn wait_up(&self) {
        let deadline = Instant::now() + CEILING;
        while !self.agents.bus.as_ref().is_some_and(|b| b.is_up()) {
            assert!(
                Instant::now() < deadline,
                "the control client never came up"
            );
            std::thread::yield_now();
        }
    }

    /// Opens the Sidebar, so the wall wants the fleet.
    pub(super) fn open_sidebar(&mut self) {
        let reply = self.wall.run("wall.sidebar open");
        assert!(!reply.is_err(), "{}", reply.text);
    }

    /// Closes the Sidebar.
    pub(super) fn close_sidebar(&mut self) {
        let reply = self.wall.run("wall.sidebar close");
        assert!(!reply.is_err(), "{}", reply.text);
    }

    /// Waits until the wall shows a confirmed fleet.
    pub(super) fn wait_fleet(&mut self) {
        self.pump_until("a confirmed fleet", |r| {
            r.wall.bus_snapshot().is_some()
                && r.agents.feed_state.lock().unwrap().has_fresh_snapshot
        });
    }

    /// Waits until the feed is idle (not following, no reads, no followers). Its connection
    /// stays subscribed, its events ignored, until rmuxai's `events_unsubscribe`.
    pub(super) fn wait_idle(&mut self) {
        // Going idle wakes nobody once the window's demand is delivered, so spin on it, after
        // the worker has seen the latest demand (before that it may still look idle).
        self.pump();
        let seq = self.agents.control.0.lock().unwrap().demand_seq;
        let deadline = Instant::now() + CEILING;
        while self.agents.feed_state.lock().unwrap().handled_demand_seq != seq
            || !self.agents.is_idle()
        {
            assert!(Instant::now() < deadline, "the feed never went idle");
            std::thread::yield_now();
        }
    }
}

/// One host's view with `agents`.
pub(super) fn host_view(host: &str, agents: Vec<AgentRow>) -> HostView {
    HostView {
        host: host.to_string(),
        reachable: true,
        agents,
        ..HostView::default()
    }
}

/// When test rows' statuses were reported.
pub(super) const STATUS_AT: &str = "2026-12-04T10:00:00Z";

/// A live agent row.
pub(super) fn agent_row(name: &str, status: &str) -> AgentRow {
    AgentRow {
        name: name.to_string(),
        backend: "claude".to_string(),
        status: status.to_string(),
        live: true,
        attached: Some(true),
        namespace: "agents".to_string(),
        session: format!("agent-{name}"),
        session_id: format!("sess-{name}"),
        harness: "claude".to_string(),
        created_at: "2026-12-04T10:00:00Z".to_string(),
        since: STATUS_AT.to_string(),
        status_at: STATUS_AT.to_string(),
        ..AgentRow::default()
    }
}

/// A view of `hosts`, this host first.
pub(super) fn view_of(local: &str, hosts: Vec<HostView>) -> View {
    View {
        at: "2026-12-04T12:00:00Z".to_string(),
        host: local.to_string(),
        hosts,
        ..View::default()
    }
}

/// What the wall lists of the bus: `(target, status)` per live agent.
pub(super) fn bus_rows(wall: &Wall) -> Vec<(String, String)> {
    wall_core::bus::bus_hosts(wall.bus_snapshot())
        .into_iter()
        .flat_map(|h| h.agents)
        .map(|a| (a.target.clone(), a.agent.status.clone().unwrap_or_default()))
        .collect()
}

pub(super) fn seed_test_view(
    agents: &WallAgents,
    view: View,
    healthy: bool,
    work_stale: bool,
    slices: &[Slice],
) {
    let mut state = agents.feed_state.lock().unwrap();
    state.view = Some(view);
    state.view_healthy = healthy;
    state.work_stale = work_stale;
    state.loaded_slices = slices.iter().copied().collect();
}

pub(super) fn rich_action_test_view() -> View {
    serde_json::from_value(serde_json::json!({
        "at": "2026-12-05T09:00:00Z",
        "host": "laptop-2",
        "tasks_host": "hub",
        "stage_display": true,
        "hosts": [
            {
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "agents": [
                    {
                        "name": "coder",
                        "backend": "claude",
                        "live": true,
                        "status": "waiting",
                        "tool": "Bash",
                        "session": "coder"
                    },
                    {
                        "name": "old-coder",
                        "backend": "claude",
                        "live": true,
                        "status": "ended",
                        "session_id": "sess-old"
                    }
                ],
                "sessions": [
                    {
                        "session_id": "sess-stopped",
                        "harness": "agy",
                        "state": "ended",
                        "untracked": false,
                        "mtime": "2026-12-05T08:00:00Z",
                        "size": 1024
                    },
                    {
                        "session_id": "sess-running",
                        "harness": "agy",
                        "state": "running",
                        "untracked": false,
                        "mtime": "2026-12-05T08:50:00Z",
                        "size": 2048
                    },
                    {
                        "session_id": "sess-untracked",
                        "harness": "agy",
                        "state": "ended",
                        "untracked": true,
                        "mtime": "2026-12-05T08:00:00Z",
                        "size": 512
                    }
                ],
                "friction": [
                    {
                        "id": 14,
                        "kind": "bug",
                        "status": "open",
                        "summary": "Reap read thread race",
                        "votes": 2,
                        "created_at": "2026-12-05T08:00:00Z"
                    }
                ]
            },
            {
                "host": "hub",
                "local": false,
                "reachable": true,
                "agents": [
                    {
                        "name": "remote-coder",
                        "backend": "claude",
                        "live": true,
                        "status": "waiting",
                        "tool": "Edit",
                        "session": "remote-coder"
                    },
                    {
                        "name": "remote-old",
                        "backend": "claude",
                        "live": true,
                        "status": "ended",
                        "resumable": true,
                        "session_id": "sess-rem-old"
                    }
                ]
            }
        ],
        "tasks": [
            {
                "id": "hub-t-open",
                "title": "Open task",
                "state": "open",
                "priority": 1,
                "source": "glyph3d-rs"
            },
            {
                "id": "hub-t8",
                "title": "Docked Fleet panel",
                "state": "in_progress",
                "priority": 1,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            },
            {
                "id": "hub-t-blocked",
                "title": "Blocked by open decision",
                "state": "blocked",
                "prev_state": "in_progress",
                "priority": 1,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            }
        ],
        "decisions": [
            {
                "id": "hub-d17",
                "item_id": "hub-t-blocked",
                "kind": "design",
                "blocking": true,
                "question": "Topbar badge stale rule?",
                "status": "open",
                "options": [
                    { "key": "A", "label": "Dim when stale" },
                    { "key": "B", "label": "Hide when stale" }
                ]
            },
            {
                "id": "hub-d10",
                "item_id": "hub-t8",
                "kind": "design",
                "blocking": false,
                "question": "Already answered?",
                "status": "answered"
            }
        ]
    }))
    .unwrap()
}
