//! The `wall-agents-worker` thread: the commands and events between it and
//! [`WallAgents`], its shared control and feed state, [`WorkerState`] and its loop.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self};
use std::time::{Duration, Instant, SystemTime};

use agent_feed::{
    read_transcript_window, BusFollower, BusLine, Ended, FleetAgent, FleetHostError,
    FleetHostStatus, FleetMessage, FleetModel, FleetSnapshot, Follow, HostFilter, HostRead,
    ItemAnswer, ItemKind, ItemRead, LineFollower, ManagerAgentCli, SessionInfo, Slice,
    TranscriptWindow, View, ViewRead, WindowParams,
};
use wall_core::fleet::{AgentOffers, FleetPanelData, FleetWork};
use wall_core::router::CommandReply;

use super::exec::{format_action_control_reply, run_action_process, ActionExecMode};
use super::options::WallAgentsOptions;
use super::reads::{run_view_bounded, InFlightRead, ViewReadSpec};
use super::verbs::{validate_parsed_fleet_action, ActionValidationContext, ParsedFleetAction};
use super::{BusAgentChange, BusHostAlive};
#[cfg(not(test))]
use super::{MUTATION_ACTION_TIMEOUT, MUTATION_TERM_GRACE};

/// One-shot reply callback for deferred control-socket (`wallctl`) fleet verbs (`A2`).
///
/// Guarantees a waiting `wallctl` client receives a real `CommandReply` (never hangs or gets an
/// empty EOF), even if the command is dropped during wall shutdown before its thread runs.
pub(super) struct ControlReplyGuard {
    tx: Option<Box<dyn FnOnce(CommandReply) + Send>>,
}

impl std::fmt::Debug for ControlReplyGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlReplyGuard")
            .field("pending", &self.tx.is_some())
            .finish()
    }
}

impl ControlReplyGuard {
    pub(super) fn new(f: impl FnOnce(CommandReply) + Send + 'static) -> Self {
        Self {
            tx: Some(Box::new(f)),
        }
    }

    pub(super) fn send(mut self, reply: CommandReply) {
        if let Some(f) = self.tx.take() {
            f(reply);
        }
    }
}

impl Drop for ControlReplyGuard {
    fn drop(&mut self) {
        if let Some(f) = self.tx.take() {
            let msg = if std::thread::panicking() {
                "action thread panicked before replying"
            } else {
                "wall shutting down before action finished"
            };
            f(CommandReply::err(msg));
        }
    }
}

#[derive(Debug)]
pub(super) enum WorkerCmd {
    ListSessions {
        restart_follows: bool,
    },
    ReadSession {
        session_id: String,
        until: Option<i64>,
        tail_bytes: u64,
    },
    FollowSession {
        session_id: String,
        from_byte: Option<i64>,
    },
    UnfollowSession {
        session_id: String,
    },
    /// Run an already-validated `agent` action command (`wall.agent.*`, `wall.task.*`,
    /// `wall.decision.*`, `wall.friction.*`, `wall.fleet.*`) on a thread of its own, then
    /// refresh `refresh_slices` when active.
    RunAction {
        label: String,
        args: Vec<String>,
        refresh_slices: Vec<Slice>,
        prune_preview_days: Option<u32>,
        is_mutation: bool,
        reply: Option<ControlReplyGuard>,
    },
    /// When panels are closed (idle) or the verb's required slices are unloaded/stale, perform one
    /// bounded `manage view` read of just those slices (no bus follower), validate through
    /// `agent-manager-core::commands::*`, run the validated `agent` CLI command, and return to
    /// idle (zero background processes).
    RunActionOnDemand {
        parsed: Box<ParsedFleetAction>,
        reply: Option<ControlReplyGuard>,
    },
    /// Fetch full detail (`task show` / `decide show`) for an item selected in the Fleet panel.
    ReadItemDetail {
        kind: ItemKind,
        id: String,
    },
    /// Update the active host filter (`agent_hosts` change), calling `Model::set_hosts`,
    /// pruning removed hosts immediately, and restarting `events` / refreshing `manage view`.
    SetHostFilter(HostFilter),
}

#[derive(Debug)]
pub(super) enum WorkerEvent {
    Sessions {
        sessions: Vec<SessionInfo>,
        restart_follows: bool,
    },
    SessionsError(String),
    ReadResult {
        session_id: String,
        until: Option<i64>,
        result: Result<TranscriptWindow, String>,
    },
    FollowError {
        session_id: String,
        error: String,
    },
    /// A `WorkerCmd::RunAction` finished: `agent`'s own words, or its error.
    ActionFinished {
        label: String,
        result: Result<String, String>,
    },
    /// A UI-initiated `wall.fleet.prune <days> --dry-run --preview` finished: its bounded,
    /// capped stdout is quoted in the Fleet panel's confirmation dialog before real deletion.
    PruneDryRunFinished {
        days: u32,
        view: Option<Box<View>>,
        result: Result<String, String>,
    },
}

pub(super) enum WorkerMsg {
    BusLine(u64, BusLine),
    BusEnded(u64, Ended),
    /// Initial `manage view --local` probe used only when a non-`All` [`HostFilter`] needs to
    /// learn this machine's local host name before contacting remote peers.
    LocalProbeDone {
        read_id: u64,
        session_gen: u64,
        view_fresh_gen: u64,
        work_want_gen: u64,
        slices: Vec<Slice>,
        result: Result<View, String>,
    },
    FullReadDone {
        read_id: u64,
        session_gen: u64,
        view_fresh_gen: u64,
        work_want_gen: u64,
        read: ViewRead,
        result: Result<View, String>,
    },
    HostReadDone {
        read_id: u64,
        session_gen: u64,
        read: HostRead,
        result: Result<View, String>,
    },
    ItemReadDone {
        read_id: u64,
        session_gen: u64,
        read: ItemRead,
        result: Result<ItemAnswer, String>,
    },
    ActionDone {
        refresh_slices: Vec<Slice>,
    },
}

#[derive(Default)]
pub(super) struct WorkerControl {
    pub(super) stopped: bool,
    pub(super) want_fleet: bool,
    pub(super) want_sessions: bool,
    pub(super) want_work: bool,
    pub(super) wanted_tab_slice: Option<Slice>,
    pub(super) visible_gen: u64,
    pub(super) commands: VecDeque<WorkerCmd>,
    pub(super) internal: VecDeque<WorkerMsg>,
}

#[derive(Default)]
pub(super) struct WorkerInbox {
    pub(super) events: VecDeque<WorkerEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PublishedSnapBody {
    pub(super) host: Option<String>,
    pub(super) dirs: Vec<String>,
    pub(super) agents: Vec<FleetAgent>,
    pub(super) hosts: Vec<FleetHostStatus>,
    pub(super) unreachable_hosts: Vec<FleetHostError>,
}

#[derive(Default)]
pub(super) struct FeedState {
    pub(super) active: bool,
    pub(super) change_seq: u64,
    pub(super) session_gen: u64,
    pub(super) has_fresh_snapshot: bool,
    pub(super) snapshot: Option<FleetSnapshot>,
    pub(super) agent_offers: HashMap<(String, String), AgentOffers>,
    pub(super) work: FleetWork,
    pub(super) panel_data: FleetPanelData,
    /// Latest `agent-manager-core` [`View`] snapshot and health/slice flags, used to validate
    /// fleet action verbs through `agent-manager-core::commands::*` without blocking the worker.
    pub(super) view: Option<View>,
    pub(super) view_healthy: bool,
    pub(super) work_stale: bool,
    pub(super) loaded_slices: HashSet<Slice>,
    pub(super) error: Option<String>,
    pub(super) down_since: Option<SystemTime>,
    pub(super) pending_messages: Vec<(FleetMessage, bool)>,
    pub(super) pending_agent_changes: Vec<BusAgentChange>,
    pub(super) pending_host_alive: Vec<BusHostAlive>,
    pub(super) pending_bus_connected: bool,
    pub(super) pending_departed_reads: crate::DepartedReads,
    pub(super) in_flight_reads: usize,
    pub(super) follower_pid: Option<u32>,
    #[cfg(test)]
    pub(super) model_reads_busy: bool,
    #[cfg(test)]
    pub(super) observed_visible_gen: u64,
    #[cfg(test)]
    pub(super) handled_commands: u64,
}

enum WorkItem {
    Stop,
    Demand {
        want_fleet: bool,
        want_sessions: bool,
        want_work: bool,
        wanted_tab_slice: Option<Slice>,
        visible_gen: u64,
    },
    Internal(Box<WorkerMsg>),
    Command(WorkerCmd),
    Reconnect,
    RetryRead,
}

struct WorkerDoneGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = lock.lock().expect("worker done mutex poisoned");
        *done = true;
        cvar.notify_all();
    }
}

pub(super) struct WorkerState {
    pub(super) opts: WallAgentsOptions,
    pub(super) manager_cli: ManagerAgentCli,
    pub(super) control: Arc<(Mutex<WorkerControl>, Condvar)>,
    pub(super) inbox: Arc<Mutex<WorkerInbox>>,
    pub(super) feed_state: Arc<Mutex<FeedState>>,
    pub(super) followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>>,
    pub(super) shutdown_cancel: Arc<AtomicBool>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    pub(super) model: FleetModel,
    pub(super) follower: BusFollower,
    pub(super) next_read_id: u64,
    pub(super) in_flight_reads: Vec<InFlightRead>,
    pub(super) pending_detail_item: Option<(ItemKind, String)>,
    /// Sequence numbers of detached in-flight reads whose markers were already cleared in
    /// `model` during `stop_all_feeds`, so their late completion messages are ignored without
    /// clobbering a later session's `load_error`.
    pub(super) detached_read_seqs: HashSet<u64>,
    /// Cached `(host, name, created_at) -> model` for live agents so unloading `Slice::Sessions`
    /// when an Agent View closes never flips a live agent's model back to `None` or leaks a
    /// departed agent's model onto a new agent reusing the same name.
    pub(super) last_known_model: HashMap<(String, String, String), String>,
    /// Learned local host name (from `View::host` / `HostView::local`), used to build explicit
    /// `--hosts` lists that preserve `agent_hosts` semantics (this host + named peers).
    pub(super) local_host: Option<String>,
    /// True while a one-shot `manage view --local` probe is running to discover `local_host`
    /// before contacting remote peers under a non-`All` [`HostFilter`].
    pub(super) probing_local_host: bool,
    /// Fallback `--local` mode if a `LocalOnly` probe succeeded without reporting a host name.
    pub(super) local_only_view: bool,
    pub(super) active_want_fleet: bool,
    pub(super) active_want_sessions: bool,
    pub(super) active_want_work: bool,
    pub(super) active_tab_slice: Option<Slice>,
    pub(super) active_visible_gen: u64,
    pub(super) pending_visible_fresh: bool,
    pub(super) loaded_slices: HashSet<Slice>,
    /// Monotonic generation bumped on demand start, bus drops, and reconnects so a late
    /// pre-outage or mid-outage `manage view` read cannot clear `down_since` / mark
    /// `view_healthy = true` ahead of the post-reconnect refresh.
    pub(super) view_fresh_gen: u64,
    /// `true` only after a full `manage view` read issued at the current `view_fresh_gen` has
    /// succeeded without error.
    pub(super) view_fresh: bool,
    pub(super) work_known: bool,
    /// Monotonic generation bumped whenever work demand resets/re-wants or the bus drops,
    /// so a late pre-unwant read or partial refresh can never clear `work.stale` prematurely.
    pub(super) work_want_gen: u64,
    /// `true` only after a full `tasks+decisions` read issued at the current `work_want_gen`
    /// has succeeded without error.
    pub(super) work_fresh: bool,
    pub(super) session_gen: u64,
    pub(super) snap_gen: u64,
    pub(super) last_published_body: Option<PublishedSnapBody>,
    pub(super) last_published_offers: Option<HashMap<(String, String), AgentOffers>>,
    pub(super) last_published_work: Option<FleetWork>,
    pub(super) last_published_panel_data: Option<FleetPanelData>,
    pub(super) pending_unfiltered_changes: Vec<BusAgentChange>,
    pub(super) pending_unfiltered_alive: Vec<BusHostAlive>,
    pub(super) awaiting_bus_connected: bool,
    pub(super) reconnect_at: Option<Instant>,
    pub(super) reconnect_delay: Duration,
    pub(super) retry_read_at: Option<Instant>,
    pub(super) retry_read_delay: Duration,
    pub(super) cached_sessions: Vec<SessionInfo>,
    pub(super) last_sessions_shape: Option<String>,
    pub(super) ever_delivered_sessions: bool,
    pub(super) sessions_loaded: bool,
    pub(super) pending_restart_follows: bool,
}

impl WorkerState {
    pub(super) fn new(
        opts: WallAgentsOptions,
        control: Arc<(Mutex<WorkerControl>, Condvar)>,
        inbox: Arc<Mutex<WorkerInbox>>,
        feed_state: Arc<Mutex<FeedState>>,
        followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>>,
        shutdown_cancel: Arc<AtomicBool>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let manager_cli = opts.cli.to_manager_cli().with_departed(true);
        let initial_backoff = opts.initial_backoff.max(Duration::from_millis(10));
        let mut model = FleetModel::new();
        // Keep closed tasks and answered decisions in `model.task_lines`/`decision_lines` so
        // `select_task_line`/`select_decision_line` can fetch full item details for any item id
        // regardless of the Fleet panel's local show-closed/show-answered UI toggles.
        model.set_task_show_closed(true);
        model.set_decisions_show_answered(true);
        Self {
            opts,
            manager_cli,
            control,
            inbox,
            feed_state,
            followers,
            shutdown_cancel,
            wake,
            model,
            follower: BusFollower::new(),
            next_read_id: 0,
            in_flight_reads: Vec::new(),
            pending_detail_item: None,
            detached_read_seqs: HashSet::new(),
            last_known_model: HashMap::new(),
            local_host: None,
            probing_local_host: false,
            local_only_view: false,
            active_want_fleet: false,
            active_want_sessions: false,
            active_want_work: false,
            active_tab_slice: None,
            active_visible_gen: 0,
            pending_visible_fresh: false,
            loaded_slices: HashSet::new(),
            view_fresh_gen: 0,
            view_fresh: false,
            work_known: false,
            work_want_gen: 0,
            work_fresh: false,
            session_gen: 0,
            snap_gen: 0,
            last_published_body: None,
            last_published_offers: None,
            last_published_work: None,
            last_published_panel_data: None,
            pending_unfiltered_changes: Vec::new(),
            pending_unfiltered_alive: Vec::new(),
            awaiting_bus_connected: false,
            reconnect_at: None,
            reconnect_delay: initial_backoff,
            retry_read_at: None,
            retry_read_delay: initial_backoff,
            cached_sessions: Vec::new(),
            last_sessions_shape: None,
            ever_delivered_sessions: false,
            sessions_loaded: false,
            pending_restart_follows: false,
        }
    }

    pub(super) fn initial_backoff(&self) -> Duration {
        self.opts.initial_backoff.max(Duration::from_millis(10))
    }

    pub(super) fn max_backoff(&self) -> Duration {
        self.opts.max_backoff.max(self.initial_backoff())
    }

    pub(super) fn view_read_timeout(&self) -> Duration {
        self.opts.view_read_timeout.max(Duration::from_millis(50))
    }

    fn mutation_timeout(&self) -> Duration {
        #[cfg(test)]
        {
            self.opts.mutation_timeout.max(Duration::from_millis(50))
        }
        #[cfg(not(test))]
        {
            MUTATION_ACTION_TIMEOUT
        }
    }

    fn mutation_term_grace(&self) -> Duration {
        #[cfg(test)]
        {
            self.opts.mutation_term_grace
        }
        #[cfg(not(test))]
        {
            MUTATION_TERM_GRACE
        }
    }

    pub(super) fn handle_cmd(&mut self, cmd: WorkerCmd) {
        match cmd {
            WorkerCmd::ListSessions { restart_follows } => {
                self.pending_restart_follows |= restart_follows;
                if self.sessions_loaded {
                    if self.maybe_emit_sessions(true) {
                        (self.wake)();
                    }
                } else if self.active_want_fleet {
                    let eff = self.model.want_slice(Slice::Sessions);
                    self.dispatch_effect(eff);
                    self.sync_reads_state();
                }
            }
            WorkerCmd::ReadSession {
                session_id,
                until,
                tail_bytes,
            } => {
                let result = match self.resolve_session(&session_id) {
                    Ok(session) => read_transcript_window(
                        &self.opts.cli,
                        &session,
                        &WindowParams {
                            from: None,
                            until: until.and_then(|u| u64::try_from(u).ok()),
                            tail: Some(tail_bytes),
                        },
                    ),
                    Err(e) => Err(e),
                };
                self.inbox
                    .lock()
                    .expect("agents inbox mutex poisoned")
                    .events
                    .push_back(WorkerEvent::ReadResult {
                        session_id,
                        until,
                        result,
                    });
                (self.wake)();
            }
            WorkerCmd::FollowSession {
                session_id,
                from_byte,
            } => {
                let prev = self
                    .followers
                    .lock()
                    .expect("agents followers mutex poisoned")
                    .remove(&session_id);
                if let Some(old) = prev {
                    old.stop();
                }
                // Drop queued follows once sessions are no longer wanted (e.g. a `FollowSession`
                // enqueued right before hiding); restore's `restart_follows` re-arms live follows.
                if !self.active_want_sessions {
                    return;
                }
                match self.resolve_session(&session_id) {
                    Ok(session) => {
                        let wake_lines = Arc::clone(&self.wake);
                        let from_u64 = from_byte.and_then(|b| u64::try_from(b).ok());
                        let follower = Arc::new(LineFollower::start(
                            self.opts.cli.clone(),
                            session.path,
                            from_u64,
                            move || wake_lines(),
                        ));
                        self.followers
                            .lock()
                            .expect("agents followers mutex poisoned")
                            .insert(session_id, follower);
                    }
                    Err(e) => {
                        self.inbox
                            .lock()
                            .expect("agents inbox mutex poisoned")
                            .events
                            .push_back(WorkerEvent::FollowError {
                                session_id,
                                error: e,
                            });
                        (self.wake)();
                    }
                }
            }
            WorkerCmd::UnfollowSession { session_id } => {
                let prev = self
                    .followers
                    .lock()
                    .expect("agents followers mutex poisoned")
                    .remove(&session_id);
                if let Some(old) = prev {
                    old.stop();
                }
            }
            WorkerCmd::RunAction {
                label,
                args,
                refresh_slices,
                prune_preview_days,
                is_mutation,
                reply,
            } => {
                let cli = self.manager_cli.clone();
                let exec_mode = if is_mutation {
                    ActionExecMode::Mutation {
                        timeout: self.mutation_timeout(),
                        term_grace: self.mutation_term_grace(),
                    }
                } else {
                    ActionExecMode::BoundedRead {
                        timeout: self.view_read_timeout(),
                    }
                };
                let shutdown_cancel = Arc::clone(&self.shutdown_cancel);
                let inbox = Arc::clone(&self.inbox);
                let control = Arc::clone(&self.control);
                let wake = Arc::clone(&self.wake);
                let label_on_err = label.clone();
                let reply_slot = Arc::new(Mutex::new(reply));
                let reply_for_thread = Arc::clone(&reply_slot);
                let spawned = thread::Builder::new()
                    .name("wall-fleet-action".to_string())
                    .spawn(move || {
                        let result =
                            run_action_process(&cli, &args, &label, exec_mode, &shutdown_cancel);
                        if let Some(guard) = reply_for_thread.lock().unwrap().take() {
                            guard.send(format_action_control_reply(&label, &result));
                        }
                        let ok = result.is_ok();
                        let event = if let Some(days) = prune_preview_days {
                            WorkerEvent::PruneDryRunFinished {
                                days,
                                view: None,
                                result,
                            }
                        } else {
                            WorkerEvent::ActionFinished { label, result }
                        };
                        inbox
                            .lock()
                            .expect("agents inbox mutex poisoned")
                            .events
                            .push_back(event);
                        if ok && !refresh_slices.is_empty() {
                            let (lock, cvar) = &*control;
                            let mut ctrl =
                                lock.lock().expect("agents worker control mutex poisoned");
                            ctrl.internal
                                .push_back(WorkerMsg::ActionDone { refresh_slices });
                            cvar.notify_one();
                        }
                        wake();
                    });
                if let Err(err) = spawned {
                    let msg = format!("could not spawn action thread: {err}");
                    log::warn!("fleet action '{label_on_err}': {msg}");
                    if let Some(guard) = reply_slot.lock().unwrap().take() {
                        guard.send(CommandReply::err(format!("{label_on_err}: {msg}")));
                    }
                    let event = if let Some(days) = prune_preview_days {
                        WorkerEvent::PruneDryRunFinished {
                            days,
                            view: None,
                            result: Err(msg),
                        }
                    } else {
                        WorkerEvent::ActionFinished {
                            label: label_on_err,
                            result: Err(msg),
                        }
                    };
                    self.inbox
                        .lock()
                        .expect("agents inbox mutex poisoned")
                        .events
                        .push_back(event);
                    (self.wake)();
                }
            }
            WorkerCmd::RunActionOnDemand { parsed, reply } => {
                let cli = self.manager_cli.clone();
                let local_only = matches!(self.opts.host_filter, HostFilter::LocalOnly);
                let read_timeout = self.view_read_timeout();
                let mutation_timeout = self.mutation_timeout();
                let mutation_term_grace = self.mutation_term_grace();
                let shutdown_cancel = Arc::clone(&self.shutdown_cancel);
                let inbox = Arc::clone(&self.inbox);
                let control = Arc::clone(&self.control);
                let wake = Arc::clone(&self.wake);
                let fallback_label = parsed.human_label();
                let preview_days_on_err = parsed.prune_preview_days();
                let reply_slot = Arc::new(Mutex::new(reply));
                let reply_for_thread = Arc::clone(&reply_slot);
                let spawned = thread::Builder::new()
                    .name("wall-fleet-action".to_string())
                    .spawn(move || {
                        let no_cancel = AtomicBool::new(false);
                        let needed = parsed.needed_slices();
                        let spec = ViewReadSpec {
                            slices: &needed,
                            host: None,
                            fresh: true,
                            departed: cli.departed,
                            local_only,
                        };
                        let view = match run_view_bounded(
                            &cli,
                            &spec,
                            read_timeout,
                            &no_cancel,
                            &shutdown_cancel,
                        ) {
                            Ok(v) => v,
                            Err(err) => {
                                if let Some(guard) = reply_for_thread.lock().unwrap().take() {
                                    guard.send(CommandReply::err(err.clone()));
                                }
                                let event = if let Some(days) = parsed.prune_preview_days() {
                                    WorkerEvent::PruneDryRunFinished {
                                        days,
                                        view: None,
                                        result: Err(err),
                                    }
                                } else {
                                    WorkerEvent::ActionFinished {
                                        label: parsed.human_label(),
                                        result: Err(err),
                                    }
                                };
                                inbox
                                    .lock()
                                    .expect("agents inbox mutex poisoned")
                                    .events
                                    .push_back(event);
                                wake();
                                return;
                            }
                        };
                        let loaded_set: HashSet<Slice> = needed.iter().copied().collect();
                        let validation = ActionValidationContext {
                            view: Some(&view),
                            view_healthy: true,
                            work_stale: false,
                            loaded_slices: &loaded_set,
                        };
                        let built = match validate_parsed_fleet_action(&parsed, &validation) {
                            Ok(b) => b,
                            Err(err) => {
                                if let Some(guard) = reply_for_thread.lock().unwrap().take() {
                                    guard.send(CommandReply::err(err.clone()));
                                }
                                let event = if let Some(days) = parsed.prune_preview_days() {
                                    WorkerEvent::PruneDryRunFinished {
                                        days,
                                        view: Some(Box::new(view)),
                                        result: Err(err),
                                    }
                                } else {
                                    WorkerEvent::ActionFinished {
                                        label: parsed.human_label(),
                                        result: Err(err),
                                    }
                                };
                                inbox
                                    .lock()
                                    .expect("agents inbox mutex poisoned")
                                    .events
                                    .push_back(event);
                                wake();
                                return;
                            }
                        };
                        let exec_mode = if built.is_mutation {
                            ActionExecMode::Mutation {
                                timeout: mutation_timeout,
                                term_grace: mutation_term_grace,
                            }
                        } else {
                            ActionExecMode::BoundedRead {
                                timeout: read_timeout,
                            }
                        };
                        let result = run_action_process(
                            &cli,
                            &built.cli_args,
                            &built.label,
                            exec_mode,
                            &shutdown_cancel,
                        );
                        if let Some(guard) = reply_for_thread.lock().unwrap().take() {
                            guard.send(format_action_control_reply(&built.label, &result));
                        }
                        let ok = result.is_ok();
                        let event = if let Some(days) = built.prune_preview_days {
                            WorkerEvent::PruneDryRunFinished {
                                days,
                                view: Some(Box::new(view)),
                                result,
                            }
                        } else {
                            WorkerEvent::ActionFinished {
                                label: built.label,
                                result,
                            }
                        };
                        inbox
                            .lock()
                            .expect("agents inbox mutex poisoned")
                            .events
                            .push_back(event);
                        if ok && !built.refresh_slices.is_empty() {
                            let (lock, cvar) = &*control;
                            let mut ctrl =
                                lock.lock().expect("agents worker control mutex poisoned");
                            ctrl.internal.push_back(WorkerMsg::ActionDone {
                                refresh_slices: built.refresh_slices,
                            });
                            cvar.notify_one();
                        }
                        wake();
                    });
                if let Err(err) = spawned {
                    let msg = format!("could not spawn action thread: {err}");
                    log::warn!("fleet action '{fallback_label}': {msg}");
                    if let Some(guard) = reply_slot.lock().unwrap().take() {
                        guard.send(CommandReply::err(format!("{fallback_label}: {msg}")));
                    }
                    let event = if let Some(days) = preview_days_on_err {
                        WorkerEvent::PruneDryRunFinished {
                            days,
                            view: None,
                            result: Err(msg),
                        }
                    } else {
                        WorkerEvent::ActionFinished {
                            label: fallback_label,
                            result: Err(msg),
                        }
                    };
                    self.inbox
                        .lock()
                        .expect("agents inbox mutex poisoned")
                        .events
                        .push_back(event);
                    (self.wake)();
                }
            }
            WorkerCmd::ReadItemDetail { kind, id } => {
                self.request_item_detail(kind, &id);
            }
            WorkerCmd::SetHostFilter(filter) => {
                if self.opts.host_filter == filter {
                    return;
                }
                self.opts.host_filter = filter;
                if !self.active_want_fleet {
                    if let Some(cli_hosts) = self
                        .opts
                        .host_filter
                        .resolve_cli_hosts(self.local_host.as_deref())
                    {
                        self.local_only_view = false;
                        self.manager_cli.hosts.clone_from(&cli_hosts);
                        let _ = self.model.set_hosts(cli_hosts);
                    }
                    return;
                }
                if let Some(cli_hosts) = self
                    .opts
                    .host_filter
                    .resolve_cli_hosts(self.local_host.as_deref())
                {
                    let was_not_following = self.probing_local_host
                        || !self.model.follow
                        || !self.follower.is_running();
                    self.probing_local_host = false;
                    self.local_only_view = false;
                    self.retry_read_at = None;
                    self.retry_read_delay = self.initial_backoff();
                    self.manager_cli.hosts.clone_from(&cli_hosts);
                    if was_not_following {
                        // Leaving a local-host probe (or failed probe) for a resolved filter (e.g.
                        // `HostFilter::All`): start following cleanly instead of stalling with
                        // `model.follow == false`.
                        self.reconnect_at = None;
                        self.reconnect_delay = self.initial_backoff();
                        self.awaiting_bus_connected = false;
                        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                        self.view_fresh = false;
                        let _ = self.model.set_hosts(cli_hosts);
                        let eff = self.model.start_follow();
                        if let Err(why) = self.start_bus_stream() {
                            self.model.following = Follow::Ended(why.clone());
                            self.awaiting_bus_connected = true;
                            self.record_bus_outage(why);
                            self.schedule_reconnect();
                        }
                        self.dispatch_effect(eff);
                        self.sync_reads_state();
                    } else {
                        let eff = self.model.set_hosts(cli_hosts);
                        self.dispatch_effect(eff);
                        self.sync_reads_state();
                        if self.model.has_view && self.publish_snapshot(false) {
                            (self.wake)();
                        }
                    }
                } else {
                    self.follower.stop_follow();
                    self.model.stop_follow();
                    self.reconnect_at = None;
                    self.retry_read_at = None;
                    self.awaiting_bus_connected = false;
                    self.feed_state
                        .lock()
                        .expect("feed state mutex poisoned")
                        .follower_pid = None;
                    self.local_only_view = matches!(self.opts.host_filter, HostFilter::LocalOnly);
                    self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
                    self.view_fresh = false;
                    if !self.probing_local_host {
                        self.probing_local_host = true;
                        self.spawn_local_probe();
                    }
                    self.sync_reads_state();
                }
            }
        }
    }

    fn next_work(&mut self) -> WorkItem {
        let (lock, cvar) = &*self.control;
        let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
        loop {
            if ctrl.stopped {
                return WorkItem::Stop;
            }
            if ctrl.want_fleet != self.active_want_fleet
                || ctrl.want_sessions != self.active_want_sessions
                || ctrl.want_work != self.active_want_work
                || ctrl.wanted_tab_slice != self.active_tab_slice
                || ctrl.visible_gen != self.active_visible_gen
            {
                return WorkItem::Demand {
                    want_fleet: ctrl.want_fleet,
                    want_sessions: ctrl.want_sessions,
                    want_work: ctrl.want_work,
                    wanted_tab_slice: ctrl.wanted_tab_slice,
                    visible_gen: ctrl.visible_gen,
                };
            }
            if let Some(msg) = ctrl.internal.pop_front() {
                return WorkItem::Internal(Box::new(msg));
            }
            if let Some(cmd) = ctrl.commands.pop_front() {
                return WorkItem::Command(cmd);
            }
            if !self.active_want_fleet {
                self.reconnect_at = None;
                self.retry_read_at = None;
            }
            let next_timer = match (self.reconnect_at, self.retry_read_at) {
                (Some(a), Some(b)) => Some(if a <= b { (a, true) } else { (b, false) }),
                (Some(a), None) => Some((a, true)),
                (None, Some(b)) => Some((b, false)),
                (None, None) => None,
            };
            if let Some((due, is_reconnect)) = next_timer {
                let now = Instant::now();
                if now >= due {
                    if is_reconnect {
                        self.reconnect_at = None;
                        return WorkItem::Reconnect;
                    }
                    self.retry_read_at = None;
                    return WorkItem::RetryRead;
                }
                let wait_for = due.saturating_duration_since(now);
                let (next_ctrl, _) = cvar
                    .wait_timeout(ctrl, wait_for)
                    .expect("agents worker control condvar poisoned");
                ctrl = next_ctrl;
                continue;
            }
            ctrl = cvar
                .wait(ctrl)
                .expect("agents worker control condvar poisoned");
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker entrypoint receives the shared coordination handles created by WallAgents::with_options"
)]
pub(super) fn run_agents_worker(
    opts: WallAgentsOptions,
    control: Arc<(Mutex<WorkerControl>, Condvar)>,
    inbox: Arc<Mutex<WorkerInbox>>,
    feed_state: Arc<Mutex<FeedState>>,
    followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>>,
    shutdown_cancel: Arc<AtomicBool>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let _done_guard = WorkerDoneGuard(worker_done);
    let mut state = WorkerState::new(
        opts,
        control,
        inbox,
        feed_state,
        followers,
        shutdown_cancel,
        wake,
    );
    loop {
        match state.next_work() {
            WorkItem::Stop => {
                state.stop_all_feeds(false, true);
                break;
            }
            WorkItem::Demand {
                want_fleet,
                want_sessions,
                want_work,
                wanted_tab_slice,
                visible_gen,
            } => {
                state.handle_demand(
                    want_fleet,
                    want_sessions,
                    want_work,
                    wanted_tab_slice,
                    visible_gen,
                );
                #[cfg(test)]
                {
                    state
                        .feed_state
                        .lock()
                        .expect("feed state mutex poisoned")
                        .observed_visible_gen = visible_gen;
                }
            }
            WorkItem::Internal(msg) => state.handle_internal(*msg),
            WorkItem::Command(cmd) => {
                state.handle_cmd(cmd);
                #[cfg(test)]
                {
                    let mut st = state.feed_state.lock().expect("feed state mutex poisoned");
                    st.handled_commands = st.handled_commands.wrapping_add(1);
                }
            }
            WorkItem::Reconnect => state.handle_reconnect(),
            WorkItem::RetryRead => state.handle_retry_read(),
        }
    }
}
