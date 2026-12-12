//! Window-owned live `rmuxai` integration for the native terminal wall, as a plain client of the
//! local bus's `<bus_dir>/control.sock` (`agent-wire` envelopes) and `stream.sock`, viewed
//! through `agent-manager-core`'s model and `wall_core::agent_views::AgentViews`.
//!
//! The bus owns every fact (status, departed agents, sessions, redaction, focus); the wall only
//! views it and asks for actions. It runs no `agent` process and reads no transcript file.
//!
//! 1. **[`control`]**: one persistent connection for reads (`rpc`), events (`events_subscribe`)
//!    and focus (`focus_set`/`focus_clear`, cleared by the bus on EOF). Reconnects on kernel
//!    events on the bus directory: zero timers, zero polling.
//! 2. **Off-thread worker (`wall-agents-worker`)**: the single writer of the fleet state. It
//!    holds `agent-manager-core`'s [`Model`](agent_manager_core::Model) and answers its effects
//!    with bus requests; it sleeps on one condvar with no timeout, woken by the window or the
//!    control client.
//!    - Events are subscribed only while something shows the fleet (an Agent View, an agent
//!      terminal, the Sidebar, the Palette or the Fleet panel); otherwise the worker is idle.
//!    - `Slice::Agents` is wanted whenever following; `Slice::Sessions` only while an Agent View
//!      is open; work slices only while something shows work.
//! 3. **Transcripts**: windows over `rpc transcript`, live follow over `stream.sock`
//!    `transcript-session/<harness:id>` (`transcripts`), both scrubbed by the serving host.
//! 4. **Window-thread [`WallAgents::pump`]**: non-blockingly syncs `WallStore`'s Agent View flags
//!    and `termd` terminal metadata into [`AgentViews`], feeds the latest fleet snapshot and
//!    message edges to [`Wall::set_bus_snapshot`] / [`Wall::note_message`], folds session lists
//!    and transcript pages/lines into [`AgentViews`], dispatches outbound effects to the worker
//!    or `Wall`, and returns `true` iff any bus or Agent View state changed.
//! 5. **The egui frame bridge lives in the wall's host** (`crates/wall-app/src/agents_panel.rs`,
//!    under its `egui-ui` feature). This crate depends on no window, GPU or egui.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use agent_manager_core::commands::prune_confirm as manager_prune_confirm;
use agent_manager_core::follow::ItemKind;
use agent_manager_core::{MessageLine as FleetMessage, View};
use wall_core::agent_views::{AgentViews, AgentViewsEffect, ScrollTarget, TermdTerminalStatus};
use wall_core::config::AgentSide;
use wall_core::fleet::{FleetPanelData, FleetPrunePreview, FleetTab, FleetWork};
use wall_core::store::AgentViewState;
use wall_core::wall::Wall;

pub use fleet_client::control;
#[cfg(any(test, feature = "test-support"))]
pub use fleet_client::fake_bus;
mod feed;
mod focus;
mod host;
mod hosts;
mod options;
mod projection;
mod slices;
#[cfg(test)]
mod tests;
mod transcripts;
mod verbs;
mod worker;

use host::WallHostAdapter;
pub use hosts::HostFilter;
pub use options::{
    agent_binary, control_socket_for, find_agent_binary, LiveTerminalMeta, WallAgentsOptions,
};

/// Explicit agent lifecycle event plumbed directly from `rmuxai`'s `BusEvent::Agent`
/// (the bus's `control.sock` events), driving panel auto-open (`spawned`) and
/// release (`removed` + `cleanup` / `failed_spawn`) with zero snapshot-absence heuristics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusAgentChange {
    pub host: String,
    pub agent: String,
    pub change: String,
    pub reason: String,
}

/// Explicit peer host liveness transition plumbed from the bus's `alive` events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusHostAlive {
    pub host: String,
    pub up: bool,
}

/// Scoped `--departed` view reads completed since the last pump, so a per-host departed read
/// for host X only completes host X's seed and never falsely satisfies another host's host-back
/// seed or a fleet-wide reconnect seed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DepartedReads {
    /// `true` when a fleet-wide `--departed` view read covering every healthy monitored host
    /// completed since the last take.
    pub full: bool,
    /// Per-host `--departed` reads that completed since the last take.
    pub hosts: BTreeSet<String>,
}

impl DepartedReads {
    /// Returns `true` if no departed reads completed.
    pub fn is_empty(&self) -> bool {
        !self.full && self.hosts.is_empty()
    }

    /// Returns `true` if `host` was covered by either a fleet-wide departed read or a per-host
    /// departed read for `host` (case-insensitive to match `rmuxai` host canonicalization, M2).
    pub fn covers_host(&self, host: &str) -> bool {
        self.full || self.hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
    }

    /// Merges another [`DepartedReads`] batch into `self`.
    pub fn merge(&mut self, other: Self) {
        self.full |= other.full;
        self.hosts.extend(other.hosts);
    }
}
use projection::{agent_side_str, bus_stale_at};
use slices::fleet_tab_slice;
use worker::{
    run_agents_worker, FeedState, Followers, WorkerCmd, WorkerControl, WorkerEvent, WorkerInbox,
    WorkerState,
};

/// Maximum bytes kept from a prune dry-run's output, so a huge preview can't bloat `Wall` or the
/// egui confirmation layout (`V3`).
const MAX_PRUNE_PREVIEW_BYTES: usize = 8 * 1024;

fn cap_prune_preview_output(raw: &str) -> String {
    if raw.len() <= MAX_PRUNE_PREVIEW_BYTES {
        return raw.to_string();
    }
    let mut end = MAX_PRUNE_PREVIEW_BYTES;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… (dry-run output truncated)", &raw[..end])
}

/// Window-owned coordinator bridging the bus's `control.sock`, `agent-manager-core`,
/// `wall_core::wall::Wall`, `wall_core::agent_views::AgentViews`, and the egui Agent View
/// companion cards.
pub struct WallAgents {
    views: AgentViews,
    control: Arc<(Mutex<WorkerControl>, Condvar)>,
    inbox: Arc<Mutex<WorkerInbox>>,
    feed_state: Arc<Mutex<FeedState>>,
    followers: Followers,
    worker: Option<JoinHandle<()>>,
    synced_store_views: BTreeMap<String, AgentViewState>,
    synced_termd_rows: Vec<TermdTerminalStatus>,
    synced_stick_bottom: HashMap<String, bool>,
    scrolled_rows: HashMap<String, u64>,
    live_meta: HashMap<String, LiveTerminalMeta>,
    /// The fleet last handed to the wall, as the worker published it (its `work` the window's).
    last_fleet: Option<wall_core::bus::AgentsSnapshot>,
    /// Last projected fleet work (`tasks` / `decisions`), preserved across idle/outage transitions
    /// (with `stale = true`) so the topbar badge keeps the last known count per hub-d17 A.
    last_work: FleetWork,
    last_selected_item: Option<(ItemKind, String)>,
    /// `(session_gen, change_seq)` of the last snapshot/error pulled from `feed_state`,
    /// avoiding per-frame snapshot clones while unchanged.
    last_feed_key: Option<(u64, u64)>,
    /// The last pump at which a running feed had confirmed a snapshot and was up: when the
    /// fleet in `last_fleet` was last known to be current.
    fleet_seen_at: Option<SystemTime>,
    last_bus_reason: String,
    feed_requested: bool,
    bus_requested: bool,
    /// Whether the topbar decision badge is currently visible on screen (only requests
    /// `tasks`/`decisions` slices while the agent feed is also running).
    topbar_badge_shown: bool,
    /// Whether the host window is currently visible on screen (not occluded and not
    /// minimised/zero-sized). Independent of key-window focus.
    visible: bool,
    /// Monotonic counter bumped on every `false -> true` visibility transition so the worker
    /// performs one `fresh: true` read for the wanted slices without stacking reads on rapid
    /// visibility flaps or waking on repeated pumps while visible.
    visible_gen: u64,
    /// `AgentViewsEffect::ReadSession` requests emitted while hidden (e.g. `wall.agent.open`,
    /// `wall.agent.earlier`, or a queued `WorkerEvent::Sessions` drained on the hiding pump).
    /// Deferred instead of dropped so `AgentViews` streams never stick in `loading` /
    /// `loading_earlier`, and flushed once visible again for sessions still bound to open views.
    deferred_session_reads: Vec<(String, Option<i64>, u64, Option<String>)>,
    last_notice: Option<String>,
    /// The persistent client for the local bus's `control.sock` (`None` without one).
    bus: Option<Arc<control::ControlClient>>,
    focus: focus::FocusPublish,
    #[cfg(test)]
    delivered_messages: Vec<(FleetMessage, bool)>,
}

impl WallAgents {
    /// Start [`WallAgents`] with default CLI discovery (`PATH`, then `~/.local/bin/agent`).
    ///
    /// Asks the bus nothing (and holds no subscription) until [`Self::pump`] observes an open
    /// Agent View, an agent terminal, or an open Sidebar/Palette.
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_options(WallAgentsOptions::default(), wake)
    }

    /// Start [`WallAgents`] with explicit [`WallAgentsOptions`].
    pub fn with_options(opts: WallAgentsOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let control = Arc::new((Mutex::new(WorkerControl::default()), Condvar::new()));
        let inbox = Arc::new(Mutex::new(WorkerInbox::default()));
        let feed_state = Arc::new(Mutex::new(FeedState::default()));
        let followers: Followers = Arc::new(Mutex::new(HashMap::new()));

        // The control client's notes go to the worker, in order; focus answers and up/down also
        // wake the window (it reports focus and bus state).
        let bus = opts.control_socket.clone().and_then(|path| {
            let notes = Arc::clone(&control);
            let wake_bus = Arc::clone(&wake);
            let sink: control::ControlSink = Arc::new(move |note| {
                let wake_window = matches!(
                    note,
                    control::ControlNote::FocusAnswered
                        | control::ControlNote::Up(_)
                        | control::ControlNote::Down(_)
                );
                {
                    let (lock, cvar) = &*notes;
                    let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                    worker::queue_note(&mut ctrl, note);
                    cvar.notify_one();
                }
                if wake_window {
                    wake_bus();
                }
            });
            match control::ControlClient::start(path.clone(), sink) {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    log::warn!("control.sock client for {}: {e}", path.display());
                    None
                }
            }
        });

        let state = WorkerState::new(
            opts,
            bus.clone(),
            Arc::clone(&control),
            Arc::clone(&inbox),
            Arc::clone(&feed_state),
            Arc::clone(&followers),
            wake,
        );
        let worker = thread::Builder::new()
            .name("wall-agents-worker".to_string())
            .spawn(move || run_agents_worker(state))
            .expect("spawning wall-agents-worker thread must succeed");

        Self {
            views: AgentViews::new(),
            control,
            inbox,
            feed_state,
            followers,
            worker: Some(worker),
            synced_store_views: BTreeMap::new(),
            synced_termd_rows: Vec::new(),
            synced_stick_bottom: HashMap::new(),
            scrolled_rows: HashMap::new(),
            live_meta: HashMap::new(),
            last_fleet: None,
            last_work: FleetWork::default(),
            last_selected_item: None,
            last_feed_key: None,
            fleet_seen_at: None,
            last_bus_reason: String::new(),
            feed_requested: false,
            bus_requested: false,
            topbar_badge_shown: false,
            visible: true,
            visible_gen: 0,
            deferred_session_reads: Vec::new(),
            last_notice: None,
            bus,
            focus: focus::FocusPublish::default(),
            #[cfg(test)]
            delivered_messages: Vec::new(),
        }
    }

    #[cfg(test)]
    fn delivered_messages(&self) -> &[(FleetMessage, bool)] {
        &self.delivered_messages
    }

    /// Whether the background worker is completely idle: not following the bus, no fleet read
    /// awaiting an answer, and no transcript followers.
    pub fn is_idle(&self) -> bool {
        let feed_idle = {
            let state = self.feed_state.lock().expect("feed state mutex poisoned");
            !state.active && state.in_flight_reads == 0
        };
        let followers_empty = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .is_empty();
        feed_idle && followers_empty
    }

    /// The local bus's `stream.sock`, as its `control.sock` `hello` reports it (`None` before the
    /// bus first answered).
    pub fn stream_socket(&self) -> Option<std::path::PathBuf> {
        let hello = self.bus.as_ref()?.hello()?;
        (!hello.stream_socket.is_empty()).then(|| hello.stream_socket.into())
    }

    /// Underlying [`AgentViews`] state machine.
    pub fn views(&self) -> &AgentViews {
        &self.views
    }

    /// Mutable access to the underlying [`AgentViews`] state machine.
    pub fn views_mut(&mut self) -> &mut AgentViews {
        &mut self.views
    }

    /// Build the [`wall_core::agent_views::AgentViewDescriptor`] for terminal `id` against `wall`.
    pub fn describe(
        &self,
        wall: &Wall,
        id: &str,
    ) -> Option<wall_core::agent_views::AgentViewDescriptor> {
        let host = WallHostAdapter {
            wall,
            live_meta: &self.live_meta,
        };
        self.views.describe(&host, id)
    }

    /// Update whether `id`'s event scroll list is pinned to its live bottom tail.
    pub fn set_stick_bottom(
        &mut self,
        wall: &Wall,
        id: &str,
        at_bottom: bool,
    ) -> Result<(), String> {
        let host = WallHostAdapter {
            wall,
            live_meta: &self.live_meta,
        };
        self.views.set_stick_bottom(&host, id, at_bottom)
    }

    /// Latest notice emitted by [`AgentViews`] (e.g. refusing a scrollback jump while on the
    /// alternate screen), if any.
    pub fn take_notice(&mut self) -> Option<String> {
        self.last_notice.take()
    }

    /// Drains explicit `BusEvent::Agent` lifecycle events received from the bus since the
    /// last call (zero snapshot-absence heuristics).
    pub fn drain_agent_changes(&mut self) -> Vec<BusAgentChange> {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        if state.pending_agent_changes.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut state.pending_agent_changes)
        }
    }

    /// Drains explicit `BusEvent::Alive` host transitions received from the bus since the
    /// last call.
    pub fn drain_host_alive(&mut self) -> Vec<BusHostAlive> {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        if state.pending_host_alive.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut state.pending_host_alive)
        }
    }

    /// Returns `true` if `BusLine::Connected` arrived from the bus since the last call
    /// (signaling initial bus connect or reconnect after a bus outage).
    pub fn take_bus_connected(&mut self) -> bool {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        std::mem::take(&mut state.pending_bus_connected)
    }

    /// Drains the scoped `--departed` view/host reads that succeeded since the last call.
    pub fn take_departed_reads(&mut self) -> DepartedReads {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        std::mem::take(&mut state.pending_departed_reads)
    }

    /// Explicitly request that the `rmuxai` fleet follower start (e.g. before headless `wall.bus`
    /// or `wall.attach` when the Sidebar and Palette are closed).
    pub fn request_bus(&mut self) {
        self.bus_requested = true;
    }

    /// Record whether the topbar decision badge is currently shown on screen.
    ///
    /// Per `hub-d17` option A, the badge never wakes an idle feed on its own; when the feed
    /// is already running, showing the badge enables the `tasks`/`decisions` slices so the badge
    /// stays fresh, and while idle it dims the last known count.
    pub fn set_topbar_badge_shown(&mut self, shown: bool) {
        self.topbar_badge_shown = shown;
    }

    /// Record whether the host window is currently visible on screen (not occluded and not
    /// minimised or zero-sized; independent of key-window focus).
    ///
    /// While hidden, pixel-only fleet demand drops so the feed unsubscribes and asks nothing;
    /// only pending non-visual demand (a hidden `wall.bus`/`wall.attach` awaiting
    /// its first snapshot/error, and on-demand/running actions) stays active. Any prior
    /// `bus_requested` flag from while visible is cleared on hide so attaching an agent never
    /// keeps the subscription alive forever while hidden. Transitions from hidden to visible arm
    /// one `fresh: true` read for the wanted slices.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            self.visible_gen = self.visible_gen.wrapping_add(1);
        } else {
            self.bus_requested = false;
        }
    }

    /// True when the host window is currently marked visible on screen.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Trigger one coalesced fresh read of active fleet slices after an OS wake or network change
    /// (nothing is asked of the bus when idle or hidden).
    pub fn probe_refresh(&mut self) {
        if self.visible {
            self.visible_gen = self.visible_gen.wrapping_add(1);
        }
    }

    /// Update the wall's `agent_hosts` filter at runtime (forwarding to `Model::set_hosts`,
    /// pruning removed hosts immediately, and re-subscribing and reading what it now covers
    /// while active; nothing is asked of the bus while idle).
    pub fn set_host_filter(&mut self, filter: HostFilter) {
        self.send_worker(WorkerCmd::SetHostFilter(filter));
    }

    /// Hands `cmd` to the worker.
    fn send_worker(&self, cmd: WorkerCmd) {
        let (lock, cvar) = &*self.control;
        let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
        ctrl.commands.push_back(cmd);
        cvar.notify_one();
    }

    /// Accumulate primary-screen rows scrolled off the top of `id` (`term_session::News::Filled`),
    /// keeping write-time jump anchors accurate while `id` stays at live tail without issuing a
    /// scrollback RPC.
    pub fn note_terminal_scrolled(
        &mut self,
        id: &str,
        scrolled_top: u32,
        resized: bool,
        within_margins: bool,
        alt_screen: bool,
    ) {
        if !resized && !within_margins && !alt_screen && scrolled_top > 0 {
            let next = {
                let entry = self.scrolled_rows.entry(id.to_owned()).or_insert(0);
                *entry = entry.saturating_add(u64::from(scrolled_top));
                *entry
            };
            let meta = self.live_meta.entry(id.to_owned()).or_default();
            meta.scrollback_rows = meta.scrollback_rows.max(next);
        }
    }

    /// Snapshot live per-terminal `pwd`, `scrollback`, `alt_screen`, and `cursor.row` from
    /// [`term_session::Sessions`] on the window thread before calling [`Self::pump`].
    pub fn sync_sessions(&mut self, sessions: &term_session::Sessions) {
        self.live_meta.clear();
        for id in sessions.ids() {
            let sb = sessions.scrollback(id).unwrap_or_default();
            let acc = self.scrolled_rows.entry(id.to_string()).or_insert(0);
            if sb.max > *acc {
                *acc = sb.max;
            }
            let scrollback_rows = sb.max.max(*acc);
            let modes = sessions.modes(id).unwrap_or_default();
            let (cursor_row, title) = match sessions.screen(id) {
                Some(s) => (u32::from(s.cursor.row), s.title.clone()),
                None => (0, String::new()),
            };
            let pwd = sessions.pwd(id).unwrap_or_default().to_string();
            self.live_meta.insert(
                id.to_string(),
                LiveTerminalMeta {
                    scrollback_rows,
                    view: sb.offset,
                    cursor_row,
                    alt_screen: modes.alt_screen,
                    pwd,
                    title,
                },
            );
        }
    }

    /// Inject live terminal metadata directly in headless tests without a `g3d-termd` daemon.
    pub fn set_live_terminal_meta(&mut self, id: impl Into<String>, meta: LiveTerminalMeta) {
        let id = id.into();
        let acc = self.scrolled_rows.entry(id.clone()).or_insert(0);
        if meta.scrollback_rows > *acc {
            *acc = meta.scrollback_rows;
        }
        self.live_meta.insert(id, meta);
    }

    /// Pump all pending `rmuxai` fleet, session-list, and transcript updates onto `wall` and
    /// `self.views` on the window thread without blocking on I/O.
    ///
    /// Returns `true` iff the bus snapshot, session pairing, event rows, or terminal scrollback
    /// effects changed and a frame redraw should be scheduled.
    ///
    /// `now_ms` is the host's clock (`App::now_ms`): a message that arrives live
    /// starts its flight then, whether or not the wall has ticked lately.
    pub fn pump(&mut self, wall: &mut Wall, now_ms: f64) -> bool {
        let gen_before = self.views.generation();
        let mut bus_changed = false;
        let mut wall_mutated = false;

        // 1. Prune departed terminals from AgentViews & cached live metadata.
        self.scrolled_rows
            .retain(|id, _| wall.terminal(id).is_some());
        self.live_meta.retain(|id, _| wall.terminal(id).is_some());
        for st in wall.termd().terminals() {
            let acc = self.scrolled_rows.entry(st.id.clone()).or_insert(0);
            if st.scrollback_rows > *acc {
                *acc = st.scrollback_rows;
            }
            if let Some(meta) = self.live_meta.get_mut(&st.id) {
                meta.scrollback_rows = meta.scrollback_rows.max(*acc);
            }
        }
        self.synced_stick_bottom
            .retain(|id, _| wall.terminal(id).is_some());
        {
            let host = WallHostAdapter {
                wall,
                live_meta: &self.live_meta,
            };
            self.views.prune(&host, |id| wall.terminal(id).is_some());
            for id in wall.model().order() {
                let want = wall.agent_stick_bottom(id);
                if self.synced_stick_bottom.get(id).copied() != Some(want) {
                    let _ = self.views.set_stick_bottom(&host, id, want);
                    self.synced_stick_bottom.insert(id.clone(), want);
                }
            }
        }

        // 2. Sync termd status + live session metadata (`pwd`, `cwd`, `scrollback_rows`, `view`, `alt`).
        let next_termd_rows = self.collect_termd_rows(wall);
        if next_termd_rows != self.synced_termd_rows {
            let host = WallHostAdapter {
                wall,
                live_meta: &self.live_meta,
            };
            self.views.sync_termd_status(&host, &next_termd_rows);
            self.synced_termd_rows = next_termd_rows;
        }

        // 3. Reconcile WallStore's durable AgentViewState (`open`, `side`, `session`, `filters`).
        self.sync_store_into_views(wall);

        // 4. Pull the latest fleet snapshot / error from `FeedState` (published by
        //    `wall-agents-worker` from the bus's view).
        struct FeedUpdate {
            has_fresh_snapshot: bool,
            snapshot: Option<wall_core::bus::AgentsSnapshot>,
            work: FleetWork,
            panel_data: FleetPanelData,
            error: Option<String>,
            down_since: Option<SystemTime>,
        }
        enum FeedPoll {
            Idle,
            Unchanged { has_fresh_snapshot: bool },
            Updated(Box<FeedUpdate>),
        }
        let feed_poll = {
            let state = self.feed_state.lock().expect("feed state mutex poisoned");
            if !state.active {
                self.last_feed_key = None;
                FeedPoll::Idle
            } else {
                let key = (state.session_gen, state.change_seq);
                if self.last_feed_key == Some(key) {
                    FeedPoll::Unchanged {
                        has_fresh_snapshot: state.has_fresh_snapshot,
                    }
                } else {
                    self.last_feed_key = Some(key);
                    FeedPoll::Updated(Box::new(FeedUpdate {
                        has_fresh_snapshot: state.has_fresh_snapshot,
                        snapshot: state.snapshot.clone(),
                        work: state.work.clone(),
                        panel_data: state.panel_data.clone(),
                        error: state.error.clone(),
                        down_since: state.down_since,
                    }))
                }
            }
        };

        // No feed has confirmed this fleet yet: none is running (the sidebar closed) or
        // one was started anew and has not finished its first `manage view` read (the sidebar
        // reopened, ~100 ms). The wall still holds the fleet the last feed printed,
        // which must not read as live, so it says when that was. An outage already
        // marked keeps its own moment.
        let unconfirmed = match &feed_poll {
            FeedPoll::Idle => true,
            FeedPoll::Unchanged { has_fresh_snapshot } => !has_fresh_snapshot,
            FeedPoll::Updated(upd) => !upd.has_fresh_snapshot,
        };
        if unconfirmed && self.last_fleet.is_some() {
            if wall.bus_stale().is_none() {
                let at = self.fleet_seen_at.unwrap_or_else(SystemTime::now);
                if wall.set_bus_stale(Some(bus_stale_at(at))) {
                    bus_changed = true;
                }
            }
            // Per hub-d17 option A: while idle/unconfirmed, preserve the last known
            // work counts on the wall snapshot and mark them stale so badges dim.
            // Update work in place without re-forming teams or bumping `bus_gen`.
            if self.last_work.known && !self.last_work.stale {
                self.last_work.stale = true;
                if wall.set_fleet_work(self.last_work.clone()) {
                    bus_changed = true;
                }
            }
        }

        if let FeedPoll::Updated(upd) = feed_poll {
            let FeedUpdate {
                has_fresh_snapshot,
                snapshot,
                work,
                panel_data,
                error,
                down_since,
            } = *upd;
            let has_error = error.is_some();
            let reason = error.unwrap_or_default();
            if !self.visible && self.bus_requested && (has_fresh_snapshot || has_error) {
                // One-shot `wall.bus` / `wall.attach` invoked while hidden got its answer
                // (snapshot or error): let the keep-alive lapse so the feed goes idle instead of
                // staying subscribed while hidden.
                self.bus_requested = false;
            }
            if has_fresh_snapshot {
                if let Some(snap) = snapshot {
                    if down_since.is_none() {
                        self.fleet_seen_at = Some(SystemTime::now());
                    }
                    // Preserve last known work (marked stale) if the new feed session has not
                    // fetched tasks/decisions yet (hub-d17 option A).
                    let effective_work = if work.known {
                        work
                    } else if self.last_work.known {
                        let mut kept = self.last_work.clone();
                        kept.stale = true;
                        kept
                    } else {
                        work
                    };
                    // The fleet itself is compared, not its generation: a follower started
                    // anew (the sidebar closed and opened again) counts from 1 again, so
                    // until 2026-11-27 its first snapshot could carry the generation the
                    // last follower ended on and be taken for the fleet already shown.
                    let fleet_changed = self.last_fleet.as_ref() != Some(&snap);
                    let work_changed = self.last_work != effective_work;
                    if fleet_changed || reason != self.last_bus_reason {
                        let mut bus_snap = snap.clone();
                        bus_snap.work = effective_work.clone();
                        wall.set_bus_snapshot(Some(bus_snap), reason.clone());
                        self.last_fleet = Some(snap);
                        self.last_work = effective_work;
                        self.last_bus_reason = reason;
                        bus_changed = true;
                        if fleet_changed {
                            self.rebind_open_views(wall);
                        }
                    } else if work_changed {
                        if wall.set_fleet_work(effective_work.clone()) {
                            bus_changed = true;
                        }
                        self.last_work = effective_work;
                    }
                    if wall.set_fleet_data(panel_data) {
                        bus_changed = true;
                    }
                    // The feed down: the fleet above is as it last was, and the wall says
                    // since when instead of showing a frozen list as live.
                    let stale = down_since.map(bus_stale_at);
                    if down_since.is_some() && wall.expects_agents() {
                        // Down, not just unconfirmed: no start in flight will be announced.
                        wall.drop_expected_agents();
                        bus_changed = true;
                    }
                    if wall.set_bus_stale(stale) {
                        bus_changed = true;
                    }
                }
            } else if !reason.is_empty() && reason != self.last_bus_reason {
                // The bus is unavailable: no start in flight will be announced.
                if wall.expects_agents() {
                    wall.drop_expected_agents();
                }
                if let Some(prev) = &self.last_fleet {
                    let mut stale_work = self.last_work.clone();
                    if stale_work.known {
                        stale_work.stale = true;
                    }
                    self.last_work = stale_work.clone();
                    let mut bus_snap = prev.clone();
                    bus_snap.work = stale_work;
                    wall.set_bus_snapshot(Some(bus_snap), reason.clone());
                } else {
                    wall.set_bus_snapshot(None, reason.clone());
                    wall.set_bus_stale(None);
                }
                self.last_bus_reason = reason;
                bus_changed = true;
            }
        }

        // Expire any stale prune dry-run preview after PRUNE_PREVIEW_TTL_MS (2 minutes) so an
        // old preview can never confirm deletion of files created since the dry run.
        if wall
            .fleet_data()
            .prune_preview
            .as_ref()
            .is_some_and(|p| p.is_expired(now_ms))
        {
            wall.set_fleet_prune_preview(None);
            wall_mutated = true;
        }

        // 5. Drain worker session-list & transcript window read results.
        let worker_events: Vec<WorkerEvent> = {
            let mut guard = self.inbox.lock().expect("agents inbox mutex poisoned");
            guard.events.drain(..).collect()
        };
        for ev in worker_events {
            match ev {
                WorkerEvent::Sessions {
                    sessions,
                    restart_follows,
                } => {
                    let host = WallHostAdapter {
                        wall,
                        live_meta: &self.live_meta,
                    };
                    self.views
                        .apply_session_list(&host, sessions, restart_follows);
                }
                WorkerEvent::SessionsError(err) => {
                    self.views.set_unavailable(Some(err));
                }
                WorkerEvent::ActionFinished {
                    label,
                    result,
                    spawn_of,
                } => {
                    if let Some((name, host)) = &spawn_of {
                        match &result {
                            // It lands nowhere; the wall says why.
                            Err(err) => {
                                wall.agent_spawn_failed(name, host, err.trim());
                                wall.set_fleet_action_output(Some(format!(
                                    "{label} failed: {}",
                                    err.trim()
                                )));
                            }
                            // The bus's SpawnResponse, in words; its terminal is on its way.
                            Ok(out) => {
                                let said = spawn_started_words(name, out);
                                wall.notify(&said);
                                wall.set_fleet_action_output(Some(said));
                            }
                        }
                        wall_mutated = true;
                        continue;
                    }
                    let said = match result {
                        Ok(out) => {
                            let first =
                                out.lines().find(|l| !l.trim().is_empty()).unwrap_or("done");
                            format!("{label}: {}", first.trim())
                        }
                        Err(err) => format!("{label} failed: {}", err.trim()),
                    };
                    log::info!("{said}");
                    wall.notify(&said);
                    wall.set_fleet_action_output(Some(said));
                    wall_mutated = true;
                }
                WorkerEvent::PruneDryRunFinished { days, view, result } => {
                    match result {
                        Ok(out) => {
                            let capped = cap_prune_preview_output(&out);
                            let view_opt = view.map(|v| *v).or_else(|| {
                                self.feed_state
                                    .lock()
                                    .expect("feed state mutex poisoned")
                                    .view
                                    .clone()
                            });
                            let confirm = match view_opt {
                                Some(v) => manager_prune_confirm(&v, days, &capped),
                                None => manager_prune_confirm(&View::default(), days, &capped),
                            };
                            wall.set_fleet_prune_preview(Some(FleetPrunePreview {
                                days,
                                title: confirm.title,
                                body: confirm.body,
                                created_at_ms: now_ms,
                            }));
                            let first = capped
                                .lines()
                                .find(|l| !l.trim().is_empty())
                                .unwrap_or("dry-run complete");
                            let said = format!("manage prune >{days}d (dry-run): {}", first.trim());
                            log::info!("{said}");
                            wall.notify(&said);
                            wall.set_fleet_action_output(Some(said));
                        }
                        Err(err) => {
                            wall.set_fleet_prune_preview(None);
                            let said =
                                format!("manage prune >{days}d dry-run failed: {}", err.trim());
                            log::info!("{said}");
                            wall.notify(&said);
                            wall.set_fleet_action_output(Some(said));
                        }
                    }
                    wall_mutated = true;
                }
                WorkerEvent::ReadResult {
                    session_id,
                    until,
                    result,
                } => match result {
                    Ok(win) => {
                        let host = WallHostAdapter {
                            wall,
                            live_meta: &self.live_meta,
                        };
                        self.views.apply_read_page(
                            &host,
                            &session_id,
                            wall_core::agent_views::SessionReadPage {
                                frames: win.frames,
                                transcript_size: win.size,
                                until,
                                cursors: win.cursors,
                            },
                        );
                    }
                    Err(err) => {
                        self.views.apply_read_error(&session_id, until, err);
                    }
                },
                WorkerEvent::FollowError { session_id, error } => {
                    self.views.apply_follow_error(&session_id, error);
                }
            }
        }

        // 6. Drain live `transcript-session/<harness:id>` event batches without holding the map mutex across
        //    folding or follower cleanup.
        let active_followers: Vec<(String, Arc<transcripts::TranscriptFollower>)> = {
            let guard = self
                .followers
                .lock()
                .expect("agents followers mutex poisoned");
            let mut list: Vec<(String, Arc<transcripts::TranscriptFollower>)> = guard
                .iter()
                .map(|(sid, f)| (sid.clone(), Arc::clone(f)))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            list
        };
        let mut finished_sessions = Vec::new();
        for (session_id, follower) in active_followers {
            let batch = follower.take_batch();
            if !batch.frames.is_empty() {
                let host = WallHostAdapter {
                    wall,
                    live_meta: &self.live_meta,
                };
                self.views
                    .apply_live_frames(&host, &session_id, &batch.frames);
            }
            if batch.ended {
                if let Some(err) = batch.error {
                    self.views.apply_follow_error(&session_id, err);
                } else if batch.session_changed {
                    self.views.apply_session_changed(&session_id);
                } else {
                    self.views.apply_stream_ended(&session_id);
                }
                finished_sessions.push((session_id, follower));
            }
        }
        if !finished_sessions.is_empty() {
            let mut guard = self
                .followers
                .lock()
                .expect("agents followers mutex poisoned");
            for (sid, done) in finished_sessions {
                if guard.get(&sid).is_some_and(|cur| Arc::ptr_eq(cur, &done)) {
                    guard.remove(&sid);
                }
            }
        }

        // 7. If the window is visible and at least one mounted terminal has an open Agent View and
        //    we have never requested the initial session list, trigger `on_feed_up()` now so
        //    `ListSessions` runs at once.
        let any_open_view = self.any_mounted_open_view(wall);
        if self.visible && any_open_view && !self.feed_requested {
            self.feed_requested = true;
            self.views.on_feed_up();
        } else if !self.visible || !any_open_view {
            // Re-arm so becoming visible or reopening an Agent View after an idle spell
            // immediately refreshes sessions.
            self.feed_requested = false;
        }

        // 8. Drain outbound AgentViewsEffects, forwarding IO commands to the worker and canvas/
        //    scrollback effects to `wall`. While hidden, skip `ListSessions`/`FollowSession`
        //    (restore's `on_feed_up` + `restart_follows` cover them) and DEFER `ReadSession`
        //    rather than dropping it so `AgentViews` streams never stick on `loading` /
        //    `loading_earlier`.
        let mut outbound_cmds = Vec::new();
        for effect in self.views.drain_effects() {
            match effect {
                AgentViewsEffect::ListSessions => {
                    if self.visible {
                        outbound_cmds.push(WorkerCmd::ListSessions {
                            restart_follows: false,
                        });
                    }
                }
                AgentViewsEffect::ReadSession {
                    session_id,
                    until,
                    tail_bytes,
                    session_token,
                } => {
                    if self.visible {
                        outbound_cmds.push(WorkerCmd::ReadSession {
                            session_id,
                            until,
                            tail_bytes,
                            session_token,
                        });
                    } else if !self
                        .deferred_session_reads
                        .iter()
                        .any(|(sid, u, _, _)| sid == &session_id && *u == until)
                    {
                        self.deferred_session_reads.push((
                            session_id,
                            until,
                            tail_bytes,
                            session_token,
                        ));
                    }
                }
                AgentViewsEffect::FollowSession {
                    session_id,
                    from_byte,
                    from_seq,
                    session_token,
                } => {
                    if self.visible {
                        outbound_cmds.push(WorkerCmd::FollowSession {
                            session_id,
                            from_byte,
                            from_seq,
                            session_token,
                        });
                    }
                }
                AgentViewsEffect::UnfollowSession { session_id } => {
                    self.deferred_session_reads
                        .retain(|(sid, _, _, _)| sid != &session_id);
                    outbound_cmds.push(WorkerCmd::UnfollowSession { session_id });
                }
                AgentViewsEffect::ScrollTerminal { id, target } => match target {
                    ScrollTarget::Live => {
                        let _ = wall.run(["terminal.scroll", id.as_str(), "live"]);
                        if let Some(meta) = self.live_meta.get_mut(&id) {
                            meta.view = 0;
                        }
                        wall_mutated = true;
                    }
                    ScrollTarget::Offset(target_off) => {
                        let prev_view = self
                            .live_meta
                            .get(&id)
                            .map(|m| m.view)
                            .unwrap_or_else(|| self.views.view_offset_of(&id));
                        // `terminal.scroll` takes `+` for up into history, `-` for down toward live.
                        let delta = i128::from(target_off) - i128::from(prev_view);
                        let lines =
                            delta.clamp(i128::from(i32::MIN / 2), i128::from(i32::MAX / 2)) as i32;
                        if lines != 0 {
                            let lines_arg = lines.to_string();
                            let _ = wall.run(["terminal.scroll", id.as_str(), lines_arg.as_str()]);
                            if let Some(meta) = self.live_meta.get_mut(&id) {
                                meta.view = target_off;
                            }
                            wall_mutated = true;
                        }
                    }
                },
                AgentViewsEffect::MoveGroup { group_id, dx, dy } => {
                    let dx_s = dx.to_string();
                    let dy_s = dy.to_string();
                    let _ = wall.run([
                        "wall.group.move",
                        group_id.as_str(),
                        dx_s.as_str(),
                        dy_s.as_str(),
                    ]);
                    wall_mutated = true;
                }
                AgentViewsEffect::MoveTerminal { .. } => {
                    wall_mutated = true;
                }
                AgentViewsEffect::Notify { message } => {
                    log::info!("agent view: {message}");
                    self.last_notice = Some(message);
                }
                AgentViewsEffect::FootprintChanged { .. } | AgentViewsEffect::Redraw => {}
            }
        }
        if !self.deferred_session_reads.is_empty() {
            let open_marked_sids: HashSet<String> = wall
                .model()
                .order()
                .iter()
                .filter(|id| self.views.is_marked_open(id))
                .filter_map(|id| self.views.resolved_session_of(id).map(str::to_owned))
                .collect();
            self.deferred_session_reads
                .retain(|(sid, _, _, _)| open_marked_sids.contains(sid));
            if self.visible && any_open_view {
                let host = WallHostAdapter {
                    wall,
                    live_meta: &self.live_meta,
                };
                let open_mounted_sids: HashSet<String> = wall
                    .model()
                    .order()
                    .iter()
                    .filter(|id| self.views.is_open(&host, id))
                    .filter_map(|id| self.views.resolved_session_of(id).map(str::to_owned))
                    .collect();
                let mut keep = Vec::new();
                for entry in self.deferred_session_reads.drain(..) {
                    if open_mounted_sids.contains(&entry.0) {
                        outbound_cmds.push(WorkerCmd::ReadSession {
                            session_id: entry.0,
                            until: entry.1,
                            tail_bytes: entry.2,
                            session_token: entry.3,
                        });
                    } else {
                        keep.push(entry);
                    }
                }
                self.deferred_session_reads = keep;
            }
        }

        // 9. Update worker demand flags (`want_fleet`, `want_sessions`, `want_work`,
        //    `wanted_tab_slice`) and wake the worker only when commands were queued or a demand
        //    flag changed. While the window is hidden (`!self.visible`), pixel-only demand drops
        //    to false/`None` and only `bus_requested` keeps the feed alive. `tasks`/`decisions`
        //    slices are wanted ONLY while visible, the agent feed runs, AND something shows work
        //    (the shell's Tasks/Decisions view or the docked tab, the topbar badge, or a team chip
        //    on screen). Non-work tabs (`sessions`, `friction`, `history`, `data`, `usage`)
        //    request their backing slice ONLY while visible and that tab shows
        //    (`Wall::fleet_tab_shown`: the shell's view, else the docked panel's tab).
        let fleet_panel_open = wall.fleet_panel().open;
        let want_fleet = if self.visible {
            any_open_view
                || self.any_agent_terminal(wall)
                || wall.store().sidebar().open
                || wall.palette_open()
                || fleet_panel_open
                // An open menu reads the agents and the rosters (its new agent).
                || wall.menu().is_some()
                // An agent a person started is announced by the feed (its `spawned`).
                || wall.expects_agents()
                // The shell's activity bar counts the agents that need a person.
                || wall.config().ui_shell
                || self.bus_requested
        } else {
            self.bus_requested
        };
        let want_sessions = self.visible && any_open_view;
        let tab_shown = wall.fleet_tab_shown();
        let shows_work = tab_shown.is_some_and(FleetTab::shows_work)
            || self.topbar_badge_shown
            || wall.has_team_chips();
        let want_work = self.visible && want_fleet && shows_work;
        let wanted_tab_slice = if self.visible {
            tab_shown.and_then(fleet_tab_slice)
        } else {
            None
        };

        // When visible and a task's or decision's detail shows (the shell's page, or the Fleet
        // panel's selection), request its full record (`task show` / `decide show`) once so
        // refs, notes, and decision notes populate.
        let next_selected = if self.visible {
            wall.work_item_shown()
                .filter(|(_, id)| !id.is_empty())
                .map(|(tab, id)| {
                    let kind = if tab == FleetTab::Tasks {
                        ItemKind::Task
                    } else {
                        ItemKind::Decision
                    };
                    (kind, id.to_string())
                })
        } else {
            None
        };
        if next_selected != self.last_selected_item {
            self.last_selected_item = next_selected.clone();
            if let Some((kind, id)) = next_selected {
                outbound_cmds.push(WorkerCmd::ReadItemDetail { kind, id });
            }
        }

        // 10. Who sent whom a message: the shared fleet model's deduplicated backlog (newest
        //     50 per host) merged with live `message` events, filtered by `host_filter`.
        let pending_messages: Vec<(FleetMessage, bool)> = {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            if state.pending_messages.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut state.pending_messages)
            }
        };
        for (m, live) in pending_messages {
            let arrived = live.then_some(now_ms);
            let at = m.at.format_or_empty();
            if wall.note_message(&m.from, &m.to, &m.preview, Some(&at), arrived) > 0 {
                wall_mutated = true;
            }
            #[cfg(test)]
            self.delivered_messages.push((m, live));
        }

        {
            let (lock, cvar) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            let demand_changed = ctrl.want_fleet != want_fleet
                || ctrl.want_sessions != want_sessions
                || ctrl.want_work != want_work
                || ctrl.wanted_tab_slice != wanted_tab_slice
                || ctrl.visible_gen != self.visible_gen;
            ctrl.want_fleet = want_fleet;
            ctrl.want_sessions = want_sessions;
            ctrl.want_work = want_work;
            ctrl.wanted_tab_slice = wanted_tab_slice;
            ctrl.visible_gen = self.visible_gen;
            if demand_changed {
                ctrl.demand_seq = ctrl.demand_seq.wrapping_add(1);
            }
            let has_cmds = !outbound_cmds.is_empty();
            ctrl.commands.extend(outbound_cmds);
            if demand_changed || has_cmds {
                cvar.notify_one();
            }
        }

        self.views.generation() != gen_before || bus_changed || wall_mutated
    }

    /// Whether any mounted, unhidden terminal currently has an open Agent View card to draw (when
    /// single/group fullscreen is not active).
    pub fn has_open_views(&self, wall: &Wall) -> bool {
        if wall.fullscreen().active() {
            return false;
        }
        self.any_mounted_open_view(wall)
    }

    /// Stop the background worker and every transcript follower. The bus connection is closed
    /// first (which clears this wall's focus on the bus), so a write the worker has blocked on a
    /// wedged bus fails at once and joining the worker is immediate.
    pub fn shutdown(&mut self) {
        if let Some(bus) = &self.bus {
            bus.close();
        }
        {
            let (lock, cvar) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.stopped = true;
            ctrl.want_fleet = false;
            ctrl.want_sessions = false;
            // Dropping queued commands answers any waiting `wallctl` ("shutting down").
            ctrl.commands.clear();
            cvar.notify_all();
        }
        let followers: Vec<_> = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for f in &followers {
            f.stop();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.bus = None;
    }

    // ── Internal helpers ─────────────────────────────────────────────────────

    fn collect_termd_rows(&self, wall: &Wall) -> Vec<TermdTerminalStatus> {
        let mut by_id: BTreeMap<String, TermdTerminalStatus> = BTreeMap::new();
        for st in wall.termd().terminals() {
            let max_view = st.subscribers.iter().map(|s| s.view).max().unwrap_or(0);
            by_id.insert(
                st.id.clone(),
                TermdTerminalStatus {
                    id: st.id.clone(),
                    scrollback_rows: st.scrollback_rows,
                    view: max_view,
                    alt: st.alt,
                    pwd: st.pwd.clone().unwrap_or_default(),
                    cwd: st.cwd.clone(),
                    title: st.title.clone(),
                },
            );
        }
        for (id, live) in &self.live_meta {
            let entry = by_id
                .entry(id.clone())
                .or_insert_with(|| TermdTerminalStatus {
                    id: id.clone(),
                    ..TermdTerminalStatus::default()
                });
            entry.scrollback_rows = entry.scrollback_rows.max(live.scrollback_rows);
            entry.view = live.view;
            entry.alt |= live.alt_screen;
            if !live.pwd.is_empty() {
                entry.pwd.clone_from(&live.pwd);
            }
            if !live.title.is_empty() {
                entry.title.clone_from(&live.title);
            }
        }
        by_id.into_values().collect()
    }

    fn sync_store_into_views(&mut self, wall: &Wall) {
        let current = wall.store().agent_views();
        if *current == self.synced_store_views {
            // Also check if a previously unmounted terminal with `saved.open == true` just mounted!
            let newly_mounted_open = current.iter().any(|(id, saved)| {
                saved.open && wall.terminal(id).is_some() && !self.views.is_marked_open(id)
            });
            if !newly_mounted_open {
                return;
            }
        }

        let default_side = wall.config().agent_view_side;
        self.views.hydrate_from_store(wall.store(), default_side);

        let host = WallHostAdapter {
            wall,
            live_meta: &self.live_meta,
        };

        // Close any view that was previously open in `synced_store_views` and was removed or closed.
        let prev_ids: Vec<String> = self.synced_store_views.keys().cloned().collect();
        for id in prev_ids {
            let was_open = self.synced_store_views.get(&id).is_some_and(|s| s.open);
            let now_open = current.get(&id).is_some_and(|s| s.open);
            if was_open && !now_open && wall.terminal(&id).is_some() {
                let _ = self.views.set_open(&host, None, &id, "close", None);
            }
        }

        // Apply newly opened, side-changed, session-rebound, or filter-updated entries.
        for (id, saved) in current {
            if wall.terminal(id).is_none() {
                continue;
            }
            let prev = self.synced_store_views.get(id);
            if prev != Some(saved) || (saved.open && self.views.resolved_session_of(id).is_none()) {
                if prev.map(|p| &p.session) != Some(&saved.session) {
                    let _ = self.views.set_session(&host, None, id, &saved.session);
                }
                if saved.open {
                    let _ = self.views.set_open(
                        &host,
                        None,
                        id,
                        "open",
                        Some(agent_side_str(saved.side)),
                    );
                }
            }
        }

        self.synced_store_views = current.clone();
    }

    fn rebind_open_views(&mut self, wall: &Wall) {
        let host = WallHostAdapter {
            wall,
            live_meta: &self.live_meta,
        };
        let open_ids: Vec<(String, AgentSide)> = wall
            .store()
            .agent_views()
            .iter()
            .filter(|(id, st)| st.open && wall.terminal(id).is_some())
            .map(|(id, st)| (id.clone(), st.side))
            .collect();
        for (id, side) in open_ids {
            let _ = self
                .views
                .set_open(&host, None, &id, "open", Some(agent_side_str(side)));
        }
    }

    fn any_mounted_open_view(&self, wall: &Wall) -> bool {
        let host = WallHostAdapter {
            wall,
            live_meta: &self.live_meta,
        };
        wall.model()
            .order()
            .iter()
            .any(|id| self.views.is_open(&host, id))
    }

    /// Whether the wall shows a terminal the fleet feed speaks for (its title bar carries the
    /// agent's status): an agent's terminal by id (one rule, `names::agent_of_terminal_id`,
    /// local or another host's), one attached to an agent, or a local `agent` process. Without
    /// one, and with no fleet view open, the feed idles: on a busy hub, staying subscribed costs
    /// the wall about 6 wake-ups a second for data nothing shows (measured 2026-12-09).
    fn any_agent_terminal(&self, wall: &Wall) -> bool {
        for id in wall.model().order() {
            if wall_core::names::agent_of_terminal_id(id).is_some() {
                return true;
            }
            if wall.store().attached(id).is_some() {
                return true;
            }
            if let Some(st) = wall.termd().terminal(id) {
                let looks_like_agent = st.argv.iter().any(|arg| {
                    arg == "agent" || arg.ends_with("/agent") || arg.contains("wall-attach")
                });
                if looks_like_agent {
                    return true;
                }
            }
        }
        false
    }
}

impl Drop for WallAgents {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the wall says when the bus has started an agent: `new agent rev: started on hub
/// (idle)` from its `SpawnResponse`, or plainly `started` when the reply says less.
fn spawn_started_words(name: &str, reply: &str) -> String {
    match serde_json::from_str::<agent_wire::SpawnResponse>(reply) {
        Ok(r) => {
            let on = if r.host.is_empty() {
                String::new()
            } else {
                format!(" on {}", r.host)
            };
            let status = r
                .status
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            format!("new agent {name}: started{on}{status}")
        }
        Err(_) => format!("new agent {name}: started"),
    }
}

#[cfg(test)]
mod lib_tests {
    use super::DepartedReads;

    #[test]
    fn departed_reads_covers_host_is_case_insensitive() {
        let mut reads = DepartedReads::default();
        reads.hosts.insert("peer-mix".into());
        assert!(reads.covers_host("peer-mix"));
        assert!(reads.covers_host("Peer-Mix"));
        assert!(!reads.covers_host("peer-other"));
    }
}
