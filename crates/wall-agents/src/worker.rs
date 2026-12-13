//! The `wall-agents-worker` thread: the commands and events between it and [`WallAgents`],
//! its shared control and feed state, [`WorkerState`] and its loop.
//!
//! The worker is the single writer of the wall's fleet state. Its only I/O is requests on the
//! bus's `control.sock` ([`ControlClient`]) and the transcript followers it starts. It sleeps on
//! one condvar with no timeout, woken by the window (demand, commands) or by the control client
//! (replies, events, up/down): zero timers, zero polling, zero subprocesses.
//!
//! [`WallAgents`]: crate::WallAgents

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::SystemTime;

use agent_manager_core::follow::{HostRead, ItemAnswer, ItemKind, ItemRead, ViewRead};
use agent_manager_core::{Model as FleetModel, Slice, View};
use agent_wire::{
    ControlHelloData, ControlOp, ControlResponse, TranscriptRequest, TranscriptResponse,
};
use chrono::Utc;
use wall_core::agent_view::AgentSession;
use wall_core::bus::AgentsSnapshot;
use wall_core::fleet::{FleetPanelData, FleetWork};
use wall_core::router::CommandReply;

use crate::control::{ControlClient, ControlNote};
use crate::hosts::HostFilter;
use crate::options::WallAgentsOptions;
use crate::transcripts::{FollowTarget, TranscriptFollower};
use crate::verbs::{
    validate_parsed_fleet_action, ActionValidationContext, BuiltFleetAction, ParsedFleetAction,
};
use crate::{BusAgentChange, BusHostAlive, DepartedReads};
use agent_wire::{ManageRequest, ManageViewRequest, OP_VIEW};

/// The bus RPC op for transcript pages.
const RPC_TRANSCRIPT: &str = "transcript";

/// Most `rpc`s in flight on the connection at once: the bus answers the 17th concurrent one with
/// `busy` (its per-connection cap is 16), so the rest wait here, in order.
const MAX_RPC_IN_FLIGHT: usize = 12;

/// Bus events the worker may have queued before it is too far behind to catch up one by one:
/// past this they are dropped and it reads every wanted slice afresh (as on a new subscription).
pub(crate) const MAX_QUEUED_EVENTS: usize = 2048;

/// Queues a bus note for the worker. Events beyond [`MAX_QUEUED_EVENTS`] mean the worker is too
/// far behind to catch up one by one: they are all dropped and it reads afresh instead
/// (`events_dropped`), rather than holding an unbounded backlog. Replies and up/down are kept.
pub(crate) fn queue_note(ctrl: &mut WorkerControl, note: ControlNote) {
    if !matches!(note, ControlNote::Event(_)) {
        ctrl.notes.push_back(note);
        return;
    }
    if ctrl.queued_events >= MAX_QUEUED_EVENTS {
        ctrl.notes.retain(|n| !matches!(n, ControlNote::Event(_)));
        ctrl.queued_events = 0;
        ctrl.events_dropped = true;
        return;
    }
    ctrl.queued_events += 1;
    ctrl.notes.push_back(note);
}

/// One-shot reply callback for deferred control-socket (`wallctl`) fleet verbs (`A2`).
///
/// Guarantees a waiting `wallctl` client receives a real `CommandReply` (never hangs or gets an
/// empty EOF), even if the command is dropped during wall shutdown before it ran.
pub(crate) struct ControlReplyGuard {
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
    pub(crate) fn new(f: impl FnOnce(CommandReply) + Send + 'static) -> Self {
        Self {
            tx: Some(Box::new(f)),
        }
    }

    pub(crate) fn send(mut self, reply: CommandReply) {
        if let Some(f) = self.tx.take() {
            f(reply);
        }
    }
}

impl Drop for ControlReplyGuard {
    fn drop(&mut self) {
        if let Some(f) = self.tx.take() {
            f(CommandReply::err(
                "wall shutting down before the action finished",
            ));
        }
    }
}

#[derive(Debug)]
pub(crate) enum WorkerCmd {
    ListSessions {
        restart_follows: bool,
    },
    ReadSession {
        session_id: String,
        until: Option<i64>,
        tail_bytes: u64,
        session_token: Option<String>,
    },
    FollowSession {
        session_id: String,
        from_byte: Option<i64>,
        from_seq: Option<i64>,
        session_token: Option<String>,
    },
    UnfollowSession {
        session_id: String,
    },
    /// Run a fleet action: `built` when the window validated it against a current view, else
    /// read the slices it needs first, validate, then run it.
    RunAction {
        parsed: Box<ParsedFleetAction>,
        built: Option<Box<BuiltFleetAction>>,
        reply: Option<ControlReplyGuard>,
    },
    /// Run an action the window built from a typed request (a spawn), with no verb behind it.
    RunBuilt {
        built: Box<BuiltFleetAction>,
    },
    /// Fetch full detail (`task show`) for an item selected in the Fleet panel.
    ReadItemDetail {
        kind: ItemKind,
        id: String,
    },
    /// Update the active host filter (`agent_hosts` change).
    SetHostFilter(HostFilter),
    /// The window's focus to publish (`None` clears), and whether to send it even if unchanged
    /// (a retry). Sent from here so a wedged bus never blocks the window thread.
    Focus {
        want: Option<wall_core::focus_publish::FocusRecord>,
        resend: bool,
    },
}

/// One page of a transcript: its session and events, as Agent View frames.
#[derive(Debug)]
pub(crate) struct TranscriptPage {
    pub(crate) frames: Vec<wall_core::agent_views::AgentStreamFrame>,
    pub(crate) size: u64,
    pub(crate) cursors: wall_core::agent_views::PageCursors,
}

#[derive(Debug)]
pub(crate) enum WorkerEvent {
    Sessions {
        sessions: Vec<AgentSession>,
        restart_follows: bool,
    },
    SessionsError(String),
    ReadResult {
        session_id: String,
        until: Option<i64>,
        result: Result<TranscriptPage, String>,
    },
    FollowError {
        session_id: String,
        error: String,
    },
    /// A fleet action finished: the bus's words, or its error.
    ActionFinished {
        label: String,
        result: Result<String, String>,
        /// The agent a spawn asked for (name, host).
        spawn_of: Option<(String, String)>,
    },
    /// A UI-initiated `wall.fleet.prune <days> --dry-run --preview` finished: its output is quoted
    /// in the Fleet panel's confirmation dialog before real deletion.
    PruneDryRunFinished {
        days: u32,
        view: Option<Box<View>>,
        result: Result<String, String>,
    },
}

#[derive(Default)]
pub(crate) struct WorkerControl {
    pub(crate) stopped: bool,
    pub(crate) want_fleet: bool,
    pub(crate) want_sessions: bool,
    pub(crate) want_work: bool,
    pub(crate) wanted_tab_slice: Option<Slice>,
    pub(crate) visible_gen: u64,
    /// Bumped by the window on every demand change, so a test can tell the worker has seen it.
    pub(crate) demand_seq: u64,
    pub(crate) commands: VecDeque<WorkerCmd>,
    /// What the bus's control client said, in order.
    pub(crate) notes: VecDeque<ControlNote>,
    /// `ControlNote::Event`s in `notes` (bounded by [`MAX_QUEUED_EVENTS`]).
    pub(crate) queued_events: usize,
    /// Events were dropped from `notes` for being too many: the worker reads afresh.
    pub(crate) events_dropped: bool,
}

#[derive(Default)]
pub(crate) struct WorkerInbox {
    pub(crate) events: VecDeque<WorkerEvent>,
}

/// What the worker publishes to the window.
#[derive(Default)]
pub(crate) struct FeedState {
    pub(crate) active: bool,
    pub(crate) change_seq: u64,
    pub(crate) session_gen: u64,
    pub(crate) has_fresh_snapshot: bool,
    /// The fleet as the wall shows it (offers included; `work` is the window's to set).
    pub(crate) snapshot: Option<AgentsSnapshot>,
    pub(crate) work: FleetWork,
    pub(crate) panel_data: FleetPanelData,
    /// The model's view and health, for validating fleet verbs on the window thread.
    pub(crate) view: Option<View>,
    pub(crate) view_healthy: bool,
    pub(crate) work_stale: bool,
    pub(crate) loaded_slices: HashSet<Slice>,
    pub(crate) error: Option<String>,
    pub(crate) down_since: Option<SystemTime>,
    pub(crate) pending_messages: Vec<(agent_manager_core::MessageLine, bool)>,
    pub(crate) pending_agent_changes: Vec<BusAgentChange>,
    pub(crate) pending_host_alive: Vec<BusHostAlive>,
    pub(crate) pending_bus_connected: bool,
    pub(crate) pending_departed_reads: DepartedReads,
    /// Fleet reads awaiting the bus's answer.
    pub(crate) in_flight_reads: usize,
    #[cfg(test)]
    pub(crate) model_reads_busy: bool,
    #[cfg(test)]
    pub(crate) observed_visible_gen: u64,
    #[cfg(test)]
    pub(crate) handled_commands: u64,
    /// Bus notes (events, replies, up/down) the worker has finished handling.
    #[cfg(test)]
    pub(crate) handled_notes: u64,
    /// The last `WorkerControl::demand_seq` the worker handled.
    #[cfg(test)]
    pub(crate) handled_demand_seq: u64,
}

/// A request awaiting the bus's answer, by what to do with it.
pub(crate) enum Pending {
    Full {
        read: ViewRead,
        view_fresh_gen: u64,
        work_want_gen: u64,
    },
    Host {
        read: HostRead,
    },
    Item {
        read: ItemRead,
    },
    Transcript {
        session_id: String,
        until: Option<i64>,
    },
    /// An on-demand read of the slices an action needs, to validate it against.
    ActionView {
        parsed: Box<ParsedFleetAction>,
        slices: Vec<Slice>,
        reply: Option<ControlReplyGuard>,
    },
    Action {
        label: String,
        refresh_slices: Vec<Slice>,
        prune_preview_days: Option<u32>,
        view: Option<Box<View>>,
        reply: Option<ControlReplyGuard>,
        spawn_of: Option<(String, String)>,
    },
}

impl Pending {
    fn is_fleet_read(&self) -> bool {
        matches!(
            self,
            Self::Full { .. } | Self::Host { .. } | Self::Item { .. } | Self::ActionView { .. }
        )
    }
}

pub(crate) type Followers = Arc<Mutex<HashMap<String, Arc<TranscriptFollower>>>>;

pub(crate) struct WorkerState {
    pub(crate) opts: WallAgentsOptions,
    pub(crate) bus: Option<Arc<ControlClient>>,
    pub(crate) control: Arc<(Mutex<WorkerControl>, Condvar)>,
    pub(crate) inbox: Arc<Mutex<WorkerInbox>>,
    pub(crate) feed_state: Arc<Mutex<FeedState>>,
    pub(crate) followers: Followers,
    pub(crate) wake: Arc<dyn Fn() + Send + Sync>,
    pub(crate) model: FleetModel,
    /// The bus's `hello` while connected.
    pub(crate) hello: Option<ControlHelloData>,
    /// The last read of the practice slice failed, and why (cleared by the next that succeeds):
    /// the model keeps what it showed, so the panel says it may be out of date. One value for
    /// the whole worker, not one per host: only the store host serves the practice slice.
    pub(crate) practice_read_error: Option<String>,
    /// The bus's local host name, kept across outages.
    pub(crate) local_host: String,
    pub(crate) pending: HashMap<u64, Pending>,
    /// Requests over [`MAX_RPC_IN_FLIGHT`], sent as answers free room.
    pub(crate) deferred: VecDeque<(String, String, serde_json::Value, Pending)>,
    pub(crate) pending_detail_item: Option<(ItemKind, String)>,
    pub(crate) active_want_fleet: bool,
    pub(crate) active_want_sessions: bool,
    pub(crate) active_want_work: bool,
    pub(crate) active_tab_slice: Option<Slice>,
    pub(crate) active_visible_gen: u64,
    /// The last `WorkerControl::demand_seq` handled.
    pub(crate) active_demand_seq: u64,
    pub(crate) loaded_slices: HashSet<Slice>,
    /// Bumped on activation and on every outage, so a read issued before either can't mark the
    /// view fresh.
    pub(crate) view_fresh_gen: u64,
    /// A whole-view read issued at the current `view_fresh_gen` succeeded.
    pub(crate) view_fresh: bool,
    pub(crate) work_known: bool,
    /// Bumped whenever work demand resets or the bus drops, so a late read can't clear
    /// `work.stale` early.
    pub(crate) work_want_gen: u64,
    pub(crate) work_fresh: bool,
    pub(crate) session_gen: u64,
    pub(crate) snap_gen: u64,
    pub(crate) last_published_snapshot: Option<AgentsSnapshot>,
    pub(crate) last_published_work: Option<FleetWork>,
    pub(crate) last_published_panel_data: Option<FleetPanelData>,
    pub(crate) last_sessions: Option<Vec<AgentSession>>,
    pub(crate) sessions_loaded: bool,
    pub(crate) pending_restart_follows: bool,
    /// A `changed{tasks}` event arrived while a full read was already in flight and
    /// `Slice::Friction` was wanted; drained in `after_full_read` once `reads.full` clears.
    pub(crate) pending_friction_refresh: bool,
}

impl WorkerState {
    pub(crate) fn new(
        opts: WallAgentsOptions,
        bus: Option<Arc<ControlClient>>,
        control: Arc<(Mutex<WorkerControl>, Condvar)>,
        inbox: Arc<Mutex<WorkerInbox>>,
        feed_state: Arc<Mutex<FeedState>>,
        followers: Followers,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut model = FleetModel::new();
        // Keep closed tasks in the model's lines so any task's detail can be fetched whatever
        // the Fleet panel's show-closed toggle says.
        model.set_task_show_closed(true);
        Self {
            opts,
            bus,
            control,
            inbox,
            feed_state,
            followers,
            wake,
            model,
            hello: None,
            practice_read_error: None,
            local_host: String::new(),
            pending: HashMap::new(),
            deferred: VecDeque::new(),
            pending_detail_item: None,
            active_want_fleet: false,
            active_want_sessions: false,
            active_want_work: false,
            active_tab_slice: None,
            active_visible_gen: 0,
            active_demand_seq: 0,
            loaded_slices: HashSet::new(),
            view_fresh_gen: 0,
            view_fresh: false,
            work_known: false,
            work_want_gen: 0,
            work_fresh: false,
            session_gen: 0,
            snap_gen: 0,
            last_published_snapshot: None,
            last_published_work: None,
            last_published_panel_data: None,
            last_sessions: None,
            sessions_loaded: false,
            pending_restart_follows: false,
            pending_friction_refresh: false,
        }
    }

    pub(crate) fn push_event(&self, ev: WorkerEvent) {
        self.inbox
            .lock()
            .expect("agents inbox mutex poisoned")
            .events
            .push_back(ev);
        (self.wake)();
    }

    // ── Requests ─────────────────────────────────────────────────────────────

    /// Sends one `rpc` to the bus (or queues it while [`MAX_RPC_IN_FLIGHT`] are out); an
    /// immediate failure (bus down) completes `pending` with it.
    pub(crate) fn request(
        &mut self,
        target: &str,
        rpc: &str,
        payload: serde_json::Value,
        pending: Pending,
    ) {
        if self.pending.len() >= MAX_RPC_IN_FLIGHT {
            self.deferred
                .push_back((target.to_string(), rpc.to_string(), payload, pending));
            self.sync_reads_state();
            return;
        }
        let sent = match self.bus.as_ref() {
            Some(bus) => bus.request(ControlOp::Rpc {
                target: target.to_string(),
                rpc: rpc.to_string(),
                payload: Some(payload),
            }),
            None => Err("this wall has no bus connection (no control.sock)".to_string()),
        };
        match sent {
            Ok(id) => {
                self.pending.insert(id, pending);
                self.sync_reads_state();
            }
            Err(e) => self.complete(pending, Err(e)),
        }
    }

    /// The `view` payload for `slices` of `hosts` (empty: what the host filter follows).
    pub(crate) fn view_payload(
        &self,
        slices: &[Slice],
        fresh: bool,
        departed: bool,
        hosts: Option<Vec<String>>,
    ) -> serde_json::Value {
        let hosts = hosts.unwrap_or_else(|| self.opts.host_filter.hosts(&self.local_host));
        let req = ManageViewRequest {
            manage: ManageRequest {
                only: slices.to_vec(),
                fresh,
                departed,
                departed_limit: if departed {
                    agent_wire::DEPARTED_LIMIT as i64
                } else {
                    0
                },
                ..ManageRequest::default()
            },
            hosts,
            local: false,
        };
        serde_json::to_value(req).unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn fleet_reads_in_flight(&self) -> usize {
        self.pending.values().filter(|p| p.is_fleet_read()).count()
            + self.deferred.iter().filter(|d| d.3.is_fleet_read()).count()
    }

    /// Sends queued requests while there is room.
    fn send_deferred(&mut self) {
        while self.pending.len() < MAX_RPC_IN_FLIGHT {
            let Some((target, rpc, payload, pending)) = self.deferred.pop_front() else {
                break;
            };
            self.request(&target, &rpc, payload, pending);
        }
    }

    pub(crate) fn sync_reads_state(&self) {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        state.in_flight_reads = self.fleet_reads_in_flight();
        #[cfg(test)]
        {
            state.model_reads_busy = self.model.reads.busy();
        }
    }

    fn handle_reply(&mut self, resp: ControlResponse) {
        let Some(pending) = self.pending.remove(&resp.id) else {
            return;
        };
        let result = if resp.ok {
            Ok(resp.data.map(|d| d.get().to_string()).unwrap_or_default())
        } else {
            Err(resp.error)
        };
        self.complete(pending, result);
        self.send_deferred();
    }

    /// Applies one answer (`Ok` raw JSON data, or the error).
    fn complete(&mut self, pending: Pending, result: Result<String, String>) {
        fn parse<T: serde::de::DeserializeOwned>(r: Result<String, String>) -> Result<T, String> {
            let raw = r?;
            serde_json::from_str(&raw).map_err(|e| format!("the bus's answer didn't parse: {e}"))
        }
        match pending {
            Pending::Full {
                read,
                view_fresh_gen,
                work_want_gen,
            } => self.full_read_done(read, parse(result), view_fresh_gen, work_want_gen),
            Pending::Host { read } => self.host_read_done(read, parse(result)),
            Pending::Item { read } => {
                let answer = parse::<agent_wire::TaskReply>(result).and_then(|r| read.answer(r));
                self.item_read_done(read, answer);
            }
            Pending::Transcript { session_id, until } => {
                let page = parse::<TranscriptResponse>(result).map(|r| {
                    let mut frames = vec![wall_core::agent_views::AgentStreamFrame::Session(
                        crate::projection::transcript_session(&r.session),
                    )];
                    frames.extend(crate::projection::event_frames(
                        &r.events,
                        &format!("transcript {session_id}"),
                    ));
                    TranscriptPage {
                        size: u64::try_from(r.size).unwrap_or(0),
                        frames,
                        // `-1` is the wire's "none": the view then derives the position from
                        // the events (also what a bus that predates these cursors gets).
                        cursors: wall_core::agent_views::PageCursors {
                            first_at: (r.first_at >= 0).then_some(r.first_at),
                            has_earlier: (r.first_at >= 0).then_some(r.has_earlier),
                            next_from: (r.next_from >= 0).then_some(r.next_from),
                            next_seq: (r.next_from >= 0).then_some(r.next_seq),
                            session_token: Some(r.session_token),
                            session_changed: r.session_changed,
                        },
                    }
                });
                self.push_event(WorkerEvent::ReadResult {
                    session_id,
                    until,
                    result: page,
                });
            }
            Pending::ActionView {
                parsed,
                slices,
                reply,
            } => {
                self.sync_reads_state();
                match parse::<View>(result) {
                    Ok(view) => self.run_validated_on(view, &slices, parsed, reply),
                    Err(err) => self.action_failed(&parsed, None, err, reply),
                }
            }
            Pending::Action {
                label,
                refresh_slices,
                prune_preview_days,
                view,
                reply,
                spawn_of,
            } => {
                let words = result.map(|raw| action_words(&raw));
                if let Some(guard) = reply {
                    guard.send(action_reply(&label, &words));
                }
                let ok = words.is_ok();
                self.push_event(match prune_preview_days {
                    Some(days) => WorkerEvent::PruneDryRunFinished {
                        days,
                        view,
                        result: words,
                    },
                    None => WorkerEvent::ActionFinished {
                        label,
                        result: words,
                        spawn_of,
                    },
                });
                // A refused practice write (`conflict:`, `dirty:`, `branch:`, `check:`) most
                // often means the store moved: read it again, so an open draft sees the file it
                // collided with (Reload / Keep mine) instead of retrying the stale base.
                if ok || refresh_slices.contains(&Slice::Practice) {
                    self.refresh_after_action(refresh_slices);
                }
            }
        }
    }

    // ── Actions ──────────────────────────────────────────────────────────────

    fn run_action(
        &mut self,
        built: BuiltFleetAction,
        view: Option<Box<View>>,
        reply: Option<ControlReplyGuard>,
    ) {
        match built.action.to_rpc() {
            Ok(rpc) => self.request(
                rpc.target.as_str(),
                rpc.op,
                rpc.payload,
                Pending::Action {
                    label: built.label,
                    refresh_slices: built.refresh_slices,
                    prune_preview_days: built.prune_preview_days,
                    view,
                    reply,
                    spawn_of: built.spawn_of,
                },
            ),
            Err(err) => {
                let err = err.to_string();
                if let Some(guard) = reply {
                    guard.send(CommandReply::err(format!("{}: {err}", built.label)));
                }
                self.push_event(match built.prune_preview_days {
                    Some(days) => WorkerEvent::PruneDryRunFinished {
                        days,
                        view,
                        result: Err(err),
                    },
                    None => WorkerEvent::ActionFinished {
                        label: built.label,
                        result: Err(err),
                        spawn_of: built.spawn_of,
                    },
                });
            }
        }
    }

    fn run_validated_on(
        &mut self,
        view: View,
        slices: &[Slice],
        parsed: Box<ParsedFleetAction>,
        reply: Option<ControlReplyGuard>,
    ) {
        let loaded: HashSet<Slice> = slices.iter().copied().collect();
        let ctx = ActionValidationContext {
            view: Some(&view),
            view_healthy: true,
            work_stale: false,
            loaded_slices: &loaded,
        };
        match validate_parsed_fleet_action(&parsed, &ctx) {
            Ok(built) => self.run_action(built, Some(Box::new(view)), reply),
            Err(err) => self.action_failed(&parsed, Some(Box::new(view)), err, reply),
        }
    }

    fn action_failed(
        &mut self,
        parsed: &ParsedFleetAction,
        view: Option<Box<View>>,
        err: String,
        reply: Option<ControlReplyGuard>,
    ) {
        if let Some(guard) = reply {
            guard.send(CommandReply::err(err.clone()));
        }
        self.push_event(match parsed.prune_preview_days() {
            Some(days) => WorkerEvent::PruneDryRunFinished {
                days,
                view,
                result: Err(err),
            },
            None => WorkerEvent::ActionFinished {
                label: parsed.human_label(),
                result: Err(err),
                spawn_of: None,
            },
        });
    }

    // ── Commands ─────────────────────────────────────────────────────────────

    pub(crate) fn handle_cmd(&mut self, cmd: WorkerCmd) {
        match cmd {
            WorkerCmd::ListSessions { restart_follows } => {
                self.pending_restart_follows |= restart_follows;
                if self.sessions_loaded {
                    self.emit_sessions(true);
                } else if self.active_want_fleet {
                    let eff = self.model.want_slice(Slice::Sessions);
                    self.dispatch_effect(eff);
                }
            }
            WorkerCmd::ReadSession {
                session_id,
                until,
                tail_bytes,
                session_token,
            } => match self.qualified_session(&session_id) {
                Ok(qualified) => {
                    // The last whole events before `until` (or the end): the bus scans back from
                    // there, never from byte 0.
                    let req = TranscriptRequest {
                        session_id: qualified,
                        tail: true,
                        until: until.unwrap_or(agent_wire::TRANSCRIPT_OFFSET_NONE),
                        session_token: session_token.unwrap_or_default(),
                        max_bytes: usize::try_from(tail_bytes).unwrap_or(usize::MAX),
                        ..TranscriptRequest::default()
                    };
                    let payload = serde_json::to_value(req).unwrap_or(serde_json::Value::Null);
                    let target = self.local_host.clone();
                    self.request(
                        &target,
                        RPC_TRANSCRIPT,
                        payload,
                        Pending::Transcript { session_id, until },
                    );
                }
                Err(e) => self.push_event(WorkerEvent::ReadResult {
                    session_id,
                    until,
                    result: Err(e),
                }),
            },
            WorkerCmd::FollowSession {
                session_id,
                from_byte,
                from_seq,
                session_token,
            } => {
                let prev = self
                    .followers
                    .lock()
                    .expect("agents followers mutex poisoned")
                    .remove(&session_id);
                drop(prev);
                // A follow queued right before hiding is dropped; restore's `restart_follows`
                // re-arms it.
                if !self.active_want_sessions {
                    return;
                }
                let target = self.qualified_session(&session_id).and_then(|qualified| {
                    let hello = self
                        .hello
                        .as_ref()
                        .ok_or_else(|| "the local bus is not connected".to_string())?;
                    if hello.stream_socket.is_empty() {
                        return Err("the local bus serves no stream.sock".to_string());
                    }
                    Ok(FollowTarget {
                        stream_socket: hello.stream_socket.clone().into(),
                        host: hello.local_host.clone(),
                        service: format!(
                            "{}{qualified}",
                            agent_wire::TRANSCRIPT_SESSION_SERVICE_PREFIX
                        ),
                        from: from_byte.unwrap_or(agent_wire::TRANSCRIPT_OFFSET_NONE),
                        from_seq: from_seq.unwrap_or(agent_wire::TRANSCRIPT_OFFSET_NONE),
                        session_token: session_token.unwrap_or_default(),
                    })
                });
                match target {
                    Ok(target) => {
                        let follower =
                            Arc::new(TranscriptFollower::start(target, Arc::clone(&self.wake)));
                        self.followers
                            .lock()
                            .expect("agents followers mutex poisoned")
                            .insert(session_id, follower);
                    }
                    Err(error) => self.push_event(WorkerEvent::FollowError { session_id, error }),
                }
            }
            WorkerCmd::UnfollowSession { session_id } => {
                let prev = self
                    .followers
                    .lock()
                    .expect("agents followers mutex poisoned")
                    .remove(&session_id);
                drop(prev);
            }
            WorkerCmd::RunAction {
                parsed,
                built: Some(built),
                reply,
            } => {
                let _ = parsed;
                self.run_action(*built, None, reply);
            }
            WorkerCmd::RunBuilt { built } => self.run_action(*built, None, None),
            WorkerCmd::RunAction {
                parsed,
                built: None,
                reply,
            } => {
                // Validate against a fresh read of just what the action needs.
                let slices = parsed.needed_slices();
                let payload = self.view_payload(&slices, true, true, None);
                self.request(
                    "",
                    OP_VIEW,
                    payload,
                    Pending::ActionView {
                        parsed,
                        slices,
                        reply,
                    },
                );
            }
            WorkerCmd::ReadItemDetail { kind, id } => {
                self.pending_detail_item = Some((kind, id));
                self.flush_pending_detail_item();
                self.sync_reads_state();
            }
            WorkerCmd::Focus { want, resend } => {
                if let Some(bus) = &self.bus {
                    if resend {
                        bus.resend_focus();
                    }
                    bus.set_focus(want.map(|f| crate::control::FocusRecord {
                        target_host: f.target_host,
                        ns: f.ns,
                        terminal: f.terminal,
                        agent: f.agent,
                        for_bot: f.for_bot,
                    }));
                }
            }
            WorkerCmd::SetHostFilter(filter) => {
                if self.opts.host_filter == filter {
                    return;
                }
                self.opts.host_filter = filter;
                if self.active_want_fleet && !self.local_host.is_empty() {
                    let hosts = self.opts.host_filter.hosts(&self.local_host);
                    let eff = self.model.set_hosts(hosts);
                    self.dispatch_effect(eff);
                    if self.model.has_view && self.publish_snapshot(false) {
                        (self.wake)();
                    }
                }
            }
        }
    }

    /// `session_id` as the bus addresses it: qualified by its harness (`claude:<id>`) when this
    /// host's session list knows it, so an id two harnesses share stays unambiguous; checked
    /// against the wire's rules before it leaves.
    fn qualified_session(&self, session_id: &str) -> Result<String, String> {
        let harness = crate::projection::local_sessions(&self.model.view)
            .into_iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.harness)
            .filter(|h| !h.is_empty());
        let qualified = match harness {
            Some(h) => format!("{h}:{session_id}"),
            None => session_id.to_string(),
        };
        agent_wire::validate_transcript_session_id(&qualified)
            .map_err(|e| format!("session {session_id}: {e}"))?;
        Ok(qualified)
    }

    // ── Bus ──────────────────────────────────────────────────────────────────

    fn handle_note(&mut self, note: ControlNote) {
        match note {
            ControlNote::Up(hello) => self.bus_up(hello),
            ControlNote::Down(reason) => self.bus_down(reason),
            ControlNote::Reply(resp) => self.handle_reply(resp),
            ControlNote::Event(ev) => {
                if self.active_want_fleet {
                    self.on_event(&ev);
                }
            }
            ControlNote::Closing(c) => {
                log::warn!(
                    "control.sock is closing this connection: {} {}",
                    c.reason,
                    c.message
                );
            }
            ControlNote::FocusAnswered => {}
        }
    }

    fn bus_up(&mut self, hello: ControlHelloData) {
        self.local_host.clone_from(&hello.local_host);
        self.hello = Some(hello);
        if !self.active_want_fleet {
            return;
        }
        self.model.bus_started();
        // What this bus offers decides what may be wanted (`practice` only from a bus whose
        // `hello` offers it): recompute before `connected` reads every wanted slice. The read
        // itself comes with `connected`, so the effect is not dispatched here.
        let _ = self.model.set_wanted_slices(self.desired_slices());
        // Follows re-arm on the fresh session list the reconnect's reads deliver.
        self.pending_restart_follows |= self.active_want_sessions;
        let hosts = self.opts.host_filter.hosts(&self.local_host);
        let eff = self.model.set_hosts(hosts);
        self.dispatch_effect(eff);
        // The client replays the subscription; its `connected` event reads every wanted slice.
        if let Some(bus) = &self.bus {
            bus.subscribe(self.model.follow_hosts());
        }
    }

    fn bus_down(&mut self, reason: String) {
        let was_up = self.hello.take().is_some();
        // The rosters were that bus's: a bus that comes back may not serve them (an older one).
        self.loaded_slices.remove(&Slice::Roster);
        if !self.active_want_fleet {
            return;
        }
        let _ = self.model.bus_ended(&agent_manager_core::follow::Ended {
            why: reason.clone(),
            connected: was_up,
        });
        self.view_fresh_gen = self.view_fresh_gen.wrapping_add(1);
        self.view_fresh = false;
        self.work_want_gen = self.work_want_gen.wrapping_add(1);
        self.work_fresh = false;
        self.record_bus_outage(reason);
    }

    // ── Loop ─────────────────────────────────────────────────────────────────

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
                || ctrl.demand_seq != self.active_demand_seq
            {
                return WorkItem::Demand(Demand {
                    seq: ctrl.demand_seq,
                    want_fleet: ctrl.want_fleet,
                    want_sessions: ctrl.want_sessions,
                    want_work: ctrl.want_work,
                    wanted_tab_slice: ctrl.wanted_tab_slice,
                    visible_gen: ctrl.visible_gen,
                });
            }
            if std::mem::take(&mut ctrl.events_dropped) {
                return WorkItem::EventsDropped;
            }
            if let Some(note) = ctrl.notes.pop_front() {
                if matches!(note, ControlNote::Event(_)) {
                    ctrl.queued_events = ctrl.queued_events.saturating_sub(1);
                }
                return WorkItem::Note(Box::new(note));
            }
            if let Some(cmd) = ctrl.commands.pop_front() {
                return WorkItem::Command(cmd);
            }
            ctrl = cvar
                .wait(ctrl)
                .expect("agents worker control condvar poisoned");
        }
    }
}

/// What the window wants of the feed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Demand {
    pub(crate) seq: u64,
    pub(crate) want_fleet: bool,
    pub(crate) want_sessions: bool,
    pub(crate) want_work: bool,
    pub(crate) wanted_tab_slice: Option<Slice>,
    pub(crate) visible_gen: u64,
}

enum WorkItem {
    Stop,
    Demand(Demand),
    EventsDropped,
    Note(Box<ControlNote>),
    Command(WorkerCmd),
}

/// The first non-empty line of what an action's reply says (its `output` when it has one).
fn action_words(raw: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    let text = match &v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(o) => match o
            .get("output")
            .or_else(|| o.get("message"))
            .and_then(serde_json::Value::as_str)
        {
            Some(text) => text.to_string(),
            None => outcome_words(o).unwrap_or_else(|| raw.to_string()),
        },
        serde_json::Value::Null => String::new(),
        _ => raw.to_string(),
    };
    if text.trim().is_empty() {
        "done".to_string()
    } else {
        text
    }
}

/// A typed outcome without prose (the practice ops: `commit`, a new proposal's `id`, and a
/// non-fatal `warning` beside a landed commit) in words; `None` for any other shape.
fn outcome_words(o: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let text_of = |k: &str| o.get(k).and_then(serde_json::Value::as_str).unwrap_or("");
    let mut words = Vec::new();
    let commit = text_of("commit");
    if !commit.is_empty() {
        words.push(format!("committed {}", commit.get(..8).unwrap_or(commit)));
    }
    if let Some(id) = o.get("id").and_then(serde_json::Value::as_i64) {
        words.push(format!("#{id}"));
    }
    let warning = text_of("warning");
    if !warning.is_empty() {
        words.push(format!("warning: {warning}"));
    }
    if words.is_empty() {
        // An empty outcome (`{}`, or only fields with nothing to say) is plain success.
        return o
            .values()
            .all(|v| v.is_null() || v.as_str() == Some("") || v.as_bool() == Some(false))
            .then(String::new);
    }
    Some(words.join("; "))
}

fn action_reply(label: &str, result: &Result<String, String>) -> CommandReply {
    match result {
        Ok(out) => {
            let first = out.lines().find(|l| !l.trim().is_empty()).unwrap_or("done");
            CommandReply::ok(format!("{label}: {}", first.trim()), None)
        }
        Err(err) => CommandReply::err(format!("{label} failed: {}", err.trim())),
    }
}

/// The worker thread: runs until [`WorkerControl::stopped`].
pub(crate) fn run_agents_worker(mut state: WorkerState) {
    loop {
        match state.next_work() {
            WorkItem::Stop => {
                state.deactivate(false);
                break;
            }
            WorkItem::Demand(d) => {
                state.handle_demand(d);
                #[cfg(test)]
                {
                    let mut st = state.feed_state.lock().expect("feed state mutex poisoned");
                    st.observed_visible_gen = d.visible_gen;
                    st.handled_demand_seq = d.seq;
                }
            }
            WorkItem::EventsDropped => state.resync_after_dropped_events(),
            WorkItem::Note(note) => {
                state.handle_note(*note);
                #[cfg(test)]
                {
                    let mut st = state.feed_state.lock().expect("feed state mutex poisoned");
                    st.handled_notes = st.handled_notes.wrapping_add(1);
                }
            }
            WorkItem::Command(cmd) => {
                state.handle_cmd(cmd);
                #[cfg(test)]
                {
                    let mut st = state.feed_state.lock().expect("feed state mutex poisoned");
                    st.handled_commands = st.handled_commands.wrapping_add(1);
                }
            }
        }
    }
}

impl WorkerState {
    fn full_read_done(
        &mut self,
        read: ViewRead,
        result: Result<View, String>,
        view_fresh_gen: u64,
        work_want_gen: u64,
    ) {
        if let Ok(view) = &result {
            let lh = crate::projection::local_host_of(view);
            if !lh.is_empty() {
                self.local_host = lh.to_string();
            }
        }
        let ok = result.is_ok();
        let practice = read
            .slices
            .contains(&Slice::Practice)
            .then(|| result.as_ref().err().cloned());
        let eff = self.model.full_read_done(&read, result, Utc::now());
        if !self.active_want_fleet {
            if let Some(err) = practice {
                self.note_practice_read("the fleet view", err, false);
            }
            self.sync_reads_state();
            return;
        }
        self.after_full_read(&read, ok, eff, view_fresh_gen, work_want_gen);
        if let Some(err) = practice {
            self.note_practice_read("the fleet view", err, true);
        }
    }

    fn host_read_done(&mut self, read: HostRead, result: Result<View, String>) {
        let ok = result.is_ok();
        let practice = read
            .slices
            .contains(&Slice::Practice)
            .then(|| result.as_ref().err().cloned());
        let eff = self.model.host_read_done(&read, result, Utc::now());
        if !self.active_want_fleet {
            if let Some(err) = practice {
                self.note_practice_read(&read.host, err, false);
            }
            self.sync_reads_state();
            return;
        }
        self.after_host_read(&read, ok, eff);
        if let Some(err) = practice {
            self.note_practice_read(&read.host, err, true);
        }
    }

    /// Records how the latest practice read ended. A failure is logged and shown (the model
    /// keeps the last view without a word); the next success clears it. `publish` is off while
    /// the feed is inactive (nothing shows it then; the next publish carries it).
    fn note_practice_read(&mut self, host: &str, err: Option<String>, publish: bool) {
        if err == self.practice_read_error {
            return;
        }
        if let Some(e) = &err {
            log::warn!("practice read from {host} failed: {e}");
        }
        self.practice_read_error = err;
        if publish && self.model.has_view && self.publish_snapshot(false) {
            (self.wake)();
        }
    }

    fn item_read_done(&mut self, read: ItemRead, result: Result<ItemAnswer, String>) {
        let ok = result.is_ok();
        let eff = self.model.item_read_done(&read, result, Utc::now());
        if !self.active_want_fleet {
            self.sync_reads_state();
            return;
        }
        self.dispatch_effect(eff);
        let changed = ok && self.model.has_view && self.publish_snapshot(false);
        self.sync_reads_state();
        if changed {
            (self.wake)();
        }
    }
}
