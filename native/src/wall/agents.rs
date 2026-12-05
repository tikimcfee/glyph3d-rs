//! Window-owned live `rmuxai` integration for the native terminal wall (`crates/agent-feed` +
//! `agent-manager-core` + `wall_core::agent_views::AgentViews`).
//!
//! Drives rmuxai's `agent` CLI directly via `crates/agent-feed` and `agent_manager_core`'s shared
//! [`FleetModel`] + [`BusFollower`] without blocking the window thread, without starting
//! `agent-manager-core`'s own runner thread, and without ever reading a harness transcript directly
//! (`agent` is the sole reader):
//!
//! 1. **Off-thread worker (`wall-agents-worker`)**: owns [`FleetModel`], [`BusFollower`] (`agent
//!    -q events --all-hosts --json --all-kinds`), tracked in-flight `agent manage view` read
//!    threads, and per-session [`LineFollower`]s (`agent transcript <path> --follow [--from <byte>]
//!    -q`), waking the window through the shared `Arc<dyn Fn() + Send + Sync>` callback.
//! 2. **Zero idle cost & slice-driven updates**:
//!    - When no Agent View is open, no mounted terminal is an agent (`gx-*`, `agent-*`, `attached`
//!      in `WallStore`, or `agent`/`wall-attach` in `termd` argv), and neither the Sidebar nor the
//!      Palette is open, **zero** subprocesses run (`start_follow`/`stop_follow` kills and reaps
//!      `agent events`, stops every transcript follower, and joins every in-flight `manage view`
//!      read) and the worker blocks indefinitely on its [`Condvar`] (`0` timers, `0` polls, `0`
//!      CPU).
//!    - `Slice::Agents` is followed by default while active (including the per-host message
//!      backlog merged with live `message` events); `Slice::Sessions` is requested **only** while
//!      at least one Agent View is open (no periodic `agent sessions` poll timer).
//!    - Routine bus outages keep `agent events` alive (`BusLine::Waiting` -> `BusLine::Connected`);
//!      if the child itself exits unexpectedly after `Model::bus_ended` declines an immediate
//!      restart, a fallback reconnect backs off from [`FLEET_INITIAL_BACKOFF`] (`5s`) up to
//!      [`FLEET_MAX_BACKOFF`] (`30s`) while active.
//! 3. **Window-thread [`WallAgents::pump`]**: non-blockingly syncs `WallStore`'s Agent View flags
//!    and `termd` terminal metadata into [`AgentViews`], feeds the latest fleet snapshot and
//!    deduplicated message edges to [`Wall::set_bus_snapshot`] / [`Wall::note_message`], folds
//!    queued session lists and transcript pages/lines into [`AgentViews`], dispatches outbound
//!    effects to the worker or `Wall`, and returns `true` iff any bus or Agent View state changed.
//! 4. **egui frame bridge (`#[cfg(feature = "egui-ui")]`)**: builds [`AgentViewPanelInput`] in
//!    egui logical points (`PlacementUnits::Points`) from `Wall` + viewport + scale factor, and
//!    applies [`AgentViewPanelState`]'s side outputs (`take_clicked_focus_id` -> `terminal.focus`,
//!    `take_stick_bottom_changes` -> `AgentViews::set_stick_bottom`) plus emitted `wall.*` verbs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use agent_feed::{
    human_age, human_bytes, human_tokens, is_all_slices, item_args, local_host_of,
    local_sessions_from_view, manager_address, manager_agent_offers, manager_backup,
    manager_cleanup_confirm, manager_data, manager_decide_answer, manager_friction_resolve,
    manager_history, manager_prune, manager_prune_confirm, manager_prune_dry_run,
    manager_task_block, manager_task_claim, manager_task_offers, manager_task_release,
    manager_task_update_state, manager_track, manager_untrack_confirm, manager_usage,
    message_matches_filter, read_host_view_for, read_transcript_window, read_view_for,
    resolve_session_in_list, session_shape, task_cancel_confirm, view_args_with,
    view_to_fleet_snapshot, AgentCli, AgentCliConfig, BusFollower, BusLine, DecisionDetail,
    DecisionLine, DecisionRow, Ended, FleetAgent, FleetMessage, FleetModel, FleetSnapshot, Follow,
    HostFilter, HostRead, ItemAnswer, ItemKind, ItemRead, LineFollower, Local, ManagerAgentCli,
    ManagerOffer, ModelEffect, SessionInfo, SessionLine, SessionState, Slice, TaskDetail, TaskLine,
    TaskRow, TranscriptWindow, Utc, View, ViewRead, WindowParams,
};
use serde_json::json;
use wall_core::agent_view::{AgentSession, AgentViewDims};
use wall_core::agent_views::{
    AgentTerminalSnapshot, AgentViews, AgentViewsConfig, AgentViewsEffect, AgentViewsHost,
    BusAgentHint, ScrollTarget, TermdTerminalStatus,
};
use wall_core::bus::{is_bus_target, AgentRecord, AgentsSnapshot};
use wall_core::commands::{
    AgentBulkExpandResult, AgentEarlierResult, AgentJumpResult, AgentToggleEventResult,
};
use wall_core::config::AgentSide;
use wall_core::fleet::{
    AgentOffers, FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote,
    FleetDecisionOption, FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData,
    FleetPrunePreview, FleetSessionRow, FleetTab, FleetTask, FleetTaskArtifact, FleetTaskDetail,
    FleetTaskNote, FleetTaskRef, FleetUsageLevel, FleetUsageLine, FleetWork, OfferState,
    TaskOffers,
};
use wall_core::layout::BAR_ROOM;
use wall_core::router::{decode_call_invocation, redact_relay_secrets, CommandReply};
use wall_core::sidebar::BusStale;
use wall_core::snap::GridSpec;
use wall_core::store::AgentViewState;
use wall_core::wall::{ScreenLookup, Wall};

#[cfg(feature = "egui-ui")]
use super::panels::agent_view::{AgentViewPanelInput, AgentViewPanelState};

/// Initial fallback reconnect / failed-read retry delay (`5s`).
pub const FLEET_INITIAL_BACKOFF: Duration = Duration::from_secs(5);

/// Upper cap on exponential fallback reconnect / failed-read retry backoff (`30s`).
pub const FLEET_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Upper bound on a single `agent manage view` subprocess before it is killed and retried (`15s`).
pub const VIEW_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Safety ceiling on a mutating `agent` action subprocess (prune, backup, remote SSH stop/revive,
/// etc.): never SIGKILLed at the 15 s view-read timeout; on ceiling sends `SIGTERM` with a grace
/// period before escalating to `SIGKILL`. Closing the wall leaves a running mutation in its own
/// process group to finish cleanly (`A1`).
pub const MUTATION_ACTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Grace period between `SIGTERM` and `SIGKILL` when interrupting an in-flight mutating action
/// on the 10-minute safety ceiling (`A1`).
const MUTATION_TERM_GRACE: Duration = Duration::from_secs(5);

/// Grace period for a healthy in-flight `agent manage view` read to finish cleanly on
/// `stop_follow` before the worker cancels and kills it (`500ms`).
const STOP_READ_JOIN_GRACE: Duration = Duration::from_millis(500);

/// Upper bound on [`WallAgents::shutdown`] waiting for the worker thread on the window thread
/// (`1s`) before detaching, so `Drop` never hangs the window.
const SHUTDOWN_JOIN_BOUND: Duration = Duration::from_secs(1);

/// Options controlling how [`WallAgents`] locates `agent` and filters its background feed.
#[derive(Clone, Debug)]
pub struct WallAgentsOptions {
    /// How to invoke rmuxai's `agent` CLI (`PATH`, `~/.local/bin/agent`, or explicit binary +
    /// `--backend-config` session directory overrides).
    pub cli: AgentCli,
    /// Which hosts to include in the projected fleet snapshot and message stream
    /// (from `launch_config.toml`'s `agent_hosts`; defaults to [`HostFilter::All`]).
    pub host_filter: HostFilter,
    /// Initial fallback reconnect / failed-read retry delay while active.
    pub initial_backoff: Duration,
    /// Upper cap on exponential fallback reconnect / failed-read retry backoff while active.
    pub max_backoff: Duration,
    /// Timeout for a single `agent manage view` subprocess (defaults to [`VIEW_READ_TIMEOUT`]).
    pub view_read_timeout: Duration,
    /// Safety ceiling for mutating `agent` actions (defaults to [`MUTATION_ACTION_TIMEOUT`]).
    #[cfg(test)]
    pub mutation_timeout: Duration,
    /// SIGTERM-before-SIGKILL grace period for interrupted mutations (defaults to [`MUTATION_TERM_GRACE`]).
    #[cfg(test)]
    pub mutation_term_grace: Duration,
    /// Test-only delay injected after a read thread pushes its `*Done` message and calls
    /// `cvar.notify_one()`, right before returning from the thread closure, so regression tests
    /// can deterministically force the worker to wake while `handle.is_finished()` is still false.
    #[cfg(test)]
    pub post_read_notify_delay: Duration,
}

impl Default for WallAgentsOptions {
    fn default() -> Self {
        Self {
            cli: AgentCli::discover(),
            host_filter: HostFilter::All,
            initial_backoff: FLEET_INITIAL_BACKOFF,
            max_backoff: FLEET_MAX_BACKOFF,
            view_read_timeout: VIEW_READ_TIMEOUT,
            #[cfg(test)]
            mutation_timeout: MUTATION_ACTION_TIMEOUT,
            #[cfg(test)]
            mutation_term_grace: MUTATION_TERM_GRACE,
            #[cfg(test)]
            post_read_notify_delay: Duration::ZERO,
        }
    }
}

impl WallAgentsOptions {
    /// Build [`WallAgentsOptions`] from [`crate::launch_config::LaunchConfig`], passing
    /// `agent_binary`, `claude_projects_dir`, `agy_brain_dir`, and `kimi_sessions_dir` to
    /// [`AgentCli::from_config`], and `agent_hosts` to [`HostFilter::parse`].
    pub fn from_launch_config(cfg: &crate::launch_config::LaunchConfig) -> Result<Self, String> {
        let cli = AgentCli::from_config(&AgentCliConfig {
            agent_binary: cfg.agent_binary.clone(),
            claude_projects_dir: cfg.claude_projects_dir.clone(),
            agy_brain_dir: cfg.agy_brain_dir.clone(),
            kimi_sessions_dir: cfg.kimi_sessions_dir.clone(),
        })?;
        Ok(Self {
            cli,
            host_filter: HostFilter::parse(cfg.agent_hosts.as_deref()),
            ..Self::default()
        })
    }
}

/// Live per-terminal metadata sampled from [`term_session::Sessions`] on the window thread.
///
/// Enriches `wall.termd()` (and stands in for it until `DaemonEvent::Status` is surfaced in
/// `term_session::News`), providing `OSC 7` `pwd` for directory-based session pairing plus
/// primary-screen `(scrollback_rows, view, cursor_row)` for write-time jump anchors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveTerminalMeta {
    pub scrollback_rows: u64,
    pub view: u64,
    pub cursor_row: u32,
    pub alt_screen: bool,
    pub pwd: String,
    pub title: String,
}

/// One-shot reply callback for deferred control-socket (`wallctl`) fleet verbs (`A2`).
///
/// Guarantees a waiting `wallctl` client receives a real `CommandReply` (never hangs or gets an
/// empty EOF), even if the command is dropped during wall shutdown before its thread runs.
struct ControlReplyGuard {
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
    fn new(f: impl FnOnce(CommandReply) + Send + 'static) -> Self {
        Self {
            tx: Some(Box::new(f)),
        }
    }

    fn send(mut self, reply: CommandReply) {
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
enum WorkerCmd {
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
enum WorkerEvent {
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

enum WorkerMsg {
    BusLine(u64, BusLine),
    BusEnded(u64, Ended),
    /// Initial `manage view --local` probe used only when a non-`All` [`HostFilter`] needs to
    /// learn this machine's local host name before contacting remote peers.
    LocalProbeDone {
        read_id: u64,
        session_gen: u64,
        work_want_gen: u64,
        slices: Vec<Slice>,
        result: Result<View, String>,
    },
    FullReadDone {
        read_id: u64,
        session_gen: u64,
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
struct WorkerControl {
    stopped: bool,
    want_fleet: bool,
    want_sessions: bool,
    want_work: bool,
    wanted_tab_slice: Option<Slice>,
    visible_gen: u64,
    commands: VecDeque<WorkerCmd>,
    internal: VecDeque<WorkerMsg>,
}

#[derive(Default)]
struct WorkerInbox {
    events: VecDeque<WorkerEvent>,
}

#[derive(Default)]
struct FeedState {
    active: bool,
    change_seq: u64,
    session_gen: u64,
    has_fresh_snapshot: bool,
    snapshot: Option<FleetSnapshot>,
    agent_offers: HashMap<(String, String), AgentOffers>,
    work: FleetWork,
    panel_data: FleetPanelData,
    /// Latest `agent-manager-core` [`View`] snapshot and health/slice flags, used to validate
    /// fleet action verbs through `agent-manager-core::commands::*` without blocking the worker.
    view: Option<View>,
    view_healthy: bool,
    work_stale: bool,
    loaded_slices: HashSet<Slice>,
    error: Option<String>,
    down_since: Option<SystemTime>,
    pending_messages: Vec<(FleetMessage, bool)>,
    in_flight_reads: usize,
    follower_pid: Option<u32>,
    #[cfg(test)]
    model_reads_busy: bool,
    #[cfg(test)]
    observed_visible_gen: u64,
}

fn agent_side_str(side: AgentSide) -> &'static str {
    match side {
        AgentSide::Right => "right",
        AgentSide::Left => "left",
        AgentSide::Top => "top",
        AgentSide::Bottom => "bottom",
    }
}

fn fleet_agent_to_bus(
    a: &FleetAgent,
    offers_map: &HashMap<(String, String), AgentOffers>,
) -> AgentRecord {
    let offers = offers_map
        .get(&(a.host.clone().unwrap_or_default(), a.name.clone()))
        .cloned();
    AgentRecord {
        name: a.name.clone(),
        host: a.host.clone(),
        parent: a.parent.clone(),
        backend: a.backend.clone(),
        model: a.model.clone(),
        session: a.session.clone(),
        namespace: a.namespace.clone(),
        data_dir: a.data_dir.clone(),
        cwd: a.cwd.clone(),
        created_at: a.created_at.clone(),
        live: a.live,
        attached: a.attached,
        status: a.status.clone(),
        end_reason: a.end_reason.clone(),
        event: a.event.clone(),
        detail: a.detail.clone(),
        tool: a.tool.clone(),
        tool_input: a.tool_input.clone(),
        status_at: a.status_at.clone(),
        session_id: a.session_id.clone(),
        transcript: a.transcript.clone(),
        harness: a.harness.clone(),
        transcript_size: a.transcript_size,
        transcript_mtime: a.transcript_mtime,
        offers,
    }
}

fn offer_to_state(offer: &ManagerOffer) -> OfferState {
    match offer {
        ManagerOffer::Ready(_) => OfferState::ready(),
        ManagerOffer::Off(why) => OfferState::off(why.clone()),
    }
}

/// Project `agent_manager_core::commands::agent_offers` and `cleanup_confirm` for every
/// agent in `view` onto plain-data [`AgentOffers`] keyed by `(host, name)`.
pub(crate) fn project_agent_offers(view: &View) -> HashMap<(String, String), AgentOffers> {
    let mut out = HashMap::new();
    for (hi, hv) in view.hosts.iter().enumerate() {
        for (ai, row) in hv.agents.iter().enumerate() {
            let o = manager_agent_offers(view, hi, ai);
            let cleanup_confirm = manager_cleanup_confirm(view, hi, ai)
                .map(|c| c.body)
                .unwrap_or_default();
            let waiting_prompt = if !hv.reachable {
                OfferState::off(format!("{} didn't answer", hv.host))
            } else if !row.live {
                OfferState::off("departed: cleaned up")
            } else if row.status == "waiting" {
                OfferState::ready()
            } else {
                OfferState::off(format!("not waiting on a prompt ({})", row.status))
            };
            out.insert(
                (hv.host.clone(), row.name.clone()),
                AgentOffers {
                    resume: offer_to_state(&o.resume),
                    revive: offer_to_state(&o.revive),
                    cleanup: offer_to_state(&o.cleanup),
                    logs: offer_to_state(&o.logs),
                    approve: waiting_prompt.clone(),
                    deny: waiting_prompt,
                    cleanup_confirm,
                },
            );
        }
    }
    out
}

/// Project `agent_manager_core::Model`'s view slices and loaded item details onto plain-data
/// [`FleetPanelData`] for the docked Fleet panel (never borrowing `&Model` into egui).
pub(crate) fn project_fleet_panel_data(
    view: &View,
    task_details: &BTreeMap<String, TaskDetail>,
    decision_details: &BTreeMap<String, DecisionDetail>,
    loaded_slices: &HashSet<Slice>,
    load_error: Option<&str>,
) -> FleetPanelData {
    let now = Utc::now();
    let local_host = local_host_of(view).to_string();

    let mut td_map = BTreeMap::new();
    for (i, row) in view.tasks.iter().enumerate() {
        let mo = manager_task_offers(view, i);
        let cancel_confirm = task_cancel_confirm(view, i, "")
            .map(|c| c.body)
            .unwrap_or_default();
        let offers = TaskOffers {
            claim: offer_to_state(&mo.claim),
            release: offer_to_state(&mo.release),
            unblock: offer_to_state(&mo.unblock),
            to_review: offer_to_state(&mo.to_review),
            done: offer_to_state(&mo.done),
            cancel: offer_to_state(&mo.cancel),
            cancel_confirm,
        };
        let detail_opt = task_details.get(&row.id);
        let src = detail_opt.map(|d| &d.item).unwrap_or(row);
        td_map.insert(
            row.id.clone(),
            FleetTaskDetail {
                body: src.body.clone(),
                prev_state: src.prev_state.clone(),
                parent_id: src.parent_id.clone(),
                target_hosts: src.target_hosts.clone(),
                installed_hosts: src.installed_hosts.clone(),
                green_revision: src.green_revision.clone(),
                created_by: src.created_by.clone(),
                created_at: src.created_at.clone(),
                closed_at: src.closed_at.clone(),
                offers,
                refs: detail_opt
                    .map(|d| {
                        d.refs
                            .iter()
                            .map(|r| FleetTaskRef {
                                source: r.source.clone(),
                                line: r.line.clone(),
                                revision: r.revision.clone(),
                                subject: r.subject.clone(),
                                verified_on: r.verified_on.clone(),
                                published: r.published,
                                is_head: r.is_head,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                deps: detail_opt
                    .map(|d| d.deps.iter().map(|dep| dep.depends_on.clone()).collect())
                    .unwrap_or_default(),
                notes: detail_opt
                    .map(|d| {
                        d.notes
                            .iter()
                            .map(|n| FleetTaskNote {
                                kind: n.kind.clone(),
                                author: n.author.clone(),
                                body: n.body.clone(),
                                created_at: n.created_at.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                artifacts: detail_opt
                    .map(|d| {
                        d.artifacts
                            .iter()
                            .map(|a| FleetTaskArtifact {
                                id: a.id,
                                kind: a.kind.clone(),
                                host: a.host.clone(),
                                ref_value: a.ref_value.clone(),
                                cleaned_at: a.cleaned_at.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
        );
    }

    let mut dd_map = BTreeMap::new();
    for row in &view.decisions {
        let detail_opt = decision_details.get(&row.id);
        let src = detail_opt.map(|d| &d.decision).unwrap_or(row);
        dd_map.insert(
            row.id.clone(),
            FleetDecisionDetail {
                options: src
                    .options
                    .iter()
                    .map(|o| FleetDecisionOption {
                        key: o.key.clone(),
                        label: o.label.clone(),
                        detail: o.detail.clone(),
                    })
                    .collect(),
                recommendation: src.recommendation.clone(),
                needs: src.needs.clone(),
                asked_by: src.asked_by.clone(),
                asked_at: src.asked_at.clone(),
                answer_verbatim: src.answer_verbatim.clone(),
                answer_kind: src.answer_kind.clone(),
                chosen_option: src.chosen_option.clone(),
                answered_by: src.answered_by.clone(),
                answered_host: src.answered_host.clone(),
                answered_at: src.answered_at.clone(),
                proof_kind: src.proof_kind.clone(),
                relayed_from_host: src.relayed_from_host.clone(),
                relayed_msg_ref: src.relayed_msg_ref.clone(),
                recorded_after_fact: src.recorded_after_fact,
                relayed_msg_at: src.relayed_msg_at.clone(),
                note_count: src.note_count,
                notes: detail_opt
                    .map(|d| {
                        d.notes
                            .iter()
                            .map(|n| FleetDecisionNote {
                                author: n.author.clone(),
                                host: n.host.clone(),
                                body: n.body.clone(),
                                created_at: n.created_at.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                shared_msg_decisions: detail_opt
                    .map(|d| d.shared_msg_decisions.clone())
                    .unwrap_or_default(),
            },
        );
    }

    let mut sessions = Vec::new();
    let mut sessions_omitted = 0;
    if loaded_slices.contains(&Slice::Sessions) {
        for hv in &view.hosts {
            let local = hv.host == local_host;
            sessions_omitted += hv.sessions_omitted;
            for s in &hv.sessions {
                let tokens_display = s
                    .usage_with_subagents
                    .as_ref()
                    .map(|t| human_tokens(t.total()))
                    .or_else(|| s.usage.as_ref().map(|u| human_tokens(u.tokens.total())))
                    .unwrap_or_default();
                sessions.push(FleetSessionRow {
                    host: hv.host.clone(),
                    local,
                    session_id: s.session_id.clone(),
                    harness: s.harness.clone(),
                    state: s.state.as_str().to_string(),
                    status: s.status.clone(),
                    end_reason: s.end_reason.clone(),
                    agent: s.agent.clone(),
                    project: s.project.clone(),
                    title: s.title.clone(),
                    model: s.model.clone(),
                    mtime: s.mtime.clone(),
                    age: human_age(&s.mtime, now),
                    size_display: human_bytes(s.size),
                    tokens_display,
                    stale: s.stale,
                    untracked: s.untracked,
                    parent_session: s.parent_session.clone(),
                });
            }
        }
    }

    let mut friction = Vec::new();
    if loaded_slices.contains(&Slice::Friction) {
        for hv in &view.hosts {
            let local = hv.host == local_host;
            let mut entries: Vec<FleetFrictionRow> = hv
                .friction
                .iter()
                .map(|f| FleetFrictionRow {
                    id: f.id,
                    kind: f.kind.clone(),
                    status: f.status.clone(),
                    summary: f.summary.clone(),
                    detail: f.detail.clone(),
                    filed_by: f.filed_by.clone(),
                    created_at: f.created_at.clone(),
                    age: human_age(&f.created_at, now),
                    votes: f.votes,
                    links: f.links.clone(),
                    resolution: f.resolution.clone(),
                })
                .collect();
            entries.sort_by(|a, b| {
                a.is_open()
                    .cmp(&b.is_open())
                    .reverse()
                    .then_with(|| b.votes.cmp(&a.votes))
                    .then_with(|| b.id.cmp(&a.id))
            });
            friction.push(FleetFrictionHost {
                host: hv.host.clone(),
                local,
                reachable: hv.reachable,
                error: hv.error.clone(),
                entries,
            });
        }
    }

    let mut history = Vec::new();
    if loaded_slices.contains(&Slice::History) {
        for hv in &view.hosts {
            for r in &hv.history {
                history.push(FleetHistoryRow {
                    host: hv.host.clone(),
                    at: r.at.clone(),
                    age: human_age(&r.at, now),
                    agent: r.agent.clone(),
                    command_line: manager_history::command_line(&r.args),
                    exit_code: r.exit_code,
                    duration: manager_history::duration_text(r.duration_ms),
                    error: r.error.clone(),
                });
            }
        }
        history.sort_by(|a, b| b.at.cmp(&a.at));
    }

    let data = if loaded_slices.contains(&Slice::Data) {
        manager_data::lines(view, now, &BTreeSet::new())
            .into_iter()
            .map(|line| match line {
                manager_data::DataLine::Host {
                    name,
                    note,
                    reachable,
                    local,
                    ..
                } => FleetDataLine::Host {
                    name,
                    note,
                    reachable,
                    local,
                },
                manager_data::DataLine::Heading { title, summary } => {
                    FleetDataLine::Heading { title, summary }
                }
                manager_data::DataLine::Item {
                    name,
                    value,
                    detail,
                    share,
                    top,
                } => FleetDataLine::Item {
                    name,
                    value,
                    detail,
                    share,
                    top,
                },
                manager_data::DataLine::Note { text } => FleetDataLine::Note { text },
            })
            .collect()
    } else {
        Vec::new()
    };

    let usage = if loaded_slices.contains(&Slice::Usage) {
        manager_usage::lines(view, now, &Local, &BTreeSet::new())
            .into_iter()
            .map(|line| match line {
                manager_usage::UsageLine::Host {
                    name,
                    note,
                    warn,
                    reachable,
                    ..
                } => FleetUsageLine::Host {
                    name,
                    note,
                    warn,
                    reachable,
                },
                manager_usage::UsageLine::Heading { title, summary } => {
                    FleetUsageLine::Heading { title, summary }
                }
                manager_usage::UsageLine::Limit {
                    label,
                    value,
                    share,
                    level,
                    resets,
                    resets_in,
                } => FleetUsageLine::Limit {
                    label,
                    value,
                    share,
                    level: match level {
                        manager_usage::Level::Ok => FleetUsageLevel::Ok,
                        manager_usage::Level::Warn => FleetUsageLevel::Warn,
                        manager_usage::Level::Over => FleetUsageLevel::Over,
                    },
                    resets,
                    resets_in,
                },
                manager_usage::UsageLine::Item {
                    name,
                    value,
                    detail,
                } => FleetUsageLine::Item {
                    name,
                    value,
                    detail,
                },
                manager_usage::UsageLine::Note { text, bad } => FleetUsageLine::Note { text, bad },
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut loaded_tabs = Vec::new();
    for tab in FleetTab::ALL {
        let ready = match tab {
            FleetTab::Tasks => loaded_slices.contains(&Slice::Tasks),
            FleetTab::Decisions => loaded_slices.contains(&Slice::Decisions),
            FleetTab::Sessions => loaded_slices.contains(&Slice::Sessions),
            FleetTab::Friction => loaded_slices.contains(&Slice::Friction),
            FleetTab::History => loaded_slices.contains(&Slice::History),
            FleetTab::Data => loaded_slices.contains(&Slice::Data),
            FleetTab::Usage => loaded_slices.contains(&Slice::Usage),
        };
        if ready {
            loaded_tabs.push(tab);
        }
    }

    FleetPanelData {
        task_details: td_map,
        decision_details: dd_map,
        tasks_error: view.tasks_error.clone(),
        decisions_error: view.decisions_error.clone(),
        stage_display: view.stage_display,
        sessions,
        sessions_omitted,
        friction,
        history,
        data,
        data_local_host: local_host,
        usage,
        loaded_tabs,
        read_at: view.at.clone(),
        error: load_error.unwrap_or("").to_string(),
        last_action_output: None,
        prune_preview: None,
    }
}

fn fleet_tab_slice(tab: FleetTab) -> Option<Slice> {
    match tab {
        FleetTab::Tasks | FleetTab::Decisions => None,
        FleetTab::Sessions => Some(Slice::Sessions),
        FleetTab::Friction => Some(Slice::Friction),
        FleetTab::History => Some(Slice::History),
        FleetTab::Data => Some(Slice::Data),
        FleetTab::Usage => Some(Slice::Usage),
    }
}

/// Project one `agent_manage::TaskRow` into plain-data [`FleetTask`].
pub(crate) fn task_row_to_fleet_task(row: &TaskRow) -> FleetTask {
    let owner = if !row.owner.is_empty() {
        row.owner.clone()
    } else if !row.claim_agent.is_empty() && !row.claim_host.is_empty() {
        format!("{}@{}", row.claim_agent, row.claim_host)
    } else {
        String::new()
    };
    FleetTask {
        id: row.id.clone(),
        title: row.title.clone(),
        state: row.state.clone(),
        priority: row.priority,
        owner,
        source: row.source.clone(),
        blocked_reason: row.blocked_reason.clone(),
        blocked_by_decision: row.blocked_by_decision,
        updated_at: row.updated_at.clone(),
    }
}

/// Project one `agent_manage::DecisionRow` into plain-data [`FleetDecision`].
pub(crate) fn decision_row_to_fleet_decision(row: &DecisionRow) -> FleetDecision {
    FleetDecision {
        id: row.id.clone(),
        item_id: row.item_id.clone(),
        kind: row.kind.clone(),
        blocking: row.blocking,
        question: row.question.clone(),
        status: row.status.clone(),
    }
}

/// Project `agent_manager_core`'s `tasks` and `decisions` slices onto plain-data [`FleetWork`].
pub(crate) fn view_to_fleet_work(view: &View, known: bool, stale: bool) -> FleetWork {
    FleetWork {
        tasks_host: view.tasks_host.clone(),
        tasks: view.tasks.iter().map(task_row_to_fleet_task).collect(),
        decisions: view
            .decisions
            .iter()
            .map(decision_row_to_fleet_decision)
            .collect(),
        known,
        stale,
    }
}

fn fleet_snapshot_to_bus(
    snap: &FleetSnapshot,
    offers: &HashMap<(String, String), AgentOffers>,
    work: FleetWork,
) -> AgentsSnapshot {
    AgentsSnapshot {
        gen: snap.gen,
        host: snap.host.clone(),
        dirs: snap.dirs.clone(),
        agents: snap
            .agents
            .iter()
            .map(|a| fleet_agent_to_bus(a, offers))
            .collect(),
        work,
    }
}

/// The outage mark for a fleet last known current at `at`.
fn bus_stale_at(at: std::time::SystemTime) -> BusStale {
    let since_ms = at
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    BusStale {
        since_ms,
        clock: local_clock_hhmm(since_ms / 1000),
    }
}

/// `unix_secs` on this machine's wall clock, `HH:MM`: what a person reads beside
/// "last seen". UTC where the C library cannot say (it always can on macOS and Linux).
pub(crate) fn local_clock_hhmm(unix_secs: u64) -> String {
    let utc = || {
        format!(
            "{:02}:{:02}",
            (unix_secs / 3600) % 24,
            (unix_secs / 60) % 60
        )
    };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::raw::{c_char, c_int, c_long};
        /// `struct tm` as glibc, musl and macOS lay it out.
        #[repr(C)]
        struct Tm {
            tm_sec: c_int,
            tm_min: c_int,
            tm_hour: c_int,
            tm_mday: c_int,
            tm_mon: c_int,
            tm_year: c_int,
            tm_wday: c_int,
            tm_yday: c_int,
            tm_isdst: c_int,
            tm_gmtoff: c_long,
            tm_zone: *const c_char,
        }
        extern "C" {
            fn localtime_r(time: *const c_long, result: *mut Tm) -> *mut Tm;
        }
        let Ok(time) = c_long::try_from(unix_secs) else {
            return utc();
        };
        let mut tm = std::mem::MaybeUninit::<Tm>::zeroed();
        // SAFETY: `&time` is a valid `time_t` (a `long` on macOS and Linux) and `tm` a
        // valid, aligned, writable `struct tm`; `localtime_r` writes only into it and
        // keeps neither pointer.
        let filled = unsafe { !localtime_r(&time, tm.as_mut_ptr()).is_null() };
        if !filled {
            return utc();
        }
        // SAFETY: `localtime_r` returned non-null, so it filled every field; the struct
        // was zeroed first, and all-zero is a valid `Tm` (integers and a null pointer).
        let tm = unsafe { tm.assume_init() };
        let _ = (
            tm.tm_sec, tm.tm_mday, tm.tm_mon, tm.tm_year, tm.tm_wday, tm.tm_yday,
        );
        let _ = (tm.tm_isdst, tm.tm_gmtoff, tm.tm_zone);
        format!(
            "{:02}:{:02}",
            tm.tm_hour.rem_euclid(24),
            tm.tm_min.rem_euclid(60)
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        utc()
    }
}

fn session_info_to_agent_session(info: &SessionInfo) -> Option<AgentSession> {
    serde_json::to_value(info)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}

fn split_verb_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut escaped = false;
    for ch in line.trim().chars() {
        if escaped {
            match ch {
                'n' => cur.push('\n'),
                't' => cur.push('\t'),
                other => cur.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            continue;
        }
        if ch.is_whitespace() && !in_quote {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Borrowed [`AgentViewsHost`] adapter over `Wall`, the latest [`FleetSnapshot`], and optional
/// live [`term_session::Sessions`] metadata.
struct WallHostAdapter<'a> {
    wall: &'a Wall,
    fleet: Option<&'a FleetSnapshot>,
    live_meta: &'a HashMap<String, LiveTerminalMeta>,
}

impl AgentViewsHost for WallHostAdapter<'_> {
    fn agent_views_config(&self) -> AgentViewsConfig {
        let cfg = self.wall.config();
        AgentViewsConfig {
            default_side: cfg.agent_view_side,
            dims: AgentViewDims::new(
                cfg.agent_view_width,
                cfg.agent_view_height,
                cfg.agent_view_gap,
            ),
            group_gap: cfg.group_gap,
            snap: cfg.snap,
            grid: GridSpec::new(
                cfg.grid_minor,
                cfg.grid_major_every.max(1.0) as u32,
                cfg.grid_min_px,
            ),
        }
    }

    fn terminal(&self, id: &str) -> Option<AgentTerminalSnapshot> {
        let entry = self.wall.terminal(id)?;
        let body_rect = self.wall.terminal_rect(id)?;
        let live = self.live_meta.get(id);
        let status_term = self.wall.termd().terminal(id);
        let scrolled_rows = live
            .map_or(0, |m| m.scrollback_rows)
            .max(status_term.map_or(0, |t| t.scrollback_rows));
        let cursor_row = live.map_or(0, |m| m.cursor_row);
        let alt_screen = entry.modes.alt_screen
            || live.is_some_and(|m| m.alt_screen)
            || status_term.is_some_and(|t| t.alt);
        let window_title = if !entry.shell_title.is_empty() {
            entry.shell_title.clone()
        } else if let Some(t) = live.map(|m| m.title.as_str()).filter(|s| !s.is_empty()) {
            t.to_string()
        } else {
            status_term.map_or_else(String::new, |t| t.title.clone())
        };
        let on_canvas = !self.wall.store().hidden(id);
        Some(AgentTerminalSnapshot {
            body_rect,
            position: entry.position,
            scrolled_rows,
            cursor_row,
            alt_screen,
            window_title,
            on_canvas,
        })
    }

    fn bar_height(&self, id: &str, zoom: f64) -> f64 {
        let Some(entry) = self.wall.terminal(id) else {
            return BAR_ROOM;
        };
        if let Some(override_room) = entry.bar_room_override {
            return override_room.max(0.0);
        }
        if (zoom - self.wall.camera().zoom()).abs() < 1e-6 {
            if let (Some(body), Some(win)) =
                (self.wall.terminal_rect(id), self.wall.window_rect(id))
            {
                return (win.max_y - body.max_y).max(0.0);
            }
        }
        BAR_ROOM
    }

    fn terminal_name(&self, id: &str) -> String {
        self.wall.name_of(id)
    }

    fn store_name(&self, id: &str) -> Option<String> {
        self.wall.store().name(id).map(str::to_owned)
    }

    fn attached_target(&self, id: &str) -> Option<String> {
        self.wall.store().attached(id).map(str::to_owned)
    }

    fn bus_agent(&self, target: &str) -> Option<BusAgentHint> {
        let hit = self.fleet.and_then(|snap| snap.find(target))?;
        Some(BusAgentHint {
            session_id: hit.session_id.clone(),
            cwd: hit.cwd.clone(),
        })
    }

    fn focused_id(&self) -> Option<&str> {
        self.wall.focused_id()
    }

    fn fullscreen_active(&self) -> bool {
        self.wall.fullscreen().active()
    }

    fn zoom(&self) -> f64 {
        self.wall.camera().zoom()
    }
}

/// Window-owned coordinator bridging `crates/agent-feed`, `agent-manager-core`,
/// `wall_core::wall::Wall`, `wall_core::agent_views::AgentViews`, and the egui Agent View
/// companion cards.
pub struct WallAgents {
    views: AgentViews,
    #[cfg(feature = "egui-ui")]
    panel_state: AgentViewPanelState,
    control: Arc<(Mutex<WorkerControl>, Condvar)>,
    inbox: Arc<Mutex<WorkerInbox>>,
    feed_state: Arc<Mutex<FeedState>>,
    followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>>,
    shutdown_cancel: Arc<AtomicBool>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    synced_store_views: BTreeMap<String, AgentViewState>,
    synced_termd_rows: Vec<TermdTerminalStatus>,
    synced_stick_bottom: HashMap<String, bool>,
    scrolled_rows: HashMap<String, u64>,
    live_meta: HashMap<String, LiveTerminalMeta>,
    last_fleet: Option<FleetSnapshot>,
    last_agent_offers: HashMap<(String, String), AgentOffers>,
    /// Last projected fleet work (`tasks` / `decisions`), preserved across idle/outage transitions
    /// (with `stale = true`) so the topbar badge keeps the last known count per monolith1-d17 A.
    last_work: FleetWork,
    last_selected_item: Option<(ItemKind, String)>,
    /// `(session_gen, change_seq)` of the last snapshot/error pulled from `feed_state`,
    /// avoiding per-frame full `FleetSnapshot` clones while unchanged.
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
    deferred_session_reads: Vec<(String, Option<i64>, u64)>,
    last_notice: Option<String>,
    #[cfg(test)]
    delivered_messages: Vec<(FleetMessage, bool)>,
}

impl WallAgents {
    /// Start [`WallAgents`] with default CLI discovery (`PATH`, then `~/.local/bin/agent`).
    ///
    /// Spawns zero `agent` child processes until [`Self::pump`] observes an open Agent View, an
    /// agent terminal, or an open Sidebar/Palette.
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_options(WallAgentsOptions::default(), wake)
    }

    /// Start [`WallAgents`] with explicit [`WallAgentsOptions`].
    pub fn with_options(opts: WallAgentsOptions, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let control = Arc::new((Mutex::new(WorkerControl::default()), Condvar::new()));
        let inbox = Arc::new(Mutex::new(WorkerInbox::default()));
        let feed_state = Arc::new(Mutex::new(FeedState::default()));
        let followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let shutdown_cancel = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::new((Mutex::new(false), Condvar::new()));

        let control_bg = Arc::clone(&control);
        let inbox_bg = Arc::clone(&inbox);
        let feed_bg = Arc::clone(&feed_state);
        let followers_bg = Arc::clone(&followers);
        let shutdown_bg = Arc::clone(&shutdown_cancel);
        let done_bg = Arc::clone(&worker_done);

        let worker = thread::Builder::new()
            .name("wall-agents-worker".to_string())
            .spawn(move || {
                run_agents_worker(
                    opts,
                    control_bg,
                    inbox_bg,
                    feed_bg,
                    followers_bg,
                    shutdown_bg,
                    done_bg,
                    wake,
                )
            })
            .expect("spawning wall-agents-worker thread must succeed");

        Self {
            views: AgentViews::new(),
            #[cfg(feature = "egui-ui")]
            panel_state: AgentViewPanelState::new(),
            control,
            inbox,
            feed_state,
            followers,
            shutdown_cancel,
            worker_done,
            worker: Some(worker),
            synced_store_views: BTreeMap::new(),
            synced_termd_rows: Vec::new(),
            synced_stick_bottom: HashMap::new(),
            scrolled_rows: HashMap::new(),
            live_meta: HashMap::new(),
            last_fleet: None,
            last_agent_offers: HashMap::new(),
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
            #[cfg(test)]
            delivered_messages: Vec::new(),
        }
    }

    #[cfg(test)]
    fn delivered_messages(&self) -> &[(FleetMessage, bool)] {
        &self.delivered_messages
    }

    /// Whether the background worker is completely idle: not following the bus, zero in-flight
    /// `agent manage view` reads, no live `agent events` child, and no transcript followers.
    pub fn is_idle(&self) -> bool {
        let feed_idle = {
            let state = self.feed_state.lock().expect("feed state mutex poisoned");
            !state.active && state.in_flight_reads == 0 && state.follower_pid.is_none()
        };
        let followers_empty = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .is_empty();
        feed_idle && followers_empty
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
            fleet: self.last_fleet.as_ref(),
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
            fleet: self.last_fleet.as_ref(),
            live_meta: &self.live_meta,
        };
        self.views.set_stick_bottom(&host, id, at_bottom)
    }

    /// Latest notice emitted by [`AgentViews`] (e.g. refusing a scrollback jump while on the
    /// alternate screen), if any.
    pub fn take_notice(&mut self) -> Option<String> {
        self.last_notice.take()
    }

    /// Explicitly request that the `rmuxai` fleet follower start (e.g. before headless `wall.bus`
    /// or `wall.attach` when the Sidebar and Palette are closed).
    pub fn request_bus(&mut self) {
        self.bus_requested = true;
    }

    /// Record whether the topbar decision badge is currently shown on screen.
    ///
    /// Per `monolith1-d17` option A, the badge never wakes an idle feed on its own; when the feed
    /// is already running, showing the badge enables the `tasks`/`decisions` slices so the badge
    /// stays fresh, and while idle it dims the last known count.
    pub fn set_topbar_badge_shown(&mut self, shown: bool) {
        self.topbar_badge_shown = shown;
    }

    /// Record whether the host window is currently visible on screen (not occluded and not
    /// minimised or zero-sized; independent of key-window focus).
    ///
    /// While hidden, pixel-only fleet demand drops so the existing stop path tears down idle
    /// subprocesses; only pending non-visual demand (a hidden `wall.bus`/`wall.attach` awaiting
    /// its first snapshot/error, and on-demand/running actions) stays active. Any prior
    /// `bus_requested` flag from while visible is cleared on hide so attaching an agent never
    /// pins `agent events` alive forever while hidden. Transitions from hidden to visible arm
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

    /// Update the wall's `agent_hosts` filter at runtime (forwarding to `Model::set_hosts`,
    /// pruning removed hosts immediately, and restarting `events` / refreshing `manage view` when
    /// active; zero subprocesses are started while idle).
    pub fn set_host_filter(&mut self, filter: HostFilter) {
        let (lock, cvar) = &*self.control;
        let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
        ctrl.commands.push_back(WorkerCmd::SetHostFilter(filter));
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
                fleet: self.last_fleet.as_ref(),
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
                fleet: self.last_fleet.as_ref(),
                live_meta: &self.live_meta,
            };
            self.views.sync_termd_status(&host, &next_termd_rows);
            self.synced_termd_rows = next_termd_rows;
        }

        // 3. Reconcile WallStore's durable AgentViewState (`open`, `side`, `session`, `filters`).
        self.sync_store_into_views(wall);

        // 4. Pull the latest fleet snapshot / error from `FeedState` (driven by
        //    `agent_manager_core::Model` + `Follower` on `wall-agents-worker`).
        struct FeedUpdate {
            has_fresh_snapshot: bool,
            snapshot: Option<FleetSnapshot>,
            agent_offers: HashMap<(String, String), AgentOffers>,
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
                        agent_offers: state.agent_offers.clone(),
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
            // Per monolith1-d17 option A: while idle/unconfirmed, preserve the last known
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
                agent_offers,
                work,
                panel_data,
                error,
                down_since,
            } = *upd;
            let has_error = error.is_some();
            let reason = error.unwrap_or_default();
            if !self.visible && self.bus_requested && (has_fresh_snapshot || has_error) {
                // One-shot `wall.bus` / `wall.attach` invoked while hidden got its answer
                // (snapshot or error): let the keep-alive lapse so the feed returns to zero
                // processes instead of keeping `agent events` running while hidden.
                self.bus_requested = false;
            }
            if has_fresh_snapshot {
                if let Some(snap) = snapshot {
                    if down_since.is_none() {
                        self.fleet_seen_at = Some(SystemTime::now());
                    }
                    // Preserve last known work (marked stale) if the new feed session has not
                    // fetched tasks/decisions yet (monolith1-d17 option A).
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
                    let fleet_changed = self.last_fleet.as_ref() != Some(&snap)
                        || self.last_agent_offers != agent_offers;
                    let work_changed = self.last_work != effective_work;
                    if fleet_changed || reason != self.last_bus_reason {
                        let bus_snap =
                            fleet_snapshot_to_bus(&snap, &agent_offers, effective_work.clone());
                        wall.set_bus_snapshot(Some(bus_snap), reason.clone());
                        self.last_fleet = Some(snap);
                        self.last_agent_offers = agent_offers;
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
                    if wall.set_bus_stale(stale) {
                        bus_changed = true;
                    }
                }
            } else if !reason.is_empty() && reason != self.last_bus_reason {
                if let Some(prev) = &self.last_fleet {
                    let mut stale_work = self.last_work.clone();
                    if stale_work.known {
                        stale_work.stale = true;
                    }
                    self.last_work = stale_work.clone();
                    wall.set_bus_snapshot(
                        Some(fleet_snapshot_to_bus(
                            prev,
                            &self.last_agent_offers,
                            stale_work,
                        )),
                        reason.clone(),
                    );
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
                    let mapped: Vec<AgentSession> = sessions
                        .iter()
                        .filter_map(session_info_to_agent_session)
                        .collect();
                    let host = WallHostAdapter {
                        wall,
                        fleet: self.last_fleet.as_ref(),
                        live_meta: &self.live_meta,
                    };
                    self.views
                        .apply_session_list(&host, mapped, restart_follows);
                }
                WorkerEvent::SessionsError(err) => {
                    self.views.set_unavailable(Some(err));
                }
                WorkerEvent::ActionFinished { label, result } => {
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
                            fleet: self.last_fleet.as_ref(),
                            live_meta: &self.live_meta,
                        };
                        if let Err(e) = self.views.apply_read_jsonl(
                            &host,
                            &session_id,
                            &win.lines,
                            win.size,
                            until,
                        ) {
                            self.views.apply_read_error(&session_id, until, e);
                        }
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

        // 6. Drain live `agent transcript --follow` line batches without holding the map mutex
        //    across folding or follower cleanup.
        let active_followers: Vec<(String, Arc<LineFollower>)> = {
            let guard = self
                .followers
                .lock()
                .expect("agents followers mutex poisoned");
            let mut list: Vec<(String, Arc<LineFollower>)> = guard
                .iter()
                .map(|(sid, f)| (sid.clone(), Arc::clone(f)))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            list
        };
        let mut finished_sessions = Vec::new();
        for (session_id, follower) in active_followers {
            let batch = follower.take_batch();
            if !batch.lines.is_empty() {
                let host = WallHostAdapter {
                    wall,
                    fleet: self.last_fleet.as_ref(),
                    live_meta: &self.live_meta,
                };
                self.views
                    .apply_live_jsonl(&host, &session_id, &batch.lines);
            }
            if batch.ended {
                if let Some(err) = batch.error {
                    self.views.apply_follow_error(&session_id, err);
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
                } => {
                    if self.visible {
                        outbound_cmds.push(WorkerCmd::ReadSession {
                            session_id,
                            until,
                            tail_bytes,
                        });
                    } else if !self
                        .deferred_session_reads
                        .iter()
                        .any(|(sid, u, _)| sid == &session_id && *u == until)
                    {
                        self.deferred_session_reads
                            .push((session_id, until, tail_bytes));
                    }
                }
                AgentViewsEffect::FollowSession {
                    session_id,
                    from_byte,
                } => {
                    if self.visible {
                        outbound_cmds.push(WorkerCmd::FollowSession {
                            session_id,
                            from_byte,
                        });
                    }
                }
                AgentViewsEffect::UnfollowSession { session_id } => {
                    self.deferred_session_reads
                        .retain(|(sid, _, _)| sid != &session_id);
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
        if !any_open_view {
            self.deferred_session_reads.clear();
        } else if self.visible && !self.deferred_session_reads.is_empty() {
            let open_sids: HashSet<String> = wall
                .model()
                .order()
                .iter()
                .filter(|id| self.views.is_marked_open(id))
                .filter_map(|id| self.views.resolved_session_of(id).map(str::to_owned))
                .collect();
            for (session_id, until, tail_bytes) in self.deferred_session_reads.drain(..) {
                if open_sids.contains(&session_id) {
                    outbound_cmds.push(WorkerCmd::ReadSession {
                        session_id,
                        until,
                        tail_bytes,
                    });
                }
            }
        }

        // 9. Update worker demand flags (`want_fleet`, `want_sessions`, `want_work`,
        //    `wanted_tab_slice`) and wake the worker only when commands were queued or a demand
        //    flag changed. While the window is hidden (`!self.visible`), pixel-only demand drops
        //    to false/`None` and only `bus_requested` keeps the feed alive. `tasks`/`decisions`
        //    slices are wanted ONLY while visible, the agent feed runs, AND something shows work
        //    (docked Tasks/Decisions tab, topbar badge, or a team chip on screen). Non-work Fleet
        //    tabs (`sessions`, `friction`, `history`, `data`, `usage`) request their backing slice
        //    ONLY while visible and that tab is open.
        let fleet_panel = wall.fleet_panel().clone();
        let fleet_panel_open = fleet_panel.open;
        let want_fleet = if self.visible {
            any_open_view
                || self.any_agent_terminal(wall)
                || wall.store().sidebar().open
                || wall.palette_open()
                || fleet_panel_open
                || self.bus_requested
        } else {
            self.bus_requested
        };
        let want_sessions = self.visible && any_open_view;
        let shows_work = (fleet_panel_open && fleet_panel.tab.shows_work())
            || self.topbar_badge_shown
            || wall.has_team_chips();
        let want_work = self.visible && want_fleet && shows_work;
        let wanted_tab_slice = if self.visible && fleet_panel_open {
            fleet_tab_slice(fleet_panel.tab)
        } else {
            None
        };

        // When visible and a task or decision is selected inside the open Fleet panel, request its
        // full detail (`task show` / `decide show`) once so refs, notes, and decision notes populate.
        let next_selected = if self.visible && fleet_panel_open {
            match (fleet_panel.tab, fleet_panel.selected.as_deref()) {
                (FleetTab::Tasks, Some(id)) if !id.is_empty() => {
                    Some((ItemKind::Task, id.to_string()))
                }
                (FleetTab::Decisions, Some(id)) if !id.is_empty() => {
                    Some((ItemKind::Decision, id.to_string()))
                }
                _ => None,
            }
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
            if wall.note_message(&m.from, &m.to, &m.preview, Some(&m.at), arrived) > 0 {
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
            let has_cmds = !outbound_cmds.is_empty();
            ctrl.commands.extend(outbound_cmds);
            if demand_changed || has_cmds {
                cvar.notify_one();
            }
        }

        self.views.generation() != gen_before || bus_changed || wall_mutated
    }

    /// Execute a verb line, handling fleet action verbs (`wall.agent.{approve,deny,resume,revive,cleanup}`,
    /// `wall.task.{claim,update,done}`, `wall.decision.answer`, `wall.friction.resolve`,
    /// `wall.fleet.{backup,prune,untrack,track}`), stream-backed `wall.agent.*` verbs (`expand`,
    /// `collapse`, `show`, `jump`, `earlier`) against [`AgentViews`], and forwarding all other
    /// verbs to `wall`, then pumping any resulting state/effect transitions immediately.
    ///
    /// Non-blocking for UI callers: validated fleet actions run on a background thread and report
    /// their final outcome via `wall.notify` and `wall.fleet_data().last_action_output`.
    pub fn run_verb(&mut self, wall: &mut Wall, line: &str) -> CommandReply {
        let mut no_reply = None;
        if let FleetVerbDispatch::Immediate(reply) =
            self.try_run_fleet_action_verb(wall, line, &mut no_reply)
        {
            return reply;
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            return reply;
        }
        self.note_bus_verb(line);
        let reply = wall.run(line);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        reply
    }

    /// Execute a verb line with live [`ScreenLookup`] access without blocking the caller (for UI
    /// panel verbs dispatched on the main thread).
    pub fn run_verb_with_screens(
        &mut self,
        wall: &mut Wall,
        line: &str,
        screens: &dyn ScreenLookup,
    ) -> CommandReply {
        let mut no_reply = None;
        if let FleetVerbDispatch::Immediate(reply) =
            self.try_run_fleet_action_verb(wall, line, &mut no_reply)
        {
            return reply;
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            return reply;
        }
        self.note_bus_verb(line);
        let reply = wall.run_with_screens(line, screens);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        reply
    }

    /// Execute a verb line from the local control socket (`wallctl` / `app.rs::serve_control`),
    /// delivering the real [`CommandReply`] through `on_reply` (`A2`).
    ///
    /// Synchronous verbs and validation refusals answer immediately; fleet actions (including
    /// idle on-demand reads) defer `on_reply` to the dedicated action thread so `wallctl` waits
    /// for and receives the real outcome (read error, validation refusal, or CLI exit) without
    /// blocking the window thread or the `wall-agents-worker` thread.
    pub fn run_control_verb_with_screens(
        &mut self,
        wall: &mut Wall,
        line: &str,
        screens: &dyn ScreenLookup,
        on_reply: impl FnOnce(CommandReply) + Send + 'static,
    ) {
        let mut guard = Some(ControlReplyGuard::new(on_reply));
        match self.try_run_fleet_action_verb(wall, line, &mut guard) {
            FleetVerbDispatch::Deferred => return,
            FleetVerbDispatch::Immediate(reply) => {
                if let Some(g) = guard.take() {
                    g.send(reply);
                }
                return;
            }
            FleetVerbDispatch::NotHandled => {}
        }
        if let Some(reply) = self.try_run_stream_verb(wall, line) {
            let now = wall.now_ms();
            let _ = self.pump(wall, now);
            if let Some(g) = guard.take() {
                g.send(reply);
            }
            return;
        }
        self.note_bus_verb(line);
        let reply = wall.run_with_screens(line, screens);
        let now = wall.now_ms();
        let _ = self.pump(wall, now);
        if let Some(g) = guard.take() {
            g.send(reply);
        }
    }

    /// Test helper mirroring `wallctl`: dispatches via [`Self::run_control_verb_with_screens`]
    /// and waits on the control-reply channel (off the worker thread) for the real outcome.
    #[cfg(test)]
    pub(crate) fn run_control_verb_blocking(
        &mut self,
        wall: &mut Wall,
        line: &str,
    ) -> CommandReply {
        let (tx, rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        let lookup = wall_core::wall::screen_lookup(|_| None);
        self.run_control_verb_with_screens(wall, line, &lookup, move |r| {
            let _ = tx.send(r);
        });
        rx.recv()
            .expect("control verb reply channel must always deliver a CommandReply")
    }

    // ── egui panel integration (`#[cfg(feature = "egui-ui")]`) ───────────────

    /// Borrow the retained [`AgentViewPanelState`] owned by [`WallAgents`].
    #[cfg(feature = "egui-ui")]
    pub fn panel_state(&self) -> &AgentViewPanelState {
        &self.panel_state
    }

    /// Mutably borrow the retained [`AgentViewPanelState`] owned by [`WallAgents`].
    #[cfg(feature = "egui-ui")]
    pub fn panel_state_mut(&mut self) -> &mut AgentViewPanelState {
        &mut self.panel_state
    }

    /// Whether any mounted, unhidden terminal currently has an open Agent View card to draw (when
    /// single/group fullscreen is not active).
    pub fn has_open_views(&self, wall: &Wall) -> bool {
        if wall.fullscreen().active() {
            return false;
        }
        self.any_mounted_open_view(wall)
    }

    /// Build [`AgentViewPanelInput`] for the current frame in egui logical points
    /// (`PlacementUnits::Points`) from `wall`, the physical framebuffer `viewport_px`, and window
    /// `scale_factor`.
    #[cfg(feature = "egui-ui")]
    pub fn panel_input(
        &self,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
    ) -> AgentViewPanelInput {
        let sf = scale_factor.max(0.1);
        let vw = (f64::from(viewport_px.0) / sf).max(1.0);
        let vh = (f64::from(viewport_px.1) / sf).max(1.0);
        let camera = wall_core::camera::WallCamera::new(wall.camera().pose(), vw, vh);
        let shown_order = wall.model().shown_order();
        let host = WallHostAdapter {
            wall,
            fleet: self.last_fleet.as_ref(),
            live_meta: &self.live_meta,
        };
        AgentViewPanelInput::from_views(&host, &self.views, &camera, &shown_order)
    }

    /// Build [`AgentViewPanelInput`] and render all visible Agent View cards into `ctx` using
    /// `self.panel_state`, appending any emitted verb lines to `out_verbs`.
    #[cfg(feature = "egui-ui")]
    pub fn show_panel(
        &mut self,
        ctx: &egui::Context,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
        out_verbs: &mut Vec<String>,
    ) {
        let input = self.panel_input(wall, viewport_px, scale_factor);
        super::panels::agent_view::show(ctx, &mut self.panel_state, &input, out_verbs);
    }

    /// Apply side outputs from `self.panel_state` (`take_clicked_focus_id`,
    /// `take_stick_bottom_changes`) and execute `verbs` after the egui pass completes.
    #[cfg(feature = "egui-ui")]
    pub fn apply_own_panel_outputs(&mut self, wall: &mut Wall, verbs: &[String]) -> bool {
        let mut state = std::mem::take(&mut self.panel_state);
        let changed = self.apply_panel_outputs(wall, &mut state, verbs);
        self.panel_state = state;
        changed
    }

    /// Apply side outputs from an explicit [`AgentViewPanelState`] (`take_clicked_focus_id` ->
    /// `terminal.focus <id>`, `take_stick_bottom_changes` -> [`AgentViews::set_stick_bottom`])
    /// and execute emitted `verbs`, returning `true` if `wall` or `AgentViews` state changed.
    #[cfg(feature = "egui-ui")]
    pub fn apply_panel_outputs(
        &mut self,
        wall: &mut Wall,
        panel_state: &mut AgentViewPanelState,
        verbs: &[String],
    ) -> bool {
        let mut changed = false;

        if let Some(focus_id) = panel_state.take_clicked_focus_id() {
            if wall.terminal(&focus_id).is_some() && wall.focused_id() != Some(focus_id.as_str()) {
                let _ = wall.run(["terminal.focus", focus_id.as_str()]);
                changed = true;
            }
        }

        let stick_changes = panel_state.take_stick_bottom_changes();
        if !stick_changes.is_empty() {
            let gen_before = self.views.generation();
            {
                let host = WallHostAdapter {
                    wall,
                    fleet: self.last_fleet.as_ref(),
                    live_meta: &self.live_meta,
                };
                for (id, at_bottom) in &stick_changes {
                    let _ = self.views.set_stick_bottom(&host, id, *at_bottom);
                }
            }
            for (id, at_bottom) in stick_changes {
                if wall.terminal(&id).is_some() {
                    let mode = if at_bottom { "on" } else { "off" };
                    let _ = wall.run(["wall.agent.follow", id.as_str(), mode]);
                    self.synced_stick_bottom.insert(id, at_bottom);
                }
            }
            if self.views.generation() != gen_before {
                changed = true;
            }
        }

        for line in verbs {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let _ = self.run_verb(wall, trimmed);
            changed = true;
        }

        let now = wall.now_ms();
        if self.pump(wall, now) {
            changed = true;
        }
        changed
    }

    /// Stop the background worker, bus follower, in-flight view reads, and all active transcript
    /// followers cleanly, bounding the wait so `Drop` never blocks the window thread indefinitely.
    pub fn shutdown(&mut self) {
        self.shutdown_cancel.store(true, Ordering::Relaxed);
        {
            let (lock, cvar) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.stopped = true;
            ctrl.want_fleet = false;
            ctrl.want_sessions = false;
            ctrl.commands.clear();
            cvar.notify_all();
        }
        let followers: Vec<Arc<LineFollower>> = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for f in followers {
            f.stop();
        }
        if let Some(handle) = self.worker.take() {
            let deadline = Instant::now() + SHUTDOWN_JOIN_BOUND;
            let (lock, cvar) = &*self.worker_done;
            let mut done = lock.lock().expect("worker done mutex poisoned");
            while !*done {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, _) = cvar
                    .wait_timeout(done, remaining)
                    .expect("worker done condvar poisoned");
                done = next;
            }
            if *done {
                drop(done);
                let _ = handle.join();
            } else {
                log::warn!("wall-agents-worker did not stop within {SHUTDOWN_JOIN_BOUND:?}; detaching on shutdown");
            }
        }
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
            fleet: self.last_fleet.as_ref(),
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
            fleet: self.last_fleet.as_ref(),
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
            fleet: self.last_fleet.as_ref(),
            live_meta: &self.live_meta,
        };
        wall.model()
            .order()
            .iter()
            .any(|id| self.views.is_open(&host, id))
    }

    fn any_agent_terminal(&self, wall: &Wall) -> bool {
        for id in wall.model().order() {
            if id.starts_with("gx-") || id.starts_with("agent-") {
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

    fn note_bus_verb(&mut self, line: &str) {
        let decoded = decode_verb_line(line);
        let words = decoded.words();
        let head = words.first().map_or("", String::as_str);
        let sub = words.get(1).map_or("", String::as_str);
        if matches!(head, "wall.bus" | "wall.attach")
            || (head == "wall" && matches!(sub, "bus" | "attach"))
        {
            self.bus_requested = true;
        }
    }

    /// First-class `wall.*` fleet/agent/task/decision/friction action verbs (replacing the
    /// retired `wall.agent.manage` and `MANAGE_ACTIONS` — zero aliases).
    ///
    /// Decodes `call <b64>` bundles first, validates every action against the live
    /// `agent-manager-core` [`View`] via `agent_manager_core::commands::*` (or performs one
    /// bounded on-demand read when idle/stale), and hands the action to its dedicated thread.
    /// When `control_reply` is `Some`, the reply is deferred to that thread so `wallctl` hears
    /// the real outcome without blocking the window or worker thread (`A2`).
    fn try_run_fleet_action_verb(
        &mut self,
        wall: &mut Wall,
        line: &str,
        control_reply: &mut Option<ControlReplyGuard>,
    ) -> FleetVerbDispatch {
        let decoded = decode_verb_line(line);
        let Some((canonical, head_len)) = match_fleet_action_verb(decoded.words()) else {
            return FleetVerbDispatch::NotHandled;
        };

        let raw_after_verb = match &decoded {
            DecodedVerb::Argv(_) => None,
            DecodedVerb::RawLine { raw, .. } => Some(skip_verb_words(raw, head_len)),
        };
        let args = &decoded.words()[head_len..];

        let parsed = match parse_fleet_action(canonical, args, raw_after_verb) {
            Ok(p) => p,
            Err(err) => return FleetVerbDispatch::Immediate(CommandReply::err(err)),
        };

        let (view_opt, view_healthy, work_stale, loaded_slices) = {
            let state = self.feed_state.lock().expect("feed state mutex poisoned");
            (
                state.view.clone(),
                state.view_healthy,
                state.work_stale,
                state.loaded_slices.clone(),
            )
        };

        let needed = parsed.needed_slices();
        let live_ready = view_opt.is_some()
            && view_healthy
            && (!parsed.needs_fresh_work() || !work_stale)
            && needed.iter().all(|s| loaded_slices.contains(s));

        if live_ready {
            let validation = ActionValidationContext {
                view: view_opt.as_ref(),
                view_healthy,
                work_stale,
                loaded_slices: &loaded_slices,
            };
            let built = match validate_parsed_fleet_action(&parsed, &validation) {
                Ok(v) => v,
                Err(err) => return FleetVerbDispatch::Immediate(CommandReply::err(err)),
            };
            if built.clears_prune_preview {
                wall.set_fleet_prune_preview(None);
            }
            let deferred = control_reply.take();
            let is_deferred = deferred.is_some();
            {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.commands.push_back(WorkerCmd::RunAction {
                    label: built.label.clone(),
                    args: built.cli_args,
                    refresh_slices: built.refresh_slices,
                    prune_preview_days: built.prune_preview_days,
                    is_mutation: built.is_mutation,
                    reply: deferred,
                });
                cvar.notify_one();
            }
            return if is_deferred {
                FleetVerbDispatch::Deferred
            } else {
                FleetVerbDispatch::Immediate(CommandReply::ok(
                    format!("{}: asked", built.label),
                    None,
                ))
            };
        }

        // V1 + A4: When panels are closed (idle) or the verb's slices are unloaded/stale, perform
        // one bounded on-demand `manage view` read of just those slices (no bus follower),
        // validate, execute if allowed, and return to idle (zero background processes). Only clear
        // an existing UI prune preview when `clears_prune_preview()` is true (not for plain
        // `wallctl wall.fleet.prune <days> --dry-run`).
        if parsed.clears_prune_preview() {
            wall.set_fleet_prune_preview(None);
        }
        let label = parsed.human_label();
        let deferred = control_reply.take();
        let is_deferred = deferred.is_some();
        {
            let (lock, cvar) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.commands.push_back(WorkerCmd::RunActionOnDemand {
                parsed: Box::new(parsed),
                reply: deferred,
            });
            cvar.notify_one();
        }
        if is_deferred {
            FleetVerbDispatch::Deferred
        } else {
            FleetVerbDispatch::Immediate(CommandReply::ok(format!("{label}: asked"), None))
        }
    }

    fn try_run_stream_verb(&mut self, wall: &Wall, line: &str) -> Option<CommandReply> {
        let decoded = decode_verb_line(line);
        let words = decoded.words();
        let first = words.first()?.as_str();
        let (canonical, args): (&str, &[String]) = match first {
            "wall.agent.expand"
            | "wall.agent.collapse"
            | "wall.agent.show"
            | "wall.agent.jump"
            | "wall.agent.earlier" => (first, &words[1..]),
            "wall" if words.get(1).map(String::as_str) == Some("agent") => {
                match words.get(2).map(String::as_str) {
                    Some("expand") => ("wall.agent.expand", &words[3..]),
                    Some("collapse") => ("wall.agent.collapse", &words[3..]),
                    Some("show") => ("wall.agent.show", &words[3..]),
                    Some("jump") => ("wall.agent.jump", &words[3..]),
                    Some("earlier") => ("wall.agent.earlier", &words[3..]),
                    _ => return None,
                }
            }
            _ => return None,
        };

        let result: Result<CommandReply, String> = (|| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Err("name a terminal".to_string());
            };
            if wall.terminal(id).is_none() {
                return Err(format!("no terminal '{id}'"));
            }
            let host = WallHostAdapter {
                wall,
                fleet: self.last_fleet.as_ref(),
                live_meta: &self.live_meta,
            };
            match canonical {
                "wall.agent.expand" | "wall.agent.collapse" => {
                    let expand = canonical == "wall.agent.expand";
                    let cats = args.get(1..).unwrap_or(&[]);
                    let out = self.views.set_bulk_expanded(&host, id, expand, cats)?;
                    let word = if expand { "expanded" } else { "collapsed" };
                    let payload = AgentBulkExpandResult {
                        changed: out.changed,
                    };
                    Ok(CommandReply::ok(
                        format!("{word} {} event(s) on {id}", out.changed),
                        Some(json!(payload)),
                    ))
                }
                "wall.agent.show" => {
                    let event_id = args.get(1).map_or("", String::as_str);
                    let how = args.get(2).map_or("toggle", String::as_str);
                    if how == "full" {
                        self.views.toggle_event(&host, id, event_id, "on")?;
                        self.views.show_full_body(&host, id, event_id)?;
                        return Ok(CommandReply::ok(
                            format!("expanded full body of {event_id} on {id}"),
                            Some(json!({
                                "id": id,
                                "eventId": event_id,
                                "expanded": true,
                                "full": true,
                            })),
                        ));
                    }
                    if !matches!(how, "toggle" | "on" | "off") {
                        return Err(format!("show takes toggle|on|off|full, not '{how}'"));
                    }
                    let out = self.views.toggle_event(&host, id, event_id, how)?;
                    let word = if out.expanded {
                        "expanded"
                    } else {
                        "collapsed"
                    };
                    let payload = AgentToggleEventResult {
                        event_id: out.event_id,
                        expanded: out.expanded,
                    };
                    Ok(CommandReply::ok(
                        format!("{word} {event_id} on {id}"),
                        Some(json!(payload)),
                    ))
                }
                "wall.agent.jump" => {
                    let target = args.get(1).map_or("live", String::as_str);
                    let out = self.views.jump(&host, id, target)?;
                    let event_id_str = out.event_id.clone().unwrap_or_default();
                    let msg = if out.live {
                        format!("{id} scrolled to live")
                    } else {
                        format!("{id} jumped to {event_id_str} (offset {})", out.offset)
                    };
                    let payload = AgentJumpResult {
                        live: out.live,
                        event_id: event_id_str,
                        offset: usize::try_from(out.offset).unwrap_or(usize::MAX),
                    };
                    Ok(CommandReply::ok(msg, Some(json!(payload))))
                }
                "wall.agent.earlier" => {
                    let ticket = self.views.request_load_earlier(&host, id)?;
                    let queued = usize::from(ticket.until.is_some());
                    let payload = AgentEarlierResult { loaded: queued };
                    let msg = if ticket.until.is_some() {
                        format!("loading earlier events on {id}")
                    } else {
                        format!("loaded 0 earlier event(s) on {id}")
                    };
                    Ok(CommandReply::ok(msg, Some(json!(payload))))
                }
                _ => unreachable!("matched canonical stream verb above"),
            }
        })();

        Some(match result {
            Ok(reply) => reply,
            Err(msg) => CommandReply::err(redact_relay_secrets(&msg)),
        })
    }
}

impl Drop for WallAgents {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Decoded representation of a verb invocation before fleet/stream dispatch.
enum DecodedVerb {
    /// Came from a `call <b64>` bundle (unwrapped up to 3 levels); each element is an exact argv
    /// item with no extra quote stripping.
    Argv(Vec<String>),
    /// Came from a raw command line string; preserves the raw line so verbatim tails after `--`
    /// (e.g. `wall.decision.answer <id> [--option <key>] -- <verbatim text>`) keep quotes,
    /// backslashes, whitespace, and leading `-` intact.
    RawLine { words: Vec<String>, raw: String },
}

impl DecodedVerb {
    fn words(&self) -> &[String] {
        match self {
            Self::Argv(v) => v,
            Self::RawLine { words, .. } => words,
        }
    }
}

/// Decode a verb line, unwrapping a single `call <b64>` bundle so fleet and stream verbs work
/// identically whether sent as a plain line or as a `call` bundle. Matches `CommandRouter`'s
/// rule: nested `call`-in-`call` is NOT unwrapped (left for `CommandRouter` to refuse with
/// `"ERR: call cannot wrap call"`).
fn decode_verb_line(line: &str) -> DecodedVerb {
    let words = split_verb_words(line);
    if words.len() == 2 && words[0].eq_ignore_ascii_case("call") {
        if let Some(cur) = decode_call_invocation(&words[1]) {
            if !cur
                .first()
                .is_some_and(|head| head.eq_ignore_ascii_case("call"))
            {
                return DecodedVerb::Argv(cur);
            }
        }
    }
    DecodedVerb::RawLine {
        words,
        raw: line.to_string(),
    }
}

fn match_fleet_action_verb(words: &[String]) -> Option<(&'static str, usize)> {
    let first = words.first()?.as_str();
    match first {
        "wall.agent.approve" => Some(("wall.agent.approve", 1)),
        "wall.agent.deny" => Some(("wall.agent.deny", 1)),
        "wall.agent.resume" => Some(("wall.agent.resume", 1)),
        "wall.agent.revive" => Some(("wall.agent.revive", 1)),
        "wall.agent.cleanup" => Some(("wall.agent.cleanup", 1)),
        "wall.task.claim" => Some(("wall.task.claim", 1)),
        "wall.task.update" => Some(("wall.task.update", 1)),
        "wall.task.done" => Some(("wall.task.done", 1)),
        "wall.decision.answer" => Some(("wall.decision.answer", 1)),
        "wall.friction.resolve" => Some(("wall.friction.resolve", 1)),
        "wall.fleet.backup" => Some(("wall.fleet.backup", 1)),
        "wall.fleet.prune" => Some(("wall.fleet.prune", 1)),
        "wall.fleet.untrack" => Some(("wall.fleet.untrack", 1)),
        "wall.fleet.track" => Some(("wall.fleet.track", 1)),
        "wall" => match (
            words.get(1).map(String::as_str),
            words.get(2).map(String::as_str),
        ) {
            (Some("agent"), Some("approve")) => Some(("wall.agent.approve", 3)),
            (Some("agent"), Some("deny")) => Some(("wall.agent.deny", 3)),
            (Some("agent"), Some("resume")) => Some(("wall.agent.resume", 3)),
            (Some("agent"), Some("revive")) => Some(("wall.agent.revive", 3)),
            (Some("agent"), Some("cleanup")) => Some(("wall.agent.cleanup", 3)),
            (Some("task"), Some("claim")) => Some(("wall.task.claim", 3)),
            (Some("task"), Some("update")) => Some(("wall.task.update", 3)),
            (Some("task"), Some("done")) => Some(("wall.task.done", 3)),
            (Some("decision"), Some("answer")) => Some(("wall.decision.answer", 3)),
            (Some("friction"), Some("resolve")) => Some(("wall.friction.resolve", 3)),
            (Some("fleet"), Some("backup")) => Some(("wall.fleet.backup", 3)),
            (Some("fleet"), Some("prune")) => Some(("wall.fleet.prune", 3)),
            (Some("fleet"), Some("untrack")) => Some(("wall.fleet.untrack", 3)),
            (Some("fleet"), Some("track")) => Some(("wall.fleet.track", 3)),
            _ => None,
        },
        _ => None,
    }
}

/// Skip `count` tokens from `raw` using the same quoting rules as [`split_verb_words`] and return
/// the exact untouched remainder slice.
fn skip_verb_words(raw: &str, count: usize) -> &str {
    if count == 0 {
        return raw;
    }
    let mut skipped = 0usize;
    let mut in_word = false;
    let mut in_quote = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            in_word = true;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            in_word = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            in_word = true;
            continue;
        }
        if ch.is_whitespace() && !in_quote {
            if in_word {
                skipped += 1;
                in_word = false;
                if skipped == count {
                    return &raw[idx..];
                }
            }
            continue;
        }
        in_word = true;
    }
    ""
}

/// Split `after_verb` into `(prefix_words_before_dd, verbatim_tail_after_dd)` at the first
/// unquoted `--` token. Everything after `--` (minus the single separating whitespace character)
/// is returned untouched without quote stripping, backslash unescaping, or whitespace collapsing.
fn split_before_double_dash(after_verb: &str) -> Result<(Vec<String>, &str), String> {
    let mut words = Vec::new();
    let bytes = after_verb.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Skip whitespace before the next token.
        let ch = after_verb[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        // Check for an unquoted `--` delimiter token.
        if after_verb[i..].starts_with("--") {
            let after_dd = i + 2;
            if after_dd == after_verb.len() {
                return Ok((words, ""));
            }
            if let Some(next_ch) = after_verb[after_dd..].chars().next() {
                if next_ch.is_whitespace() {
                    return Ok((words, &after_verb[after_dd + next_ch.len_utf8()..]));
                }
            }
        }
        // Parse one prefix word using `split_verb_words` rules.
        let mut cur = String::new();
        let mut in_quote = false;
        let mut escaped = false;
        while i < after_verb.len() {
            let c = after_verb[i..].chars().next().unwrap();
            i += c.len_utf8();
            if escaped {
                match c {
                    'n' => cur.push('\n'),
                    't' => cur.push('\t'),
                    other => cur.push(other),
                }
                escaped = false;
                continue;
            }
            if c == '\\' {
                escaped = true;
                continue;
            }
            if c == '"' {
                in_quote = !in_quote;
                continue;
            }
            if c.is_whitespace() && !in_quote {
                break;
            }
            cur.push(c);
        }
        if !cur.is_empty() {
            words.push(cur);
        }
    }
    Err("usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>".to_string())
}

/// Maximum number of bytes retained from `agent manage prune --dry-run` stdout before truncation,
/// so a huge dry-run output cannot bloat `Wall` or egui confirmation layouts (`V3`).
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

enum FleetVerbDispatch {
    NotHandled,
    Immediate(CommandReply),
    Deferred,
}

#[derive(Clone, Copy, Debug)]
enum ActionExecMode {
    /// Read-only dry-run: bounded by `view_read_timeout` (15 s) with immediate kill on timeout.
    BoundedRead { timeout: Duration },
    /// Mutating action (prune, backup, approve/deny, task/decision/friction, remote SSH, etc.):
    /// stdout/stderr go to private unlinked temp files (no pipes, so closing the wall never
    /// triggers SIGPIPE/EPIPE and a daemonized `ssh ControlPersist` master holding stderr open
    /// never blocks EOF or hides real error text), never SIGKILLed at 15 s, and never signalled
    /// on wall shutdown. Only the long 10-minute safety ceiling sends `SIGTERM` first with a
    /// grace period before escalating to `SIGKILL` on the whole process group, reaping the
    /// leader, and reporting `"interrupted, state unknown"` (`A1`).
    Mutation {
        timeout: Duration,
        term_grace: Duration,
    },
}

fn format_timeout_duration(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else {
        format!("{}s", d.as_secs())
    }
}

/// Private (`0o600`, `O_CLOEXEC`, `O_APPEND`) temp file used to capture a mutating child's stdout
/// or stderr.
///
/// On Unix the path is unlinked immediately after `O_CREAT | O_EXCL` creation:
/// - Opened with `O_APPEND` and read via `FileExt::read_at` (`pread`), so reading from the wall
///   never moves the shared open-file-description offset and late grandchild writes always append
///   at EOF instead of overwriting earlier error text.
/// - If the wall exits while the mutation is still running, the child's inherited fd continues
///   writing to the unlinked inode with zero `SIGPIPE`/`EPIPE`, and the kernel reclaims the inode
///   automatically when the child finishes (zero orphan temp files).
/// - If a daemonized grandchild (such as an `ssh ControlPersist` master) keeps stderr open after
///   the leader exits, reading via `pread` returns all written bytes immediately with zero
///   blocking and zero leaked reader threads.
struct MutationCaptureFile {
    file: std::fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(unix)]
fn read_at_up_to(file: &std::fs::File, mut offset: u64, limit: usize) -> Vec<u8> {
    use std::os::unix::fs::FileExt as _;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    while out.len() < limit {
        let want = chunk.len().min(limit - out.len());
        match file.read_at(&mut chunk[..want], offset) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                offset = offset.saturating_add(n as u64);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

impl MutationCaptureFile {
    fn create(tag: &str) -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for retry in 0..16u32 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("g3d-wall-mut-{pid}-{seq}-{retry}-{tag}.tmp"));
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).append(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(file) => {
                    #[cfg(unix)]
                    {
                        let _ = std::fs::remove_file(&path);
                        return Ok(Self { file });
                    }
                    #[cfg(not(unix))]
                    {
                        return Ok(Self { file, path });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temp file for mutation output",
        ))
    }

    fn stdio_for_child(&self) -> std::io::Result<Stdio> {
        self.file.try_clone().map(Stdio::from)
    }

    /// Read at most the first `max_bytes` from offset 0 without mutating the shared file offset
    /// (`pread` on Unix), trimming any split trailing UTF-8 sequence at the cut boundary so
    /// truncation never leaves a synthetic `U+FFFD`, and appending a truncation marker if more
    /// bytes were written.
    fn read_head_capped(&self, max_bytes: usize) -> String {
        #[cfg(unix)]
        let mut buf = read_at_up_to(&self.file, 0, max_bytes.saturating_add(1));
        #[cfg(not(unix))]
        let mut buf = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut f = match self.file.try_clone() {
                Ok(f) => f,
                Err(_) => return String::new(),
            };
            if f.seek(SeekFrom::Start(0)).is_err() {
                return String::new();
            }
            let mut b = Vec::new();
            let _ = f
                .take((max_bytes as u64).saturating_add(1))
                .read_to_end(&mut b);
            b
        };
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
        }
        let slice = if truncated {
            trim_trailing_incomplete_utf8(&buf)
        } else {
            &buf
        };
        let mut text = String::from_utf8_lossy(slice).into_owned();
        if truncated {
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str("… (output truncated)");
        }
        text
    }

    /// Read at most the LAST `max_bytes` without mutating the shared file offset (`pread` from
    /// `len - max_bytes` on Unix), since the final error lines on stderr matter most.
    fn read_tail_capped(&self, max_bytes: usize) -> String {
        let len = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(max_bytes as u64);
        let truncated = start > 0;
        #[cfg(unix)]
        let buf = read_at_up_to(&self.file, start, max_bytes);
        #[cfg(not(unix))]
        let buf = {
            use std::io::{Read as _, Seek as _, SeekFrom};
            let mut f = match self.file.try_clone() {
                Ok(f) => f,
                Err(_) => return String::new(),
            };
            if f.seek(SeekFrom::Start(start)).is_err() {
                return String::new();
            }
            let mut b = Vec::new();
            let _ = f.take(max_bytes as u64).read_to_end(&mut b);
            b
        };
        let slice = if truncated {
            trim_leading_utf8_continuations(&buf)
        } else {
            &buf
        };
        let text = String::from_utf8_lossy(slice);
        if truncated {
            format!("… (earlier stderr omitted)\n{text}")
        } else {
            text.into_owned()
        }
    }
}

/// Drop a trailing incomplete UTF-8 sequence created by truncating raw bytes at an arbitrary byte
/// boundary (at most 3 bytes), preserving any genuine invalid UTF-8 earlier in the slice.
fn trim_trailing_incomplete_utf8(bytes: &[u8]) -> &[u8] {
    let mut i = bytes.len();
    let min_i = bytes.len().saturating_sub(3);
    while i > min_i && (bytes[i - 1] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
    }
    if i > 0 {
        let lead = i - 1;
        if let Err(e) = std::str::from_utf8(&bytes[lead..]) {
            if e.valid_up_to() == 0 && e.error_len().is_none() {
                return &bytes[..lead];
            }
        }
    }
    bytes
}

/// Drop leading UTF-8 continuation bytes (`10xxxxxx`, at most 3 bytes) created by slicing into the
/// middle of a multi-byte character when reading a file tail. Note that without scanning from byte
/// 0 this can unavoidably also drop up to 3 genuine stray continuation bytes if invalid UTF-8
/// happens to sit right at the tail cut boundary.
fn trim_leading_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut skip = 0;
    while skip < bytes.len().min(3) && (bytes[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    &bytes[skip..]
}

#[cfg(not(unix))]
impl Drop for MutationCaptureFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn format_action_control_reply(label: &str, result: &Result<String, String>) -> CommandReply {
    match result {
        Ok(stdout) => {
            let trimmed = stdout.trim();
            if trimmed.is_empty() {
                CommandReply::ok(format!("{label}: ok"), None)
            } else if trimmed.contains('\n') {
                CommandReply::ok(
                    format!("{label}:\n{}", cap_prune_preview_output(trimmed)),
                    None,
                )
            } else {
                CommandReply::ok(format!("{label}: {trimmed}"), None)
            }
        }
        Err(err) => {
            let trimmed = err.trim();
            if trimmed.starts_with(label) {
                CommandReply::err(trimmed)
            } else {
                CommandReply::err(format!("{label}: {trimmed}"))
            }
        }
    }
}

/// Run an `agent` action command according to its [`ActionExecMode`]:
/// - `BoundedRead` (dry-run prune) uses the bounded 15 s `run_view_process` path (`V3`).
/// - `Mutation` (real prune, backup, approve/deny, task/decision/friction, remote SSH) redirects
///   stdout/stderr to private unlinked temp files (zero `SIGPIPE`/`EPIPE` on wall exit, zero
///   blocking on a daemonized `ssh ControlPersist` grandchild holding stderr open, zero reader
///   threads), never gets SIGKILLed at 15 s, and is never signalled on wall shutdown. Only on the
///   10-minute safety ceiling does it send `SIGTERM` first with a grace period, then `SIGKILL` the
///   whole process group (even if the leader exited early leaving children behind), reap the
///   leader, and report `"interrupted, state unknown"` (`A1`).
fn run_action_process(
    cli: &ManagerAgentCli,
    args: &[String],
    label: &str,
    mode: ActionExecMode,
    shutdown_cancel: &AtomicBool,
) -> Result<String, String> {
    match mode {
        ActionExecMode::BoundedRead { timeout } => {
            let no_cancel = AtomicBool::new(false);
            let (ok, stdout, stderr) =
                run_view_process(cli, args, label, timeout, &no_cancel, shutdown_cancel)?;
            if ok {
                Ok(stdout)
            } else {
                let why = if !stderr.trim().is_empty() {
                    stderr.trim()
                } else if !stdout.trim().is_empty() {
                    stdout.trim()
                } else {
                    "agent command failed"
                };
                Err(why.to_string())
            }
        }
        ActionExecMode::Mutation {
            timeout,
            term_grace,
        } => {
            let Some(agent) = cli.agent.as_deref() else {
                return Err("no agent binary configured".to_string());
            };
            let out_cap = MutationCaptureFile::create("out")
                .map_err(|e| format!("{label}: could not create stdout temp file: {e}"))?;
            let err_cap = MutationCaptureFile::create("err")
                .map_err(|e| format!("{label}: could not create stderr temp file: {e}"))?;
            let child_stdout = out_cap
                .stdio_for_child()
                .map_err(|e| format!("{label}: could not clone stdout temp file: {e}"))?;
            let child_stderr = err_cap
                .stdio_for_child()
                .map_err(|e| format!("{label}: could not clone stderr temp file: {e}"))?;

            let mut cmd = Process::new(agent);
            cmd.args(&cli.prefix_args)
                .args(args)
                .env("NO_COLOR", "1")
                .stdin(Stdio::null())
                .stdout(child_stdout)
                .stderr(child_stderr);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                cmd.process_group(0);
            }
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("couldn't run {}: {e}", agent.display()))?;
            let child_pid = child.id();

            let start = Instant::now();
            loop {
                #[cfg(unix)]
                let exited = match child_exited_without_reaping(child_pid) {
                    Ok(done) => done,
                    Err(e) => {
                        if e.raw_os_error() == Some(libc::ECHILD) {
                            return Err(format!("{label} wait failed: {e}"));
                        }
                        let _ =
                            terminate_and_reap_mutation_child(&mut child, child_pid, term_grace);
                        return Err(format!("{label} wait failed: {e}"));
                    }
                };
                #[cfg(not(unix))]
                let mut reaped_status: Option<std::process::ExitStatus> = None;
                #[cfg(not(unix))]
                let exited = match child.try_wait() {
                    Ok(Some(status)) => {
                        reaped_status = Some(status);
                        true
                    }
                    Ok(None) => false,
                    Err(e) => {
                        let _ =
                            terminate_and_reap_mutation_child(&mut child, child_pid, term_grace);
                        return Err(format!("{label} wait failed: {e}"));
                    }
                };
                if exited {
                    #[cfg(unix)]
                    let status = child
                        .wait()
                        .map_err(|e| format!("{label} reap failed: {e}"))?;
                    #[cfg(not(unix))]
                    let status = reaped_status.expect("exited non-unix child has status");
                    let stdout = out_cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES);
                    let stderr = err_cap.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
                    if status.success() {
                        return Ok(stdout);
                    }
                    let why = if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else if !stdout.trim().is_empty() {
                        stdout.trim()
                    } else {
                        "agent command failed"
                    };
                    return Err(why.to_string());
                }
                if start.elapsed() >= timeout {
                    if let Err(e) =
                        terminate_and_reap_mutation_child(&mut child, child_pid, term_grace)
                    {
                        return Err(format!(
                            "{label}: timed out after {} (terminate failed: {e}; state unknown)",
                            format_timeout_duration(timeout)
                        ));
                    }
                    return Err(format!(
                        "{label}: timed out after {} (interrupted, state unknown)",
                        format_timeout_duration(timeout)
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Syntactically parsed first-class fleet/agent/task/decision/friction action, independent of
/// whether validation runs against an already-loaded live [`View`] or an on-demand bounded read.
#[derive(Clone, Debug)]
enum ParsedFleetAction {
    AgentApproveDeny {
        verb: &'static str,
        sub: &'static str,
        target: String,
        expect: Option<String>,
    },
    AgentLifecycle {
        verb: &'static str,
        sub: &'static str,
        target: String,
    },
    TaskClaim {
        id: String,
        as_owner: Option<String>,
    },
    TaskUpdate {
        id: String,
        state: Option<String>,
        release: bool,
        unblock: bool,
        block_reason: Option<String>,
        note: Option<String>,
    },
    TaskDone {
        id: String,
        note: Option<String>,
    },
    DecisionAnswer {
        id: String,
        option: String,
        verbatim_text: String,
    },
    FrictionResolve {
        id: u64,
        note: String,
    },
    FleetBackup,
    FleetPrune {
        days: u32,
        dry_run: bool,
        ui_preview: bool,
    },
    FleetUntrack {
        force: bool,
        keys: Vec<String>,
    },
    FleetTrack {
        keys: Vec<String>,
    },
}

impl ParsedFleetAction {
    fn needed_slices(&self) -> Vec<Slice> {
        match self {
            Self::AgentApproveDeny { .. }
            | Self::AgentLifecycle { .. }
            | Self::FleetBackup
            | Self::FleetPrune { .. } => vec![Slice::Agents],
            Self::TaskClaim { .. } | Self::TaskUpdate { .. } | Self::TaskDone { .. } => {
                vec![Slice::Tasks, Slice::Decisions]
            }
            Self::DecisionAnswer { .. } => vec![Slice::Decisions],
            Self::FrictionResolve { .. } => vec![Slice::Friction],
            Self::FleetUntrack { .. } | Self::FleetTrack { .. } => vec![Slice::Sessions],
        }
    }

    fn needs_fresh_work(&self) -> bool {
        matches!(
            self,
            Self::TaskClaim { .. }
                | Self::TaskUpdate { .. }
                | Self::TaskDone { .. }
                | Self::DecisionAnswer { .. }
        )
    }

    fn human_label(&self) -> String {
        match self {
            Self::AgentApproveDeny { sub, target, .. }
            | Self::AgentLifecycle { sub, target, .. } => format!("agent {sub} {target}"),
            Self::TaskClaim { id, .. } => format!("task claim {id}"),
            Self::TaskUpdate {
                id,
                block_reason: Some(_),
                ..
            } => format!("task block {id}"),
            Self::TaskUpdate { id, .. } => format!("task update {id}"),
            Self::TaskDone { id, .. } => format!("task done {id}"),
            Self::DecisionAnswer { id, .. } => format!("stage decision answer {id}"),
            Self::FrictionResolve { id, .. } => format!("friction resolve #{id}"),
            Self::FleetBackup => "manage backup".to_string(),
            Self::FleetPrune {
                days,
                dry_run: true,
                ..
            } => format!("manage prune >{days}d (dry-run)"),
            Self::FleetPrune {
                days,
                dry_run: false,
                ..
            } => format!("manage prune >{days}d"),
            Self::FleetUntrack { keys, .. } => format!("untrack {} session(s)", keys.len()),
            Self::FleetTrack { keys } => format!("track {} session(s)", keys.len()),
        }
    }

    fn prune_preview_days(&self) -> Option<u32> {
        match self {
            Self::FleetPrune {
                days,
                dry_run: true,
                ui_preview: true,
            } => Some(*days),
            _ => None,
        }
    }

    fn clears_prune_preview(&self) -> bool {
        matches!(
            self,
            Self::FleetPrune { dry_run: false, .. }
                | Self::FleetPrune {
                    dry_run: true,
                    ui_preview: true,
                    ..
                }
        )
    }
}

struct ActionValidationContext<'a> {
    view: Option<&'a View>,
    view_healthy: bool,
    work_stale: bool,
    loaded_slices: &'a HashSet<Slice>,
}

struct BuiltFleetAction {
    label: String,
    cli_args: Vec<String>,
    refresh_slices: Vec<Slice>,
    /// Set ONLY for UI-initiated `--dry-run --preview` (never for plain CLI `--dry-run`).
    prune_preview_days: Option<u32>,
    clears_prune_preview: bool,
    is_mutation: bool,
}

impl BuiltFleetAction {
    fn mutation(label: String, cli_args: Vec<String>, refresh_slices: Vec<Slice>) -> Self {
        Self {
            label,
            cli_args,
            refresh_slices,
            prune_preview_days: None,
            clears_prune_preview: false,
            is_mutation: true,
        }
    }
}

fn require_healthy_view<'a>(ctx: &'a ActionValidationContext<'a>) -> Result<&'a View, String> {
    if !ctx.view_healthy {
        return Err(
            "fleet view is not loaded or is stale; wait for the feed to refresh".to_string(),
        );
    }
    ctx.view.ok_or_else(|| {
        "fleet view is not loaded or is stale; wait for the feed to refresh".to_string()
    })
}

fn require_slice<'a>(
    ctx: &'a ActionValidationContext<'a>,
    slice: Slice,
    name: &str,
) -> Result<&'a View, String> {
    let view = require_healthy_view(ctx)?;
    if !ctx.loaded_slices.contains(&slice) {
        return Err(format!(
            "{name} view is not loaded yet; open the {name} tab or wait for refresh"
        ));
    }
    Ok(view)
}

fn require_work_view<'a>(
    ctx: &'a ActionValidationContext<'a>,
    slice: Slice,
) -> Result<&'a View, String> {
    let view = require_healthy_view(ctx)?;
    if ctx.work_stale || !ctx.loaded_slices.contains(&slice) {
        return Err(
            "tasks/decisions view is stale or not loaded yet; wait for refresh".to_string(),
        );
    }
    Ok(view)
}

fn find_agent_in_view(view: &View, target: &str) -> Result<(usize, usize), String> {
    if let Some((name, host)) = target.split_once('@') {
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host == host {
                if let Some(ai) = hv.agents.iter().position(|a| a.name == name) {
                    return Ok((hi, ai));
                }
            }
        }
        return Err(format!("unknown agent '{target}' in current fleet view"));
    }
    let local = local_host_of(view);
    for (hi, hv) in view.hosts.iter().enumerate() {
        if hv.host == local {
            if let Some(ai) = hv.agents.iter().position(|a| a.name == target) {
                return Ok((hi, ai));
            }
        }
    }
    Err(format!(
        "unknown local agent '{target}' in current fleet view"
    ))
}

fn resolve_session_lines(view: &View, keys: &[String]) -> Result<Vec<SessionLine>, String> {
    let local = local_host_of(view);
    let mut lines = Vec::with_capacity(keys.len());
    for key in keys {
        let Some((harness, session_id)) = key.split_once(':') else {
            return Err(format!("invalid session key '{key}'"));
        };
        if harness.is_empty() || session_id.is_empty() {
            return Err(format!("invalid session key '{key}'"));
        }
        let mut found: Option<SessionLine> = None;
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host == local {
                if let Some(si) = hv
                    .sessions
                    .iter()
                    .position(|s| s.harness == harness && s.session_id == session_id)
                {
                    found = Some(SessionLine {
                        host: hi,
                        index: si,
                        depth: 0,
                        subagents: 0,
                    });
                    break;
                }
            }
        }
        if let Some(line) = found {
            lines.push(line);
            continue;
        }
        // Check whether the session exists on a remote host so we can let `agent-manager-core`
        // explain why remote tracking/untracking is disallowed.
        for (hi, hv) in view.hosts.iter().enumerate() {
            if hv.host != local {
                if let Some(si) = hv
                    .sessions
                    .iter()
                    .position(|s| s.harness == harness && s.session_id == session_id)
                {
                    found = Some(SessionLine {
                        host: hi,
                        index: si,
                        depth: 0,
                        subagents: 0,
                    });
                    break;
                }
            }
        }
        match found {
            Some(line) => lines.push(line),
            None => return Err(format!("unknown session '{key}' in current fleet view")),
        }
    }
    Ok(lines)
}

/// Parse a first-class fleet/agent/task/decision/friction action verb syntactically (before
/// model validation) so malformed arguments always fail synchronously with zero I/O.
fn parse_fleet_action(
    verb: &'static str,
    args: &[String],
    raw_after_verb: Option<&str>,
) -> Result<ParsedFleetAction, String> {
    match verb {
        "wall.agent.approve" | "wall.agent.deny" => {
            let sub = verb.strip_prefix("wall.agent.").unwrap_or(verb);
            let Some(target) = args.first().filter(|s| is_bus_target(s)) else {
                return Err(format!("usage: {verb} <name[@host]> [--expect <tool>]"));
            };
            let mut expect: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--expect" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err(format!("{verb}: --expect requires a tool name"));
                    };
                    expect = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--expect=") {
                    if val.is_empty() {
                        return Err(format!("{verb}: --expect requires a tool name"));
                    }
                    expect = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("{verb}: unexpected argument '{}'", args[i]));
                }
            }
            Ok(ParsedFleetAction::AgentApproveDeny {
                verb,
                sub,
                target: target.clone(),
                expect,
            })
        }
        "wall.agent.resume" | "wall.agent.revive" | "wall.agent.cleanup" => {
            let sub = verb.strip_prefix("wall.agent.").unwrap_or(verb);
            let Some(target) = args.first().filter(|s| args.len() == 1 && is_bus_target(s)) else {
                return Err(format!("usage: {verb} <name[@host]>"));
            };
            Ok(ParsedFleetAction::AgentLifecycle {
                verb,
                sub,
                target: target.clone(),
            })
        }
        "wall.task.claim" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.claim <id> [--as <owner>]".to_string());
            };
            let mut as_owner: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--as" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.claim: --as requires an owner".to_string());
                    };
                    as_owner = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--as=") {
                    if val.is_empty() {
                        return Err("wall.task.claim: --as requires an owner".to_string());
                    }
                    as_owner = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!(
                        "wall.task.claim: unexpected argument '{}'",
                        args[i]
                    ));
                }
            }
            Ok(ParsedFleetAction::TaskClaim {
                id: id.clone(),
                as_owner,
            })
        }
        "wall.task.update" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(
                    "usage: wall.task.update <id> [--state <state>|--release|--unblock|--block <reason>] [--note <note>]"
                        .to_string(),
                );
            };
            let mut state: Option<String> = None;
            let mut release = false;
            let mut unblock = false;
            let mut block_reason: Option<String> = None;
            let mut note: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                let a = args[i].as_str();
                if a == "--release" {
                    release = true;
                    i += 1;
                } else if a == "--unblock" {
                    unblock = true;
                    i += 1;
                } else if a == "--state" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --state requires a value".to_string());
                    };
                    state = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--state=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --state requires a value".to_string());
                    }
                    state = Some(val.to_string());
                    i += 1;
                } else if a == "--block" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --block requires a reason".to_string());
                    };
                    block_reason = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--block=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --block requires a reason".to_string());
                    }
                    block_reason = Some(val.to_string());
                    i += 1;
                } else if a == "--note" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.update: --note requires text".to_string());
                    };
                    note = Some(val.clone());
                    i += 2;
                } else if let Some(val) = a.strip_prefix("--note=") {
                    if val.is_empty() {
                        return Err("wall.task.update: --note requires text".to_string());
                    }
                    note = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("wall.task.update: unexpected argument '{a}'"));
                }
            }
            let modes = usize::from(state.is_some())
                + usize::from(release)
                + usize::from(unblock)
                + usize::from(block_reason.is_some());
            if modes == 0 && note.is_none() {
                return Err(
                    "wall.task.update requires one of --state, --release, --unblock, --block, or --note"
                        .to_string(),
                );
            }
            if modes > 1 {
                return Err(
                    "wall.task.update takes at most one of --state, --release, --unblock, --block"
                        .to_string(),
                );
            }
            if block_reason.is_some() && note.is_some() {
                return Err("wall.task.update: --block cannot be combined with --note".to_string());
            }
            Ok(ParsedFleetAction::TaskUpdate {
                id: id.clone(),
                state,
                release,
                unblock,
                block_reason,
                note,
            })
        }
        "wall.task.done" => {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.done <id> [--note <note>]".to_string());
            };
            let mut note: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--note" {
                    let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.task.done: --note requires text".to_string());
                    };
                    note = Some(val.clone());
                    i += 2;
                } else if let Some(val) = args[i].strip_prefix("--note=") {
                    if val.is_empty() {
                        return Err("wall.task.done: --note requires text".to_string());
                    }
                    note = Some(val.to_string());
                    i += 1;
                } else {
                    return Err(format!("wall.task.done: unexpected argument '{}'", args[i]));
                }
            }
            Ok(ParsedFleetAction::TaskDone {
                id: id.clone(),
                note,
            })
        }
        "wall.decision.answer" => {
            // Options are parsed strictly before `--`; everything after `--` is verbatim answer
            // text with quotes, backslashes, whitespace, and leading `-` preserved.
            let (prefix_words, verbatim_text): (Vec<String>, String) = if let Some(after_verb) =
                raw_after_verb
            {
                let (pre, tail) = split_before_double_dash(after_verb)?;
                (pre, tail.to_string())
            } else {
                let Some(sep) = args.iter().position(|a| a == "--") else {
                    return Err(
                        "usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>"
                            .to_string(),
                    );
                };
                let pre = args[..sep].to_vec();
                let tail_slice = &args[sep + 1..];
                if tail_slice.is_empty() {
                    return Err("wall.decision.answer: enter verbatim answer text".to_string());
                }
                if tail_slice.len() > 1 {
                    return Err(
                            "wall.decision.answer: in a call bundle, pass the verbatim answer as a single argument after `--`"
                                .to_string(),
                        );
                }
                (pre, tail_slice[0].clone())
            };
            let Some(id) = prefix_words
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(
                    "usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>"
                        .to_string(),
                );
            };
            let mut option = String::new();
            let mut i = 1;
            while i < prefix_words.len() {
                if prefix_words[i] == "--option" {
                    let Some(val) = prefix_words.get(i + 1).filter(|s| !s.is_empty()) else {
                        return Err("wall.decision.answer: --option requires a key".to_string());
                    };
                    option = val.clone();
                    i += 2;
                } else if let Some(val) = prefix_words[i].strip_prefix("--option=") {
                    if val.is_empty() {
                        return Err("wall.decision.answer: --option requires a key".to_string());
                    }
                    option = val.to_string();
                    i += 1;
                } else {
                    return Err(format!(
                        "wall.decision.answer: unexpected argument '{}' before `--`",
                        prefix_words[i]
                    ));
                }
            }
            if verbatim_text.trim().is_empty() {
                return Err("wall.decision.answer: enter verbatim answer text".to_string());
            }
            Ok(ParsedFleetAction::DecisionAnswer {
                id: id.clone(),
                option,
                verbatim_text,
            })
        }
        "wall.friction.resolve" => {
            // Preserve the note verbatim (keeping internal spaces, quotes, backslashes, and
            // leading `-` intact): supports `<id> -- <verbatim>`, `<id> <verbatim raw tail>`,
            // `<id> "<quoted>"`, and `call` bundles with a single verbatim note argument.
            let (id_str, note): (String, String) = if let Some(after_verb) = raw_after_verb {
                if let Ok((pre, tail)) = split_before_double_dash(after_verb) {
                    if pre.len() != 1 {
                        return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
                    }
                    (pre[0].clone(), tail.to_string())
                } else {
                    let Some(first) = args.first() else {
                        return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
                    };
                    let raw_rest = skip_verb_words(after_verb, 1);
                    let rest_after_sep = raw_rest
                        .chars()
                        .next()
                        .filter(|c| c.is_whitespace())
                        .map_or(raw_rest, |c| &raw_rest[c.len_utf8()..]);
                    let note_text =
                        if args.len() == 2 && rest_after_sep.trim_start().starts_with('"') {
                            args[1].clone()
                        } else {
                            rest_after_sep.to_string()
                        };
                    (first.clone(), note_text)
                }
            } else {
                let Some(first) = args.first() else {
                    return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
                };
                let rest = if args.get(1).is_some_and(|s| s == "--") {
                    &args[2..]
                } else {
                    &args[1..]
                };
                if rest.is_empty() {
                    return Err(
                        "wall.friction.resolve: write a note saying how it was resolved"
                            .to_string(),
                    );
                }
                if rest.len() > 1 {
                    return Err(
                        "wall.friction.resolve: in a call bundle, pass the note as a single verbatim argument"
                            .to_string(),
                    );
                }
                (first.clone(), rest[0].clone())
            };
            let Some(id) = id_str.parse::<u64>().ok().filter(|&n| n > 0) else {
                return Err("usage: wall.friction.resolve <id> [--] <note...>".to_string());
            };
            if note.trim().is_empty() {
                return Err(
                    "wall.friction.resolve: write a note saying how it was resolved".to_string(),
                );
            }
            Ok(ParsedFleetAction::FrictionResolve { id, note })
        }
        "wall.fleet.backup" => {
            if !args.is_empty() {
                return Err("wall.fleet.backup takes no arguments".to_string());
            }
            Ok(ParsedFleetAction::FleetBackup)
        }
        "wall.fleet.prune" => {
            let mut days: Option<u32> = None;
            let mut dry_run = false;
            let mut ui_preview = false;
            for a in args {
                if a == "--dry-run" {
                    dry_run = true;
                } else if a == "--preview" {
                    ui_preview = true;
                } else if days.is_none() {
                    let Ok(parsed) = a.parse::<u32>() else {
                        return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
                    };
                    if parsed == 0 {
                        return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
                    }
                    days = Some(parsed);
                } else {
                    return Err(format!("wall.fleet.prune: unexpected argument '{a}'"));
                }
            }
            let Some(days) = days else {
                return Err("usage: wall.fleet.prune <days> [--dry-run]".to_string());
            };
            if ui_preview && !dry_run {
                return Err("wall.fleet.prune: --preview requires --dry-run".to_string());
            }
            Ok(ParsedFleetAction::FleetPrune {
                days,
                dry_run,
                ui_preview,
            })
        }
        "wall.fleet.untrack" => {
            if args.is_empty() {
                return Err(
                    "usage: wall.fleet.untrack [--force] <harness:session_id...>".to_string(),
                );
            }
            let mut force = false;
            let mut keys = Vec::new();
            for a in args {
                if a == "--force" {
                    force = true;
                } else if !a.starts_with('-') && a.contains(':') {
                    keys.push(a.clone());
                } else {
                    return Err(format!("wall.fleet.untrack: invalid session key '{a}'"));
                }
            }
            if keys.is_empty() {
                return Err(
                    "wall.fleet.untrack: expected at least one harness:session_id".to_string(),
                );
            }
            Ok(ParsedFleetAction::FleetUntrack { force, keys })
        }
        "wall.fleet.track" => {
            if args.is_empty() {
                return Err("usage: wall.fleet.track <harness:session_id...>".to_string());
            }
            for a in args {
                if a.starts_with('-') || !a.contains(':') {
                    return Err(format!("wall.fleet.track: invalid session key '{a}'"));
                }
            }
            Ok(ParsedFleetAction::FleetTrack {
                keys: args.to_vec(),
            })
        }
        _ => Err(format!("unknown fleet action verb '{verb}'")),
    }
}

/// Validate a parsed fleet action against a live or on-demand `agent-manager-core` [`View`] via
/// `agent_manager_core::commands::*`, returning the exact CLI argv or a loud error if disallowed.
fn validate_parsed_fleet_action(
    parsed: &ParsedFleetAction,
    ctx: &ActionValidationContext<'_>,
) -> Result<BuiltFleetAction, String> {
    match parsed {
        ParsedFleetAction::AgentApproveDeny {
            verb,
            sub,
            target,
            expect,
        } => {
            let view = require_healthy_view(ctx)?;
            let (hi, ai) = find_agent_in_view(view, target)?;
            let hv = &view.hosts[hi];
            let a = &hv.agents[ai];
            if !hv.reachable {
                return Err(format!(
                    "{verb} {target}: host '{}' is unreachable",
                    hv.host
                ));
            }
            if !a.live || a.status != "waiting" {
                let state = if a.live { a.status.as_str() } else { "ended" };
                return Err(format!(
                    "{verb} {target}: agent is {state}, not waiting on a prompt"
                ));
            }
            // V2: Refuse unguarded approve/deny when the waiting prompt's tool is unknown unless
            // the caller passes `--expect <tool>` explicitly.
            if expect.is_none() && a.tool.is_empty() {
                return Err(format!(
                    "{verb} {target}: waiting prompt tool is unknown; pass --expect <tool> explicitly"
                ));
            }
            if let Some(exp) = expect.as_deref() {
                if !a.tool.is_empty() && a.tool != exp {
                    return Err(format!(
                        "{verb} {target}: agent is now waiting on '{}', not '{exp}'",
                        a.tool
                    ));
                }
            }
            let addr = manager_address(view, hi, a);
            let mut cli_args = vec![(*sub).to_string(), addr];
            if let Some(guard_tool) = expect
                .as_deref()
                .or_else(|| (!a.tool.is_empty()).then_some(a.tool.as_str()))
            {
                cli_args.push("--expect".to_string());
                cli_args.push(guard_tool.to_string());
            }
            Ok(BuiltFleetAction::mutation(
                parsed.human_label(),
                cli_args,
                vec![Slice::Agents],
            ))
        }
        ParsedFleetAction::AgentLifecycle { verb, target, .. } => {
            let view = require_healthy_view(ctx)?;
            let (hi, ai) = find_agent_in_view(view, target)?;
            let offers = manager_agent_offers(view, hi, ai);
            let offer = match *verb {
                "wall.agent.resume" => offers.resume,
                "wall.agent.revive" => offers.revive,
                "wall.agent.cleanup" => offers.cleanup,
                _ => unreachable!(),
            };
            match offer {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Agents],
                )),
                ManagerOffer::Off(why) => Err(format!("{verb} {target}: {why}")),
            }
        }
        ParsedFleetAction::TaskClaim { id, as_owner } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.claim: unknown task '{id}'"));
            };
            match manager_task_claim(view, idx, as_owner.as_deref().unwrap_or("")) {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Tasks, Slice::Decisions],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.task.claim {id}: {why}")),
            }
        }
        ParsedFleetAction::TaskUpdate {
            id,
            state,
            release,
            unblock,
            block_reason,
            note,
        } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.update: unknown task '{id}'"));
            };
            let note_str = note.as_deref().unwrap_or("");
            if let Some(reason) = block_reason {
                return match manager_task_block(view, idx, reason) {
                    ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                        parsed.human_label(),
                        cmd.args,
                        vec![Slice::Tasks, Slice::Decisions],
                    )),
                    ManagerOffer::Off(why) => Err(format!("wall.task.update {id}: {why}")),
                };
            }
            let offer = if *release {
                manager_task_release(view, idx, note_str)
            } else if *unblock {
                if view.tasks[idx].state != "blocked" {
                    ManagerOffer::Off(format!(
                        "{} is {}, not blocked",
                        view.tasks[idx].id, view.tasks[idx].state
                    ))
                } else {
                    manager_task_update_state(view, idx, "unblock", note_str)
                }
            } else if let Some(st) = state {
                manager_task_update_state(view, idx, st, note_str)
            } else {
                let t = &view.tasks[idx];
                if matches!(
                    t.state.as_str(),
                    "done" | "cancelled" | "landed" | "installed"
                ) {
                    ManagerOffer::Off(format!("{} is already {}", t.id, t.state))
                } else {
                    let trimmed = note_str.trim();
                    if trimmed.is_empty() {
                        ManagerOffer::Off("wall.task.update: --note requires text".to_string())
                    } else {
                        return Ok(BuiltFleetAction::mutation(
                            parsed.human_label(),
                            vec![
                                "task".to_string(),
                                "update".to_string(),
                                format!("--note={trimmed}"),
                                "--".to_string(),
                                id.clone(),
                            ],
                            vec![Slice::Tasks, Slice::Decisions],
                        ));
                    }
                }
            };
            match offer {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Tasks, Slice::Decisions],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.task.update {id}: {why}")),
            }
        }
        ParsedFleetAction::TaskDone { id, note } => {
            let view = require_work_view(ctx, Slice::Tasks)?;
            let Some(idx) = view.tasks.iter().position(|t| t.id == *id) else {
                return Err(format!("wall.task.done: unknown task '{id}'"));
            };
            match manager_task_update_state(view, idx, "done", note.as_deref().unwrap_or("")) {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Tasks, Slice::Decisions],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.task.done {id}: {why}")),
            }
        }
        ParsedFleetAction::DecisionAnswer {
            id,
            option,
            verbatim_text,
        } => {
            let view = require_work_view(ctx, Slice::Decisions)?;
            let Some(idx) = view.decisions.iter().position(|d| d.id == *id) else {
                return Err(format!("wall.decision.answer: unknown decision '{id}'"));
            };
            match manager_decide_answer(view, idx, option, verbatim_text) {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Decisions, Slice::Tasks],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.decision.answer {id}: {why}")),
            }
        }
        ParsedFleetAction::FrictionResolve { id, note } => {
            let view = require_slice(ctx, Slice::Friction, "friction")?;
            let id_i64 = i64::try_from(*id)
                .map_err(|_| format!("wall.friction.resolve: invalid friction id '{id}'"))?;
            let local = local_host_of(view);
            let mut found: Option<(usize, usize)> = None;
            for (hi, hv) in view.hosts.iter().enumerate() {
                if hv.host == local {
                    if let Some(fi) = hv.friction.iter().position(|f| f.id == id_i64) {
                        found = Some((hi, fi));
                        break;
                    }
                }
            }
            if found.is_none() {
                for (hi, hv) in view.hosts.iter().enumerate() {
                    if hv.host != local {
                        if let Some(fi) = hv.friction.iter().position(|f| f.id == id_i64) {
                            found = Some((hi, fi));
                            break;
                        }
                    }
                }
            }
            let Some((hi, fi)) = found else {
                return Err(format!(
                    "wall.friction.resolve: unknown friction item #{id}"
                ));
            };
            match manager_friction_resolve(view, hi, fi, note) {
                ManagerOffer::Ready(_) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    vec![
                        "friction".to_string(),
                        "resolve".to_string(),
                        id.to_string(),
                        format!("--note={}", note.trim()),
                    ],
                    vec![Slice::Friction],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.friction.resolve #{id}: {why}")),
            }
        }
        ParsedFleetAction::FleetBackup => {
            let view = require_healthy_view(ctx)?;
            match manager_backup(view) {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Data],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.fleet.backup: {why}")),
            }
        }
        ParsedFleetAction::FleetPrune {
            days,
            dry_run,
            ui_preview,
        } => {
            let view = require_healthy_view(ctx)?;
            if let ManagerOffer::Off(why) = manager_backup(view) {
                return Err(format!("wall.fleet.prune: {why}"));
            }
            if *dry_run {
                let cmd = manager_prune_dry_run(*days);
                Ok(BuiltFleetAction {
                    label: parsed.human_label(),
                    cli_args: cmd.args,
                    refresh_slices: Vec::new(),
                    // Only UI-initiated `--dry-run --preview` opens a confirmation dialog in the
                    // Fleet panel; plain `wallctl wall.fleet.prune <days> --dry-run` stays silent
                    // in the UI and only reports via ActionFinished / control reply.
                    prune_preview_days: ui_preview.then_some(*days),
                    clears_prune_preview: *ui_preview,
                    is_mutation: false,
                })
            } else {
                let cmd = manager_prune(*days);
                Ok(BuiltFleetAction {
                    label: parsed.human_label(),
                    cli_args: cmd.args,
                    refresh_slices: vec![Slice::Data],
                    prune_preview_days: None,
                    clears_prune_preview: true,
                    is_mutation: true,
                })
            }
        }
        ParsedFleetAction::FleetUntrack { force, keys } => {
            let view = require_slice(ctx, Slice::Sessions, "sessions")?;
            let lines = resolve_session_lines(view, keys)?;
            let confirm = manager_untrack_confirm(view, &lines, "")
                .map_err(|why| format!("wall.fleet.untrack: {why}"))?;
            let any_running = lines
                .iter()
                .any(|l| view.hosts[l.host].sessions[l.index].state == SessionState::Running);
            if any_running && !*force {
                return Err("wall.fleet.untrack: running session requires --force".to_string());
            }
            let mut cli_args = confirm.command.args;
            if *force && !cli_args.iter().any(|a| a == "--force") {
                cli_args.insert(2, "--force".to_string());
            }
            Ok(BuiltFleetAction::mutation(
                parsed.human_label(),
                cli_args,
                vec![Slice::Sessions],
            ))
        }
        ParsedFleetAction::FleetTrack { keys } => {
            let view = require_slice(ctx, Slice::Sessions, "sessions")?;
            let lines = resolve_session_lines(view, keys)?;
            match manager_track(view, &lines) {
                ManagerOffer::Ready(cmd) => Ok(BuiltFleetAction::mutation(
                    parsed.human_label(),
                    cmd.args,
                    vec![Slice::Sessions],
                )),
                ManagerOffer::Off(why) => Err(format!("wall.fleet.track: {why}")),
            }
        }
    }
}

// ── Background worker loop (`wall-agents-worker`) ────────────────────────────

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

enum InFlightReadKind {
    LocalProbe,
    Full(ViewRead),
    Host(HostRead),
    Item(ItemRead),
}

struct InFlightRead {
    id: u64,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    kind: InFlightReadKind,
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

#[cfg(unix)]
fn signal_process_group(pid: u32, sig: libc::c_int) {
    if let Ok(pgid) = libc::pid_t::try_from(pid) {
        if pgid > 0 {
            // SAFETY: `pgid > 0` is the child's own process group created via
            // `CommandExt::process_group(0)` and is still un-reaped (live or zombie via
            // `WNOWAIT`), so the PID/PGID cannot have been reused; sending `sig` to `-pgid`
            // signals only that child and any descendants still in its process group.
            unsafe {
                let _ = libc::kill(-pgid, sig);
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGKILL);
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

#[cfg(target_os = "macos")]
fn other_live_in_process_group(pgid: u32) -> Option<bool> {
    extern "C" {
        fn proc_listpgrppids(
            pgrp: libc::pid_t,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let pg = libc::pid_t::try_from(pgid).ok()?;
    if pg <= 0 {
        return None;
    }
    let mut pids = [0 as libc::pid_t; 16];
    let buf_bytes = libc::c_int::try_from(std::mem::size_of_val(&pids)).ok()?;
    // SAFETY: `pids` is a valid aligned writable buffer of `buf_bytes` bytes;
    // `proc_listpgrppids` writes at most `buf_bytes` bytes and returns a COUNT of `pid_t`s (it
    // already divides `proc_listpids`'s byte count by `sizeof(int)`), listing the unreaped
    // zombie leader as well as any live descendants. On failure `libproc` returns `0` with
    // `errno != 0` (never `-1`), and a valid query on an unreaped `WNOWAIT` leader returns
    // `n >= 1`, so `n <= 0` (including `n == 0` with `errno != 0`) is treated as unknown (`None`).
    let (n, err) = unsafe {
        *libc::__error() = 0;
        let n = proc_listpgrppids(pg, pids.as_mut_ptr().cast(), buf_bytes);
        (n, *libc::__error())
    };
    if n <= 0 {
        let _ = err;
        return None;
    }
    let count = n as usize;
    let has_other = pids[..count.min(pids.len())]
        .iter()
        .any(|&p| p > 0 && p != pg);
    Some(has_other || count > pids.len())
}

#[cfg(target_os = "linux")]
fn other_live_in_process_group(pgid: u32) -> Option<bool> {
    let pg = i64::from(pgid);
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_num) = name.to_str().and_then(|s| s.parse::<i64>().ok()) else {
            continue;
        };
        if pid_num == pg {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            continue;
        };
        let mut fields = after_comm.split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        if let Some(pgrp) = fields.next().and_then(|s| s.parse::<i64>().ok()) {
            if pgrp == pg {
                return Some(true);
            }
        }
    }
    Some(false)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn other_live_in_process_group(_pgid: u32) -> Option<bool> {
    None
}

/// Minimum interval between process-group membership polls during the `SIGTERM` grace window once
/// the leader has exited, keeping `/proc` walks on Linux at <= 10 Hz while still allowing an
/// immediate first check when the leader exits.
#[cfg(unix)]
const MUTATION_GROUP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Gracefully interrupt an in-flight mutating action that exceeded its safety ceiling (`A1`):
/// verify the leader is still an un-reaped child via `WNOWAIT` (if `ECHILD`, fail without
/// signalling `-pgid`), send `SIGTERM` to the entire process group first, wait up to `grace`
/// (ending early as soon as both the leader and every descendant in `-pgid` have exited), then
/// `SIGKILL` `-pgid` while `child` is still un-reaped (`pgid` reserved) and reap the leader.
fn terminate_and_reap_mutation_child(
    child: &mut std::process::Child,
    pid: u32,
    grace: Duration,
) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        // Confirm `pid` is still our un-reaped child before signalling `-pgid`. On `ECHILD`,
        // `pgid` is no longer reserved by this child and MUST NOT be signalled.
        if let Err(e) = child_exited_without_reaping(pid) {
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Err(e);
            }
        }
        signal_process_group(pid, libc::SIGTERM);
        let deadline = Instant::now() + grace;
        let mut last_group_poll: Option<Instant> = None;
        while Instant::now() < deadline {
            match child_exited_without_reaping(pid) {
                Ok(true) => {
                    let due =
                        last_group_poll.is_none_or(|t| t.elapsed() >= MUTATION_GROUP_POLL_INTERVAL);
                    if due {
                        last_group_poll = Some(Instant::now());
                        if other_live_in_process_group(pid) == Some(false) {
                            break;
                        }
                    }
                }
                Ok(false) => {}
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return Err(e),
                Err(_) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        // Always SIGKILL the whole process group while `child` is still un-reaped (`WNOWAIT`),
        // so lingering descendants (e.g. `ssh` children whose leader exited) cannot survive.
        if let Err(e) = child_exited_without_reaping(pid) {
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Err(e);
            }
        }
        kill_process_group(pid);
    }
    #[cfg(not(unix))]
    let _ = (pid, grace);
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

#[cfg(unix)]
fn child_exited_without_reaping(pid: u32) -> Result<bool, std::io::Error> {
    let raw_pid = libc::id_t::from(pid);
    // SAFETY: `libc::siginfo_t` is a plain C struct; zero-initializing it satisfies POSIX's
    // requirement to clear `si_signo`/`si_pid` before a `WNOHANG` `waitid` call.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `raw_pid` names our direct child process and `&mut info` is a valid, aligned
    // `siginfo_t`; `WNOWAIT` inspects exit state without reaping so the child's PID and PGID
    // remain reserved until `child.wait()` reaps it.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            raw_pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        Ok(info.si_signo != 0)
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

fn kill_and_reap_view_child(child: &mut std::process::Child, pid: u32) {
    kill_process_group(pid);
    let _ = child.kill();
    let _ = child.wait();
}

enum RecvBoundedError {
    Cancelled,
    TimedOut,
}

fn recv_pipe_bounded(
    rx: &std::sync::mpsc::Receiver<String>,
    start: Instant,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<String, RecvBoundedError> {
    loop {
        if cancel.load(Ordering::Relaxed) || shutdown_cancel.load(Ordering::Relaxed) {
            return Err(RecvBoundedError::Cancelled);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(RecvBoundedError::TimedOut);
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(10))) {
            Ok(text) => return Ok(text),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(String::new()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn run_view_process(
    cli: &ManagerAgentCli,
    args: &[String],
    label: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<(bool, String, String), String> {
    let Some(agent) = cli.agent.as_deref() else {
        return Err("no agent binary configured".to_string());
    };
    let mut cmd = Process::new(agent);
    cmd.args(&cli.prefix_args)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("couldn't run {}: {e}", agent.display()))?;
    let child_pid = child.id();

    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let _out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = out_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    let _err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = err_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });

    let start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) || shutdown_cancel.load(Ordering::Relaxed) {
            kill_and_reap_view_child(&mut child, child_pid);
            return Err(format!("{label} cancelled"));
        }
        #[cfg(unix)]
        let exited = match child_exited_without_reaping(child_pid) {
            Ok(done) => done,
            Err(e) => {
                kill_and_reap_view_child(&mut child, child_pid);
                return Err(format!("{label} wait failed: {e}"));
            }
        };
        #[cfg(not(unix))]
        let mut reaped_status: Option<std::process::ExitStatus> = None;
        #[cfg(not(unix))]
        let exited = match child.try_wait() {
            Ok(Some(status)) => {
                reaped_status = Some(status);
                true
            }
            Ok(None) => false,
            Err(e) => {
                kill_and_reap_view_child(&mut child, child_pid);
                return Err(format!("{label} wait failed: {e}"));
            }
        };
        if exited {
            // On Unix, `child` is still an un-reaped zombie (`WNOWAIT`), keeping `child_pid`
            // and its process group reserved until the pipes finish or the group is killed.
            let stdout = match recv_pipe_bounded(&out_rx, start, timeout, cancel, shutdown_cancel) {
                Ok(s) => s,
                Err(RecvBoundedError::Cancelled) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    return Err(format!("{label} cancelled"));
                }
                Err(RecvBoundedError::TimedOut) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    let _ = out_rx.recv_timeout(Duration::from_millis(50));
                    let _ = err_rx.recv_timeout(Duration::from_millis(50));
                    return Err(format!(
                        "{label} timed out after {}ms (stdout held open)",
                        timeout.as_millis()
                    ));
                }
            };
            let stderr = match recv_pipe_bounded(&err_rx, start, timeout, cancel, shutdown_cancel) {
                Ok(s) => s,
                Err(RecvBoundedError::Cancelled) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    return Err(format!("{label} cancelled"));
                }
                Err(RecvBoundedError::TimedOut) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    let _ = err_rx.recv_timeout(Duration::from_millis(50));
                    return Err(format!(
                        "{label} timed out after {}ms (stderr held open)",
                        timeout.as_millis()
                    ));
                }
            };
            #[cfg(unix)]
            let status = child
                .wait()
                .map_err(|e| format!("{label} wait failed: {e}"))?;
            #[cfg(not(unix))]
            let status = reaped_status.expect("non-unix exited status");
            return Ok((status.success(), stdout, stderr));
        }
        if start.elapsed() >= timeout {
            kill_and_reap_view_child(&mut child, child_pid);
            return Err(format!("{label} timed out after {}ms", timeout.as_millis()));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct ViewReadSpec<'a> {
    slices: &'a [Slice],
    host: Option<&'a str>,
    fresh: bool,
    departed: bool,
    local_only: bool,
}

fn build_view_args(cli: &ManagerAgentCli, spec: &ViewReadSpec<'_>) -> Vec<String> {
    if spec.local_only && spec.host.is_none() {
        let mut args = view_args_with(spec.slices, None, &[], spec.fresh, spec.departed);
        args.push("--local".to_string());
        args
    } else {
        view_args_with(
            spec.slices,
            spec.host,
            &cli.hosts,
            spec.fresh,
            spec.departed,
        )
    }
}

fn run_view_bounded(
    cli: &ManagerAgentCli,
    spec: &ViewReadSpec<'_>,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<View, String> {
    if cli.fixture.is_some() {
        let mut fixture_cli = cli.clone();
        fixture_cli.departed = spec.departed;
        return match spec.host {
            Some(h) => read_host_view_for(
                &fixture_cli,
                &HostRead {
                    host: h.to_string(),
                    seq: 0,
                    slices: spec.slices.to_vec(),
                    fresh: spec.fresh,
                    departed: spec.departed,
                },
            ),
            None => read_view_for(
                &fixture_cli,
                &ViewRead {
                    seq: 0,
                    slices: spec.slices.to_vec(),
                    fresh: spec.fresh,
                },
            ),
        };
    }
    let args = build_view_args(cli, spec);
    let (mut ok, mut stdout, mut stderr) =
        run_view_process(cli, &args, "manage view", timeout, cancel, shutdown_cancel)?;
    let unknown_flag = (stderr.contains("unknown flag") || stdout.contains("unknown flag"))
        && !stderr.contains("--hosts")
        && !stdout.contains("--hosts");
    if !ok && unknown_flag && (!is_all_slices(spec.slices) || spec.fresh || spec.departed) {
        let fallback_spec = ViewReadSpec {
            slices: &[],
            host: spec.host,
            fresh: false,
            departed: false,
            local_only: spec.local_only,
        };
        let fallback = build_view_args(cli, &fallback_spec);
        (ok, stdout, stderr) = run_view_process(
            cli,
            &fallback,
            "manage view",
            timeout,
            cancel,
            shutdown_cancel,
        )?;
    }
    if !ok {
        let why = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "manage view failed"
        };
        return Err(format!("agent {}: {why}", args.join(" ")));
    }
    serde_json::from_str(&stdout).map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" ")))
}

fn run_item_bounded(
    cli: &ManagerAgentCli,
    read: &ItemRead,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<ItemAnswer, String> {
    let args = item_args(read);
    let label = match read.kind {
        ItemKind::Task => "task item read",
        ItemKind::Decision => "decision item read",
    };
    let (ok, stdout, stderr) =
        run_view_process(cli, &args, label, timeout, cancel, shutdown_cancel)?;
    if !ok {
        let why = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "item show failed"
        };
        return Err(format!("agent {}: {why}", args.join(" ")));
    }
    match read.kind {
        ItemKind::Task => serde_json::from_str::<TaskDetail>(&stdout)
            .map(|d| ItemAnswer::Task(Box::new(d)))
            .map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" "))),
        ItemKind::Decision => serde_json::from_str::<DecisionDetail>(&stdout)
            .map(|d| ItemAnswer::Decision(Box::new(d)))
            .map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" "))),
    }
}

struct WorkerState {
    opts: WallAgentsOptions,
    manager_cli: ManagerAgentCli,
    control: Arc<(Mutex<WorkerControl>, Condvar)>,
    inbox: Arc<Mutex<WorkerInbox>>,
    feed_state: Arc<Mutex<FeedState>>,
    followers: Arc<Mutex<HashMap<String, Arc<LineFollower>>>>,
    shutdown_cancel: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
    model: FleetModel,
    follower: BusFollower,
    next_read_id: u64,
    in_flight_reads: Vec<InFlightRead>,
    pending_detail_item: Option<(ItemKind, String)>,
    /// Sequence numbers of detached in-flight reads whose markers were already cleared in
    /// `model` during `stop_all_feeds`, so their late completion messages are ignored without
    /// clobbering a later session's `load_error`.
    detached_read_seqs: HashSet<u64>,
    /// Cached `(host, name, created_at) -> model` for live agents so unloading `Slice::Sessions`
    /// when an Agent View closes never flips a live agent's model back to `None` or leaks a
    /// departed agent's model onto a new agent reusing the same name.
    last_known_model: HashMap<(String, String, String), String>,
    /// Learned local host name (from `View::host` / `HostView::local`), used to build explicit
    /// `--hosts` lists that preserve `agent_hosts` semantics (this host + named peers).
    local_host: Option<String>,
    /// True while a one-shot `manage view --local` probe is running to discover `local_host`
    /// before contacting remote peers under a non-`All` [`HostFilter`].
    probing_local_host: bool,
    /// Fallback `--local` mode if a `LocalOnly` probe succeeded without reporting a host name.
    local_only_view: bool,
    active_want_fleet: bool,
    active_want_sessions: bool,
    active_want_work: bool,
    active_tab_slice: Option<Slice>,
    active_visible_gen: u64,
    pending_visible_fresh: bool,
    loaded_slices: HashSet<Slice>,
    work_known: bool,
    /// Monotonic generation bumped whenever work demand resets/re-wants or the bus drops,
    /// so a late pre-unwant read or partial refresh can never clear `work.stale` prematurely.
    work_want_gen: u64,
    /// `true` only after a full `tasks+decisions` read issued at the current `work_want_gen`
    /// has succeeded without error.
    work_fresh: bool,
    session_gen: u64,
    snap_gen: u64,
    last_published_body: Option<(Option<String>, Vec<String>, Vec<FleetAgent>)>,
    last_published_offers: Option<HashMap<(String, String), AgentOffers>>,
    last_published_work: Option<FleetWork>,
    last_published_panel_data: Option<FleetPanelData>,
    awaiting_bus_connected: bool,
    reconnect_at: Option<Instant>,
    reconnect_delay: Duration,
    retry_read_at: Option<Instant>,
    retry_read_delay: Duration,
    cached_sessions: Vec<SessionInfo>,
    last_sessions_shape: Option<String>,
    ever_delivered_sessions: bool,
    sessions_loaded: bool,
    pending_restart_follows: bool,
}

impl WorkerState {
    fn new(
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
            work_known: false,
            work_want_gen: 0,
            work_fresh: false,
            session_gen: 0,
            snap_gen: 0,
            last_published_body: None,
            last_published_offers: None,
            last_published_work: None,
            last_published_panel_data: None,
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

    fn initial_backoff(&self) -> Duration {
        self.opts.initial_backoff.max(Duration::from_millis(10))
    }

    fn max_backoff(&self) -> Duration {
        self.opts.max_backoff.max(self.initial_backoff())
    }

    fn view_read_timeout(&self) -> Duration {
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

    fn alloc_read_id(&mut self) -> u64 {
        self.next_read_id = self.next_read_id.wrapping_add(1).max(1);
        self.next_read_id
    }

    fn finish_in_flight_read(&mut self, read_id: u64) {
        if let Some(pos) = self.in_flight_reads.iter().position(|r| r.id == read_id) {
            let read = self.in_flight_reads.swap_remove(pos);
            // The read thread pushed its completion message as its final action before returning,
            // so joining here only waits out OS thread teardown and prevents `in_flight_reads`
            // from staying stuck at >0 when `handle.is_finished()` is still false as the worker
            // wakes and then sleeps on `cvar.wait()`.
            let _ = read.handle.join();
            self.feed_state
                .lock()
                .expect("feed state mutex poisoned")
                .in_flight_reads = self.in_flight_reads.len();
        }
    }

    fn request_item_detail(&mut self, kind: ItemKind, id: &str) {
        if !self.active_want_fleet || self.probing_local_host {
            self.pending_detail_item = Some((kind, id.to_string()));
            return;
        }
        let eff = match kind {
            ItemKind::Task => {
                if self.model.task_details.contains_key(id) {
                    self.pending_detail_item = None;
                    return;
                }
                let line_idx = self.model.task_lines.iter().position(|line| {
                    matches!(line, TaskLine::Item { index } if self.model.view.tasks.get(*index).is_some_and(|t| t.id == id))
                });
                let Some(i) = line_idx else {
                    self.pending_detail_item = Some((kind, id.to_string()));
                    return;
                };
                self.pending_detail_item = None;
                self.model.select_task_line(i)
            }
            ItemKind::Decision => {
                if self.model.decision_details.contains_key(id) {
                    self.pending_detail_item = None;
                    return;
                }
                let line_idx = self.model.decision_lines.iter().position(|line| {
                    matches!(line, DecisionLine::Item { index } if self.model.view.decisions.get(*index).is_some_and(|d| d.id == id))
                });
                let Some(i) = line_idx else {
                    self.pending_detail_item = Some((kind, id.to_string()));
                    return;
                };
                self.pending_detail_item = None;
                self.model.select_decision_line(i)
            }
        };
        self.dispatch_effect(eff);
        self.sync_reads_busy();
    }

    fn flush_pending_detail_item(&mut self) {
        if let Some((kind, id)) = self.pending_detail_item.clone() {
            self.request_item_detail(kind, &id);
        }
    }

    fn reap_finished_reads(&mut self) {
        let mut remaining = Vec::with_capacity(self.in_flight_reads.len());
        for read in self.in_flight_reads.drain(..) {
            if read.handle.is_finished() {
                let _ = read.handle.join();
            } else {
                remaining.push(read);
            }
        }
        self.in_flight_reads = remaining;
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .in_flight_reads = self.in_flight_reads.len();
    }

    fn join_all_reads_bounded(&mut self, immediate_kill: bool) {
        if self.in_flight_reads.is_empty() {
            return;
        }
        if immediate_kill {
            for r in &self.in_flight_reads {
                r.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            let grace_deadline = Instant::now() + STOP_READ_JOIN_GRACE;
            while Instant::now() < grace_deadline {
                self.reap_finished_reads();
                if self.in_flight_reads.is_empty() {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            for r in &self.in_flight_reads {
                r.cancel.store(true, Ordering::Relaxed);
            }
        }
        let kill_deadline = Instant::now() + STOP_READ_JOIN_GRACE;
        while Instant::now() < kill_deadline {
            self.reap_finished_reads();
            if self.in_flight_reads.is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // Any remaining read after cancellation is detached so stop/shutdown never hangs,
        // and its marker in `model.reads` is cleared immediately so a subsequent `start_follow`
        // can never freeze behind a detached read.
        for detached in self.in_flight_reads.drain(..) {
            match detached.kind {
                InFlightReadKind::LocalProbe => {}
                InFlightReadKind::Full(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.full_read_done(
                        &read,
                        Err("manage view detached".to_string()),
                        Utc::now(),
                    );
                }
                InFlightReadKind::Host(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.host_read_done(
                        &read,
                        Err("manage view detached".to_string()),
                        Utc::now(),
                    );
                }
                InFlightReadKind::Item(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.item_read_done(
                        &read,
                        Err("item read detached".to_string()),
                        Utc::now(),
                    );
                }
            }
        }
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .in_flight_reads = 0;
        self.sync_reads_busy();
    }

    fn sync_reads_busy(&self) {
        #[cfg(test)]
        {
            self.feed_state
                .lock()
                .expect("feed state mutex poisoned")
                .model_reads_busy = self.model.reads.busy();
        }
    }

    fn stop_transcript_followers(&self) {
        let drained: Vec<Arc<LineFollower>> = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for f in drained {
            f.stop();
        }
    }

    fn start_bus_stream(&mut self) -> Result<(), String> {
        let hosts = self.model.follow_hosts();
        self.start_bus_stream_hosts(&hosts)
    }

    fn start_bus_stream_hosts(&mut self, hosts: &[String]) -> Result<(), String> {
        let ctrl_line = Arc::clone(&self.control);
        let ctrl_end = Arc::clone(&self.control);
        let res = self.follower.start_follow_hosts(
            &self.manager_cli,
            hosts,
            move |gen, line| {
                let (lock, cvar) = &*ctrl_line;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::BusLine(gen, line));
                cvar.notify_one();
            },
            move |gen, ended| {
                let (lock, cvar) = &*ctrl_end;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::BusEnded(gen, ended));
                cvar.notify_one();
            },
        );
        let pid = self.follower.pid();
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .follower_pid = pid;
        res.map(|_| ())
    }

    fn spawn_local_probe(&mut self) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let work_want_gen = self.work_want_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let mut slices = vec![Slice::Agents];
        if self.active_want_sessions || self.active_tab_slice == Some(Slice::Sessions) {
            slices.push(Slice::Sessions);
        }
        if matches!(self.opts.host_filter, HostFilter::LocalOnly) {
            if self.active_want_work {
                slices.push(Slice::Tasks);
                slices.push(Slice::Decisions);
            }
            if let Some(tab_slice) = self.active_tab_slice {
                if !slices.contains(&tab_slice) {
                    slices.push(tab_slice);
                }
            }
        }
        let slices_err = slices.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-local-probe".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &slices,
                    host: None,
                    fresh: true,
                    departed: cli.departed,
                    local_only: true,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::LocalProbeDone {
                    read_id,
                    session_gen,
                    work_want_gen,
                    slices,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::LocalProbe,
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::LocalProbeDone {
                    read_id,
                    session_gen,
                    work_want_gen,
                    slices: slices_err,
                    result: Err(format!("could not spawn local probe thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    fn spawn_view_read(&mut self, read: ViewRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let local_only = self.local_only_view;
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let work_want_gen = self.work_want_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        #[cfg(test)]
        let post_notify_delay = self.opts.post_read_notify_delay;
        let spawned = thread::Builder::new()
            .name("wall-agents-view-read".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &read_for_thread.slices,
                    host: None,
                    fresh: read_for_thread.fresh,
                    departed: cli.departed,
                    local_only,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::FullReadDone {
                    read_id,
                    session_gen,
                    work_want_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
                #[cfg(test)]
                if !post_notify_delay.is_zero() {
                    thread::sleep(post_notify_delay);
                }
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Full(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::FullReadDone {
                    read_id,
                    session_gen,
                    work_want_gen,
                    read,
                    result: Err(format!("could not spawn view read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    fn spawn_host_read(&mut self, read: HostRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-host-read".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &read_for_thread.slices,
                    host: Some(read_for_thread.host.as_str()),
                    fresh: read_for_thread.fresh,
                    departed: cli.departed && read_for_thread.departed,
                    local_only: false,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::HostReadDone {
                    read_id,
                    session_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Host(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::HostReadDone {
                    read_id,
                    session_gen,
                    read,
                    result: Err(format!("could not spawn host read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    fn spawn_item_read(&mut self, read: ItemRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-item-read".to_string())
            .spawn(move || {
                let result =
                    run_item_bounded(&cli, &read_for_thread, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::ItemReadDone {
                    read_id,
                    session_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Item(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::ItemReadDone {
                    read_id,
                    session_gen,
                    read,
                    result: Err(format!("could not spawn item read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    fn dispatch_effect(&mut self, effect: ModelEffect) {
        if !self.active_want_fleet {
            return;
        }
        match effect {
            ModelEffect::None | ModelEffect::Run(_) => {}
            ModelEffect::ReadItems(reads) => {
                for read in reads {
                    self.spawn_item_read(read);
                }
            }
            ModelEffect::Refresh { slices, fresh } => {
                if let Some(read) = self.model.begin_refresh_with(&slices, fresh) {
                    self.spawn_view_read(read);
                }
            }
            ModelEffect::ReadHosts(reads) => {
                for read in reads {
                    self.spawn_host_read(read);
                }
            }
            ModelEffect::RestartFollow { hosts } => {
                if let Err(why) = self.start_bus_stream_hosts(&hosts) {
                    self.model.following = Follow::Ended(why.clone());
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(why);
                    self.schedule_reconnect();
                }
            }
            ModelEffect::Batch(effects) => {
                for eff in effects {
                    self.dispatch_effect(eff);
                }
            }
        }
    }

    fn record_bus_outage(&mut self, reason: String) {
        let changed = {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            let was_down = state.down_since.is_some();
            let reason_changed = state.error.as_deref() != Some(reason.as_str());
            state.view_healthy = false;
            if state.work.known {
                state.work_stale = true;
            }
            state.error = Some(reason);
            state.down_since.get_or_insert_with(SystemTime::now);
            if !was_down || reason_changed {
                state.change_seq = state.change_seq.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if changed {
            (self.wake)();
        }
    }

    fn schedule_reconnect(&mut self) {
        let delay = self.reconnect_delay;
        self.reconnect_at = Some(Instant::now() + delay);
        self.reconnect_delay = delay.saturating_mul(2).min(self.max_backoff());
    }

    fn schedule_read_retry(&mut self) {
        let delay = self.retry_read_delay;
        self.retry_read_at = Some(Instant::now() + delay);
        self.retry_read_delay = delay.saturating_mul(2).min(self.max_backoff());
    }

    fn drain_model_messages(&mut self) -> bool {
        let local_host = local_host_of(&self.model.view).to_string();
        let drained: Vec<(FleetMessage, bool)> = self
            .model
            .take_messages()
            .into_iter()
            .filter(|(m, _)| message_matches_filter(m, &local_host, &self.opts.host_filter))
            .collect();
        if drained.is_empty() {
            return false;
        }
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .pending_messages
            .extend(drained);
        true
    }

    fn project_snapshot(&mut self) -> (FleetSnapshot, bool) {
        let mut snap = view_to_fleet_snapshot(&self.model.view, &self.opts.host_filter, 0);
        for a in &mut snap.agents {
            if !a.live {
                continue;
            }
            let key = (
                a.host.clone().unwrap_or_default(),
                a.name.clone(),
                a.created_at.clone(),
            );
            // Keep the last known model per live agent instance (`host`, `name`, `created_at`)
            // so closing an Agent View (which unloads `Slice::Sessions`) never flips a live
            // agent's model back to `None`, while departing or reusing a name never inherits a
            // previous agent's model.
            if let Some(m) = a.model.as_deref().filter(|m| !m.is_empty()) {
                self.last_known_model.insert(key, m.to_string());
            } else if let Some(cached) = self.last_known_model.get(&key) {
                a.model = Some(cached.clone());
            }
        }
        // Prune against the unfiltered live agent set in `model.view` rather than the
        // host-filtered snapshot.
        let live_keys: HashSet<(String, String, String)> = self
            .model
            .view
            .hosts
            .iter()
            .flat_map(|hv| {
                hv.agents
                    .iter()
                    .filter(|a| a.live)
                    .map(move |a| (hv.host.clone(), a.name.clone(), a.created_at.clone()))
            })
            .collect();
        self.last_known_model.retain(|k, _| live_keys.contains(k));
        let body = (snap.host.clone(), snap.dirs.clone(), snap.agents.clone());
        let body_changed = self.snap_gen == 0 || self.last_published_body.as_ref() != Some(&body);
        if body_changed {
            self.snap_gen = self.snap_gen.saturating_add(1).max(1);
            self.last_published_body = Some(body);
        }
        snap.gen = self.snap_gen;
        (snap, body_changed)
    }

    /// Publish the latest projected snapshot and fleet work into `feed_state`, returning `true`
    /// iff any observable snapshot, work, confirmation, or health state changed (avoiding
    /// redundant wakes on no-op bus lines).
    fn publish_snapshot(&mut self, mark_confirmed: bool) -> bool {
        let (snap, body_changed) = self.project_snapshot();
        let offers = project_agent_offers(&self.model.view);
        let offers_changed = self.last_published_offers.as_ref() != Some(&offers);
        if offers_changed {
            self.last_published_offers = Some(offers.clone());
        }
        let healthy = matches!(self.model.following, Follow::On)
            && !self.awaiting_bus_connected
            && self.model.load_error.is_none();
        let work_err =
            !self.model.view.tasks_error.is_empty() || !self.model.view.decisions_error.is_empty();
        let work_stale =
            self.work_known && (!healthy || work_err || !self.active_want_work || !self.work_fresh);
        let work = view_to_fleet_work(&self.model.view, self.work_known, work_stale);
        let work_changed = self.last_published_work.as_ref() != Some(&work);
        if work_changed {
            self.last_published_work = Some(work.clone());
        }
        let panel_data = project_fleet_panel_data(
            &self.model.view,
            &self.model.task_details,
            &self.model.decision_details,
            &self.loaded_slices,
            self.model.load_error.as_deref(),
        );
        let panel_changed = self.last_published_panel_data.as_ref() != Some(&panel_data);
        if panel_changed {
            self.last_published_panel_data = Some(panel_data.clone());
        }
        let changed = {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            state.view = Some(self.model.view.clone());
            state.view_healthy = healthy;
            state.work_stale = work_stale;
            state.loaded_slices = self.loaded_slices.clone();
            let newly_confirmed = mark_confirmed && !state.has_fresh_snapshot;
            if mark_confirmed {
                state.has_fresh_snapshot = true;
            }
            let cleared_outage = healthy
                && state.has_fresh_snapshot
                && (state.down_since.is_some() || state.error.is_some());
            if healthy && state.has_fresh_snapshot {
                state.down_since = None;
                state.error = None;
            }
            if body_changed
                || offers_changed
                || work_changed
                || panel_changed
                || newly_confirmed
                || cleared_outage
            {
                state.snapshot = Some(snap);
                state.agent_offers = offers;
                state.work = work;
                state.panel_data = panel_data;
                state.change_seq = state.change_seq.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if healthy {
            self.reconnect_delay = self.initial_backoff();
        }
        changed
    }

    fn maybe_emit_sessions(&mut self, force: bool) -> bool {
        if !self.active_want_sessions {
            return false;
        }
        let sessions = local_sessions_from_view(&self.model.view);
        let shape = session_shape(&sessions);
        let restart_follows = std::mem::take(&mut self.pending_restart_follows);
        let changed = !self.ever_delivered_sessions
            || self.last_sessions_shape.as_deref() != Some(shape.as_str());
        self.cached_sessions.clone_from(&sessions);
        if force || changed || restart_follows {
            self.ever_delivered_sessions = true;
            self.last_sessions_shape = Some(shape);
            self.inbox
                .lock()
                .expect("agents inbox mutex poisoned")
                .events
                .push_back(WorkerEvent::Sessions {
                    sessions,
                    restart_follows,
                });
            true
        } else {
            false
        }
    }

    fn desired_slices(&self) -> Vec<Slice> {
        let mut slices = vec![Slice::Agents];
        if self.active_want_sessions || self.active_tab_slice == Some(Slice::Sessions) {
            slices.push(Slice::Sessions);
        }
        if self.active_want_work {
            slices.push(Slice::Tasks);
            slices.push(Slice::Decisions);
        }
        if let Some(tab_slice) = self.active_tab_slice {
            if !slices.contains(&tab_slice) {
                slices.push(tab_slice);
            }
        }
        slices
    }

    fn record_loaded_slices(&mut self, slices: &[Slice]) {
        if is_all_slices(slices) {
            for s in Slice::ALL {
                self.loaded_slices.insert(s);
            }
        } else {
            for &s in slices {
                self.loaded_slices.insert(s);
            }
        }
    }

    fn merge_missing_refresh(effect: ModelEffect, missing: Vec<Slice>) -> ModelEffect {
        if missing.is_empty() {
            return effect;
        }
        match effect {
            ModelEffect::None => ModelEffect::Refresh {
                slices: missing,
                fresh: false,
            },
            ModelEffect::Refresh { mut slices, fresh } => {
                if !is_all_slices(&slices) {
                    for s in missing {
                        if !slices.contains(&s) {
                            slices.push(s);
                        }
                    }
                }
                ModelEffect::Refresh { slices, fresh }
            }
            ModelEffect::Batch(mut items) => {
                let mut merged = false;
                for item in &mut items {
                    if let ModelEffect::Refresh { slices, .. } = item {
                        if !is_all_slices(slices) {
                            for &s in &missing {
                                if !slices.contains(&s) {
                                    slices.push(s);
                                }
                            }
                        }
                        merged = true;
                        break;
                    }
                }
                if !merged {
                    items.push(ModelEffect::Refresh {
                        slices: missing,
                        fresh: false,
                    });
                }
                ModelEffect::Batch(items)
            }
            other => ModelEffect::combine(
                other,
                ModelEffect::Refresh {
                    slices: missing,
                    fresh: false,
                },
            ),
        }
    }

    fn force_effect_fresh(effect: ModelEffect) -> ModelEffect {
        match effect {
            ModelEffect::Refresh { slices, .. } => ModelEffect::Refresh {
                slices,
                fresh: true,
            },
            ModelEffect::Batch(items) => {
                ModelEffect::Batch(items.into_iter().map(Self::force_effect_fresh).collect())
            }
            other => other,
        }
    }

    fn stop_all_feeds(&mut self, wake_ui: bool, immediate_kill: bool) {
        self.active_want_fleet = false;
        self.active_want_sessions = false;
        self.active_want_work = false;
        self.active_tab_slice = None;
        self.pending_visible_fresh = false;
        self.loaded_slices.clear();
        self.pending_detail_item = None;
        self.work_known = false;
        self.work_want_gen = self.work_want_gen.wrapping_add(1);
        self.work_fresh = false;
        self.last_published_offers = None;
        self.last_published_work = None;
        self.last_published_panel_data = None;
        self.probing_local_host = false;
        self.local_only_view = false;
        self.awaiting_bus_connected = false;
        self.reconnect_at = None;
        self.reconnect_delay = self.initial_backoff();
        self.retry_read_at = None;
        self.retry_read_delay = self.initial_backoff();
        self.sessions_loaded = false;
        self.ever_delivered_sessions = false;
        self.last_sessions_shape = None;
        self.pending_restart_follows = false;
        self.model.stop_follow();
        self.follower.stop_follow();
        self.stop_transcript_followers();
        self.join_all_reads_bounded(immediate_kill);
        // Drain every completion from the joined in-flight read threads and hand it to
        // `model` (with `model.follow == false`) so `model.reads.full` and `model.reads.hosts`
        // clear cleanly and the next `start_follow()` can issue a fresh read immediately.
        let drained: Vec<WorkerMsg> = {
            let (lock, _) = &*self.control;
            let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
            ctrl.internal.drain(..).collect()
        };
        for msg in drained {
            match msg {
                WorkerMsg::FullReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.full_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::HostReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.host_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::ItemReadDone { read, result, .. } => {
                    if !self.detached_read_seqs.remove(&read.seq) {
                        let _ = self.model.item_read_done(&read, result, Utc::now());
                    }
                }
                WorkerMsg::LocalProbeDone { .. }
                | WorkerMsg::ActionDone { .. }
                | WorkerMsg::BusLine(_, _)
                | WorkerMsg::BusEnded(_, _) => {}
            }
        }
        self.model.load_error = None;
        self.sync_reads_busy();
        {
            let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
            state.active = false;
            state.has_fresh_snapshot = false;
            state.view = None;
            state.view_healthy = false;
            state.work_stale = true;
            state.loaded_slices.clear();
            state.in_flight_reads = 0;
            state.follower_pid = None;
            state.change_seq = state.change_seq.wrapping_add(1);
        }
        if wake_ui {
            (self.wake)();
        }
    }

    fn handle_demand(
        &mut self,
        want_fleet: bool,
        want_sessions: bool,
        want_work: bool,
        wanted_tab_slice: Option<Slice>,
        visible_gen: u64,
    ) {
        let fresh_on_visible = visible_gen != self.active_visible_gen;
        self.active_visible_gen = visible_gen;

        if !want_fleet {
            if self.active_want_fleet {
                self.stop_all_feeds(true, false);
            } else {
                self.stop_transcript_followers();
            }
            return;
        }

        if !self.active_want_fleet {
            self.active_want_fleet = true;
            self.active_want_sessions = want_sessions;
            self.active_want_work = want_work;
            self.active_tab_slice = wanted_tab_slice;
            self.loaded_slices.clear();
            self.work_want_gen = self.work_want_gen.wrapping_add(1);
            self.work_fresh = false;
            self.session_gen = self.session_gen.wrapping_add(1);
            self.snap_gen = 0;
            self.last_published_body = None;
            self.last_published_offers = None;
            self.last_published_work = None;
            self.last_published_panel_data = None;
            self.probing_local_host = false;
            self.local_only_view = false;
            self.pending_visible_fresh = false;
            self.awaiting_bus_connected = false;
            self.reconnect_at = None;
            self.reconnect_delay = self.initial_backoff();
            self.retry_read_at = None;
            self.retry_read_delay = self.initial_backoff();
            self.sessions_loaded = false;
            self.ever_delivered_sessions = false;
            self.last_sessions_shape = None;
            self.pending_restart_follows = fresh_on_visible && want_sessions;

            let slices = self.desired_slices();
            let _ = self.model.set_wanted_slices(slices);

            {
                let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
                state.active = true;
                state.session_gen = self.session_gen;
                state.has_fresh_snapshot = false;
                state.error = None;
                state.down_since = None;
                state.change_seq = state.change_seq.wrapping_add(1);
            }

            if let Some(cli_hosts) = self
                .opts
                .host_filter
                .resolve_cli_hosts(self.local_host.as_deref())
            {
                self.manager_cli.hosts.clone_from(&cli_hosts);
                let _ = self.model.set_hosts(cli_hosts);
                let eff = self.model.start_follow();
                let eff = if fresh_on_visible {
                    Self::force_effect_fresh(eff)
                } else {
                    eff
                };
                if let Err(why) = self.start_bus_stream() {
                    self.model.following = Follow::Ended(why.clone());
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(why);
                    self.schedule_reconnect();
                }
                self.dispatch_effect(eff);
            } else {
                // Non-`All` host filter before `local_host` is known: run a fast local-only
                // `manage view --local` probe first so we include this host in `--hosts` and
                // never contact unrequested remote peers.
                self.probing_local_host = true;
                self.local_only_view = matches!(self.opts.host_filter, HostFilter::LocalOnly);
                self.pending_visible_fresh = fresh_on_visible;
                self.spawn_local_probe();
            }
            return;
        }

        let sessions_changed = want_sessions != self.active_want_sessions;
        let work_changed = want_work != self.active_want_work;
        let tab_changed = wanted_tab_slice != self.active_tab_slice;
        if sessions_changed || work_changed || tab_changed || fresh_on_visible {
            let prev_tab = self.active_tab_slice;
            self.active_want_sessions = want_sessions;
            self.active_want_work = want_work;
            self.active_tab_slice = wanted_tab_slice;
            if work_changed {
                // Bump `work_want_gen` and clear `work_fresh` both when unwanting and while
                // re-wanted work is still refreshing so a late pre-unwant read or an unrelated
                // agents-only publish never clears `stale` early.
                self.work_want_gen = self.work_want_gen.wrapping_add(1);
                self.work_fresh = false;
                if !want_work {
                    self.loaded_slices.remove(&Slice::Tasks);
                    self.loaded_slices.remove(&Slice::Decisions);
                }
            }
            if tab_changed {
                if let Some(old_slice) = prev_tab {
                    if old_slice != Slice::Sessions || !want_sessions {
                        self.loaded_slices.remove(&old_slice);
                    }
                }
            }
            if sessions_changed {
                self.sessions_loaded = false;
                self.ever_delivered_sessions = false;
                self.last_sessions_shape = None;
                if !want_sessions {
                    self.pending_restart_follows = false;
                    self.stop_transcript_followers();
                    if self.active_tab_slice != Some(Slice::Sessions) {
                        self.loaded_slices.remove(&Slice::Sessions);
                    }
                }
            }
            if fresh_on_visible && want_sessions {
                self.pending_restart_follows = true;
            }
            let desired = self.desired_slices();
            let eff = if fresh_on_visible {
                let _ = self.model.set_wanted_slices(desired.clone());
                ModelEffect::Refresh {
                    slices: desired,
                    fresh: true,
                }
            } else {
                self.model.set_wanted_slices(desired)
            };
            if (work_changed && !want_work || tab_changed)
                && self.model.has_view
                && self.publish_snapshot(false)
            {
                (self.wake)();
            }
            if self.probing_local_host {
                self.pending_visible_fresh |= fresh_on_visible;
            } else {
                self.dispatch_effect(eff);
            }
            self.sync_reads_busy();
        }
    }

    fn handle_internal(&mut self, msg: WorkerMsg) {
        self.reap_finished_reads();
        match msg {
            WorkerMsg::BusLine(stream_gen, line) => {
                if !self.active_want_fleet || stream_gen != self.follower.generation() {
                    return;
                }
                // Clear stale `tool_input` on `waiting -> waiting` transitions while the fresh
                // `Slice::Agents` host read fetches the new prompt's redacted `tool_input`.
                if let BusLine::Status(e) = &line {
                    if e.status == "waiting" || e.event == "PermissionRequest" {
                        if let Some(h) = self.model.view.hosts.iter_mut().find(|h| h.host == e.host)
                        {
                            if let Some(a) = h.agents.iter_mut().find(|a| a.name == e.agent) {
                                a.tool_input.clear();
                            }
                        }
                    }
                }
                let eff = self.model.on_bus(&line);
                // When an agent is removed mid-stream, `Model::on_bus` immediately flips
                // `live = false` and starts a `HostRead { departed: true }`. Populate `status`
                // and `end_reason` on that row right away so `wall.attach` sees the reason even
                // before the departed host read returns.
                if let BusLine::Agent {
                    host,
                    agent,
                    change,
                    reason,
                    ..
                } = &line
                {
                    if change == "removed" {
                        if let Some(h) = self.model.view.hosts.iter_mut().find(|h| h.host == *host)
                        {
                            if let Some(a) =
                                h.agents.iter_mut().find(|a| !a.live && a.name == *agent)
                            {
                                a.status = "ended".to_string();
                                if a.end_reason.is_empty() {
                                    a.end_reason = if !reason.is_empty() {
                                        reason.clone()
                                    } else {
                                        "closed".to_string()
                                    };
                                }
                            }
                        }
                    }
                }
                let mut should_wake = self.drain_model_messages();
                match &line {
                    BusLine::Waiting => {
                        self.awaiting_bus_connected = true;
                        self.work_want_gen = self.work_want_gen.wrapping_add(1);
                        self.work_fresh = false;
                        self.retry_read_at = None;
                        self.record_bus_outage("waiting for the agent bus".to_string());
                        should_wake = false; // already woke inside `record_bus_outage` if changed
                    }
                    BusLine::Connected => {
                        self.awaiting_bus_connected = false;
                        self.reconnect_at = None;
                        self.reconnect_delay = self.initial_backoff();
                        self.retry_read_at = None;
                        self.retry_read_delay = self.initial_backoff();
                    }
                    BusLine::Status(_) | BusLine::Agent { .. } | BusLine::Alive { .. } => {
                        if self.model.has_view {
                            should_wake |= self.publish_snapshot(false);
                        }
                        if self.sessions_loaded && self.maybe_emit_sessions(false) {
                            should_wake = true;
                        }
                    }
                    BusLine::Message(_) => {
                        if self.model.has_view {
                            should_wake |= self.publish_snapshot(false);
                        }
                    }
                    BusLine::Session { .. } | BusLine::Changed { .. } => {
                        if self.sessions_loaded && self.maybe_emit_sessions(false) {
                            should_wake = true;
                        }
                    }
                }
                if should_wake {
                    (self.wake)();
                }
                self.dispatch_effect(eff);
                self.sync_reads_busy();
            }
            WorkerMsg::BusEnded(stream_gen, ended) => {
                if !self.follower.on_ended(stream_gen) || !self.active_want_fleet {
                    return;
                }
                self.retry_read_at = None;
                self.work_want_gen = self.work_want_gen.wrapping_add(1);
                self.work_fresh = false;
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .follower_pid = None;
                if self.model.bus_ended(&ended) {
                    if let Err(why) = self.start_bus_stream() {
                        self.model.following = Follow::Ended(why.clone());
                        self.awaiting_bus_connected = true;
                        self.record_bus_outage(why);
                        self.schedule_reconnect();
                    }
                } else {
                    self.awaiting_bus_connected = true;
                    self.record_bus_outage(ended.why);
                    self.schedule_reconnect();
                }
            }
            WorkerMsg::LocalProbeDone {
                read_id,
                session_gen,
                work_want_gen,
                slices: probe_slices,
                result,
            } => {
                self.finish_in_flight_read(read_id);
                if !self.active_want_fleet
                    || session_gen != self.session_gen
                    || !self.probing_local_host
                {
                    return;
                }
                self.probing_local_host = false;
                match result {
                    Ok(view) => {
                        self.retry_read_at = None;
                        self.retry_read_delay = self.initial_backoff();
                        let lh = local_host_of(&view);
                        if !lh.is_empty() {
                            self.local_host = Some(lh.to_string());
                        }
                        let cli_hosts = self
                            .opts
                            .host_filter
                            .resolve_cli_hosts(self.local_host.as_deref())
                            .unwrap_or_else(|| self.opts.host_filter.fallback_cli_hosts());
                        self.local_only_view =
                            matches!(self.opts.host_filter, HostFilter::LocalOnly)
                                && cli_hosts.is_empty();
                        self.manager_cli.hosts.clone_from(&cli_hosts);
                        let _ = self.model.set_hosts(cli_hosts);
                        let eff = self.model.start_follow();
                        let visible_fresh = std::mem::take(&mut self.pending_visible_fresh);
                        if matches!(self.opts.host_filter, HostFilter::LocalOnly) {
                            // The local-only probe fetched `probe_slices` (not whatever slices
                            // were turned on while the probe was in flight). Apply it using the
                            // exact issued `probe_slices`, then merge any newly wanted slices
                            // into a single Refresh effect so none are dropped.
                            let had_work = is_all_slices(&probe_slices)
                                || probe_slices.contains(&Slice::Tasks)
                                || probe_slices.contains(&Slice::Decisions);
                            let had_both_work = is_all_slices(&probe_slices)
                                || (probe_slices.contains(&Slice::Tasks)
                                    && probe_slices.contains(&Slice::Decisions));
                            let had_sessions = is_all_slices(&probe_slices)
                                || probe_slices.contains(&Slice::Sessions);
                            let mut follow_eff = if let Some(read) =
                                self.model.begin_refresh_with(&probe_slices, false)
                            {
                                let next = self.model.full_read_done(&read, Ok(view), Utc::now());
                                self.record_loaded_slices(&probe_slices);
                                if had_work
                                    && (self.model.view.tasks_error.is_empty()
                                        || self.model.view.decisions_error.is_empty())
                                {
                                    self.work_known = true;
                                }
                                if had_both_work && work_want_gen == self.work_want_gen {
                                    self.work_fresh = self.active_want_work
                                        && self.model.view.tasks_error.is_empty()
                                        && self.model.view.decisions_error.is_empty();
                                }
                                next
                            } else {
                                eff
                            };
                            let missing: Vec<Slice> = self
                                .desired_slices()
                                .into_iter()
                                .filter(|s| {
                                    !is_all_slices(&probe_slices) && !probe_slices.contains(s)
                                })
                                .collect();
                            follow_eff = Self::merge_missing_refresh(follow_eff, missing);
                            if visible_fresh {
                                follow_eff = Self::force_effect_fresh(follow_eff);
                            }
                            let mut should_wake = self.drain_model_messages();
                            should_wake |= self.publish_snapshot(true);
                            if had_sessions && self.active_want_sessions {
                                self.sessions_loaded = true;
                                should_wake |= self.maybe_emit_sessions(false);
                            }
                            if should_wake {
                                (self.wake)();
                            }
                            if let Err(why) = self.start_bus_stream() {
                                self.model.following = Follow::Ended(why.clone());
                                self.awaiting_bus_connected = true;
                                self.record_bus_outage(why);
                                self.schedule_reconnect();
                            }
                            self.dispatch_effect(follow_eff);
                            self.flush_pending_detail_item();
                        } else {
                            let eff = if visible_fresh {
                                Self::force_effect_fresh(eff)
                            } else {
                                eff
                            };
                            if let Err(why) = self.start_bus_stream() {
                                self.model.following = Follow::Ended(why.clone());
                                self.awaiting_bus_connected = true;
                                self.record_bus_outage(why);
                                self.schedule_reconnect();
                            }
                            self.dispatch_effect(eff);
                        }
                        self.sync_reads_busy();
                    }
                    Err(err) => {
                        if self.active_want_sessions && !self.ever_delivered_sessions {
                            self.inbox
                                .lock()
                                .expect("agents inbox mutex poisoned")
                                .events
                                .push_back(WorkerEvent::SessionsError(err.clone()));
                        }
                        self.record_bus_outage(err);
                        self.schedule_read_retry();
                    }
                }
            }
            WorkerMsg::FullReadDone {
                read_id,
                session_gen,
                work_want_gen,
                read,
                result,
            } => {
                self.finish_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    // `stop_all_feeds` already cleared every joined and detached read's marker
                    // in `model.reads` before `session_gen` can advance; drop late arrivals
                    // without calling `full_read_done(Err)` (which would clear `reads.stale` /
                    // `came_up` / `items_stale` and take `full_again` regardless of `seq`).
                    self.detached_read_seqs.remove(&read.seq);
                    return;
                }
                let ok = result.is_ok();
                if let Ok(view) = &result {
                    let lh = local_host_of(view);
                    if !lh.is_empty() {
                        self.local_host = Some(lh.to_string());
                    }
                }
                let had_sessions = read.slices.is_empty() || read.slices.contains(&Slice::Sessions);
                let had_work = is_all_slices(&read.slices)
                    || read.slices.contains(&Slice::Tasks)
                    || read.slices.contains(&Slice::Decisions);
                let had_both_work = is_all_slices(&read.slices)
                    || (read.slices.contains(&Slice::Tasks)
                        && read.slices.contains(&Slice::Decisions));
                let eff = self.model.full_read_done(&read, result, Utc::now());
                if ok {
                    self.record_loaded_slices(&read.slices);
                    if had_work
                        && (self.model.view.tasks_error.is_empty()
                            || self.model.view.decisions_error.is_empty())
                    {
                        self.work_known = true;
                    }
                    if had_both_work && work_want_gen == self.work_want_gen {
                        self.work_fresh = self.active_want_work
                            && self.model.view.tasks_error.is_empty()
                            && self.model.view.decisions_error.is_empty();
                    } else if had_work
                        && (!self.model.view.tasks_error.is_empty()
                            || !self.model.view.decisions_error.is_empty())
                    {
                        self.work_fresh = false;
                    }
                    self.retry_read_at = None;
                    self.retry_read_delay = self.initial_backoff();
                    let mut should_wake = self.drain_model_messages();
                    should_wake |= self.publish_snapshot(true);
                    if had_sessions && self.active_want_sessions {
                        self.sessions_loaded = true;
                        should_wake |= self.maybe_emit_sessions(false);
                    }
                    if should_wake {
                        (self.wake)();
                    }
                    self.flush_pending_detail_item();
                } else {
                    if had_work {
                        self.work_fresh = false;
                    }
                    let err = self
                        .model
                        .load_error
                        .clone()
                        .unwrap_or_else(|| "manage view failed".to_string());
                    if had_sessions && self.active_want_sessions && !self.ever_delivered_sessions {
                        self.inbox
                            .lock()
                            .expect("agents inbox mutex poisoned")
                            .events
                            .push_back(WorkerEvent::SessionsError(err.clone()));
                    }
                    self.record_bus_outage(err);
                    // While the bus stream stays up, recover from a failed full read via bounded
                    // exponential backoff (stops on first success and while idle).
                    if matches!(self.model.following, Follow::On)
                        && !self.awaiting_bus_connected
                        && matches!(eff, ModelEffect::None)
                    {
                        self.schedule_read_retry();
                    }
                }
                self.dispatch_effect(eff);
                self.sync_reads_busy();
            }
            WorkerMsg::HostReadDone {
                read_id,
                session_gen,
                read,
                result,
            } => {
                self.finish_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    self.detached_read_seqs.remove(&read.seq);
                    return;
                }
                let ok = result.is_ok();
                let had_sessions = read.slices.is_empty() || read.slices.contains(&Slice::Sessions);
                let eff = self.model.host_read_done(&read, result, Utc::now());
                if ok && self.model.has_view {
                    let mut should_wake = self.drain_model_messages();
                    should_wake |= self.publish_snapshot(false);
                    if had_sessions && self.active_want_sessions {
                        self.sessions_loaded = true;
                        should_wake |= self.maybe_emit_sessions(false);
                    }
                    if should_wake {
                        (self.wake)();
                    }
                }
                self.dispatch_effect(eff);
                self.sync_reads_busy();
            }
            WorkerMsg::ItemReadDone {
                read_id,
                session_gen,
                read,
                result,
            } => {
                self.finish_in_flight_read(read_id);
                if !self.active_want_fleet || session_gen != self.session_gen {
                    self.detached_read_seqs.remove(&read.seq);
                    return;
                }
                let ok = result.is_ok();
                let eff = self.model.item_read_done(&read, result, Utc::now());
                if ok && self.model.has_view && self.publish_snapshot(false) {
                    (self.wake)();
                }
                self.dispatch_effect(eff);
                self.sync_reads_busy();
            }
            WorkerMsg::ActionDone { refresh_slices } => {
                if !self.active_want_fleet || self.probing_local_host || refresh_slices.is_empty() {
                    return;
                }
                let wanted = self.desired_slices();
                let to_refresh: Vec<Slice> = refresh_slices
                    .into_iter()
                    .filter(|s| wanted.contains(s))
                    .collect();
                if !to_refresh.is_empty() {
                    self.dispatch_effect(ModelEffect::Refresh {
                        slices: to_refresh,
                        fresh: true,
                    });
                    self.sync_reads_busy();
                }
            }
        }
    }

    fn handle_reconnect(&mut self) {
        if !self.active_want_fleet || self.probing_local_host {
            return;
        }
        self.model.bus_started();
        self.awaiting_bus_connected = true;
        if let Err(why) = self.start_bus_stream() {
            self.model.following = Follow::Ended(why.clone());
            self.record_bus_outage(why);
            self.schedule_reconnect();
        }
    }

    fn handle_retry_read(&mut self) {
        if !self.active_want_fleet {
            return;
        }
        if self.local_host.is_none() && self.opts.host_filter != HostFilter::All {
            if !self.probing_local_host {
                self.probing_local_host = true;
                self.spawn_local_probe();
            }
            return;
        }
        if !matches!(self.model.following, Follow::On)
            || self.awaiting_bus_connected
            || self.model.reads.busy()
        {
            return;
        }
        let slices = self.model.wanted_slices_vec();
        if !slices.is_empty() {
            self.dispatch_effect(ModelEffect::Refresh {
                slices,
                fresh: true,
            });
        }
    }

    fn resolve_session(&mut self, session_id: &str) -> Result<SessionInfo, String> {
        if let Ok(found) = resolve_session_in_list(&self.cached_sessions, session_id) {
            return Ok(found);
        }
        let local_host = local_host_of(&self.model.view);
        if let Some(local) = self.model.view.hosts.iter().find(|h| h.host == local_host) {
            for a in &local.agents {
                if a.transcript.is_empty() {
                    continue;
                }
                let derived_sid = if !a.session_id.is_empty() {
                    a.session_id.as_str()
                } else if a.harness == "claude" {
                    a.transcript
                        .rsplit(['/', '\\'])
                        .next()
                        .and_then(|b| b.strip_suffix(".jsonl"))
                        .unwrap_or("")
                } else {
                    ""
                };
                if derived_sid == session_id || a.transcript == session_id {
                    return Ok(SessionInfo {
                        session_id: if derived_sid.is_empty() {
                            session_id.to_string()
                        } else {
                            derived_sid.to_string()
                        },
                        harness: a.harness.clone(),
                        path: a.transcript.clone(),
                        size: u64::try_from(a.transcript_size).unwrap_or(0),
                        mtime: a.transcript_mtime.clone(),
                        cwd: a.cwd.clone(),
                        status: a.status.clone(),
                        end_reason: a.end_reason.clone(),
                        ..SessionInfo::default()
                    });
                }
            }
        }
        if self.active_want_fleet {
            let no_cancel = AtomicBool::new(false);
            let spec = ViewReadSpec {
                slices: &[Slice::Sessions],
                host: None,
                fresh: false,
                departed: false,
                local_only: true,
            };
            let view = run_view_bounded(
                &self.manager_cli,
                &spec,
                self.view_read_timeout(),
                &no_cancel,
                &self.shutdown_cancel,
            )?;
            self.cached_sessions = local_sessions_from_view(&view);
            return resolve_session_in_list(&self.cached_sessions, session_id)
                .map_err(|e| e.to_string());
        }
        Err(format!("session not found: {session_id}"))
    }

    fn handle_cmd(&mut self, cmd: WorkerCmd) {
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
                        let _ = self.model.set_hosts(cli_hosts);
                        let eff = self.model.start_follow();
                        if let Err(why) = self.start_bus_stream() {
                            self.model.following = Follow::Ended(why.clone());
                            self.awaiting_bus_connected = true;
                            self.record_bus_outage(why);
                            self.schedule_reconnect();
                        }
                        self.dispatch_effect(eff);
                    } else {
                        let eff = self.model.set_hosts(cli_hosts);
                        if self.model.has_view && self.publish_snapshot(false) {
                            (self.wake)();
                        }
                        self.dispatch_effect(eff);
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
                    if !self.probing_local_host {
                        self.probing_local_host = true;
                        self.spawn_local_probe();
                    }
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
fn run_agents_worker(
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
            WorkItem::Command(cmd) => state.handle_cmd(cmd),
            WorkItem::Reconnect => state.handle_reconnect(),
            WorkItem::RetryRead => state.handle_retry_read(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use wall_core::model::WallEffect;
    use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wall-agents-test-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_stub(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    /// How long a test waits for the stub `agent` CLI to be run and read. It returns as soon
    /// as the answer is there, so the room costs nothing on a quiet machine. At three seconds
    /// (until 2026-11-27) one of these failed under a load average of 8 to 11, with nothing
    /// wrong but the wait: a subprocess start can take that long beside other builds. (The
    /// same class agent-feed's own tests gave a minute for.)
    const STUB_WAIT: Duration = Duration::from_secs(60);

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    /// A stub `agent` serving `manage view --json` from `view` and `events --all-hosts --json
    /// --all-kinds` (printing `connected`, writing its pid to `pid`, then sleeping); while `down`
    /// exists both die at once with `the bus is down` on stderr.
    fn write_fleet_stub(stub: &Path, view: &Path, pid: &Path, down: &Path) {
        write_stub(
            stub,
            &format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                 manage)\n\
                   if [ -f '{down}' ]; then echo 'the bus is down' >&2; exit 1; fi\n\
                   cat '{view}'\n\
                   ;;\n\
                 events)\n\
                   if [ -f '{down}' ]; then echo 'the bus is down' >&2; exit 1; fi\n\
                   echo $$ > '{pid}'\n\
                   printf '{{\"kind\":\"connected\"}}\\n'\n\
                   exec sleep 600 ;;\n\
                 esac\n",
                down = down.display(),
                pid = pid.display(),
                view = view.display(),
            ),
        );
    }

    /// One local agent, `name`, with `status`, as an `agent manage view --json` payload.
    fn fleet_view_json(name: &str, status: &str) -> String {
        serde_json::json!({
            "at": "2026-11-27T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents"],
                "data": { "dir": "/s/main" },
                "agents": [{
                    "name": name,
                    "backend": "claude",
                    "session": name,
                    "namespace": "agents",
                    "created_at": "2026-11-27T10:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": status
                }]
            }]
        })
        .to_string()
    }

    fn fast_fleet_options(stub: &Path) -> WallAgentsOptions {
        WallAgentsOptions {
            cli: AgentCli::shell_script(stub),
            host_filter: HostFilter::All,
            initial_backoff: Duration::from_millis(40),
            max_backoff: Duration::from_millis(80),
            view_read_timeout: VIEW_READ_TIMEOUT,
            ..WallAgentsOptions::default()
        }
    }

    /// What the wall lists of the bus: `(target, status)` per live agent.
    fn bus_rows(wall: &Wall) -> Vec<(String, String)> {
        wall_core::bus::bus_hosts(wall.bus_snapshot())
            .into_iter()
            .flat_map(|h| h.agents)
            .map(|a| (a.target.clone(), a.agent.status.clone().unwrap_or_default()))
            .collect()
    }

    /// While the fleet feed is down the wall keeps the fleet it last read and says since
    /// when (`agents: last seen HH:MM`), so a frozen list never passes as live; when a
    /// child is up again the mark goes.
    #[test]
    fn a_fleet_feed_that_goes_down_marks_the_list_stale_until_it_is_back() {
        let scratch = Scratch::new("feed-down");
        let (stub, view, pid, down) = (
            scratch.0.join("agent"),
            scratch.0.join("view.json"),
            scratch.0.join("events.pid"),
            scratch.0.join("down"),
        );
        fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
        write_fleet_stub(&stub, &view, &pid, &down);

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !bus_rows(&wall).is_empty()
        }));
        assert_eq!(
            bus_rows(&wall),
            vec![("helper@laptop-2".to_string(), "processing".to_string())]
        );
        assert_eq!(wall.bus_stale(), None, "a feed that is up marks nothing");
        assert_eq!(wall.sidebar_bus_snapshot().stale, None);

        // Wait until the events stream wrote its pid so we can kill it.
        assert!(wait_until(STUB_WAIT, || pid.exists()));

        // The CLI dies, and cannot come back while `down` exists.
        let before_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(&down, "").unwrap();
        let events_pid = fs::read_to_string(&pid).unwrap().trim().to_string();
        assert!(std::process::Command::new("kill")
            .arg(&events_pid)
            .status()
            .unwrap()
            .success());
        let mut redrawn = false;
        assert!(wait_until(STUB_WAIT, || {
            redrawn |= agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_some()
        }));
        assert!(redrawn, "going stale asks for a frame");
        let stale = wall.bus_stale().cloned().unwrap();
        assert!(
            stale.since_ms >= before_ms.saturating_sub(1_000),
            "{stale:?} vs {before_ms}"
        );
        let clock: Vec<&str> = stale.clock.split(':').collect();
        assert!(
            clock.len() == 2
                && clock
                    .iter()
                    .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit())),
            "a wall-clock HH:MM: {:?}",
            stale.clock
        );
        assert_eq!(stale.clock, local_clock_hhmm(stale.since_ms / 1000));
        // The fleet it last read is still listed, and everything that draws it is told.
        assert_eq!(
            bus_rows(&wall),
            vec![("helper@laptop-2".to_string(), "processing".to_string())]
        );
        assert_eq!(wall.sidebar_bus_snapshot().stale, Some(stale.clone()));
        let said = wall.run("wall.bus").text;
        assert!(
            said.starts_with(&format!(
                "agents: last seen {} (the agents feed is down: ",
                stale.clock
            )) && said.contains("helper@laptop-2 processing"),
            "{said}"
        );
        // Still down several failed restarts later, since the same moment, and saying
        // what the restarts now die of.
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_reason().contains("the bus is down")
        }));
        assert_eq!(
            wall.bus_stale(),
            Some(&stale),
            "down since the first failure"
        );

        // The bus is back, with the helper idle now: the mark goes, the fleet moves.
        fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
        fs::remove_file(&down).unwrap();
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_none()
        }));
        assert_eq!(
            bus_rows(&wall),
            vec![("helper@laptop-2".to_string(), "idle".to_string())]
        );
        assert!(!wall.run("wall.bus").text.contains("last seen"));
        agents.shutdown();
    }

    /// A follower started anew counts its snapshots from 1 again. The sidebar closed (the
    /// follower stops), the fleet changes, the sidebar opens: the new follower's first
    /// snapshot has the generation the old one ended on. It is another fleet, and the wall
    /// must take it. Until 2026-11-27 it compared generations and kept the old list.
    #[test]
    fn a_follower_started_anew_replaces_the_fleet_though_its_generation_repeats() {
        let scratch = Scratch::new("regen");
        let (stub, view, pid, down) = (
            scratch.0.join("agent"),
            scratch.0.join("view.json"),
            scratch.0.join("events.pid"),
            scratch.0.join("down"),
        );
        fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
        write_fleet_stub(&stub, &view, &pid, &down);

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !bus_rows(&wall).is_empty()
        }));
        assert_eq!(
            bus_rows(&wall),
            vec![("helper@laptop-2".to_string(), "processing".to_string())]
        );
        assert_eq!(agents.last_fleet.as_ref().map(|f| f.gen), Some(1));

        // Sidebar closed: nothing wants the fleet, and the follower is stopped.
        assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        // With no feed running, the fleet the wall still holds is as of when the last
        // one was up, and says so.
        let _ = agents.pump(&mut wall, 0.0);
        let closed = wall.bus_stale().cloned();
        assert!(
            closed.is_some(),
            "a fleet no feed is reading is marked stale"
        );

        // Meanwhile the helper is cleaned up and another agent is at work.
        fs::write(&view, fleet_view_json("other", "waiting")).unwrap();
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        let other = vec![("other@laptop-2".to_string(), "waiting".to_string())];
        let mut shown_unmarked = None;
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                // Until the new follower's first snapshot the old list shows, and
                // never as live: marked as of the moment the last feed was up.
                if bus_rows(&wall) != other && wall.bus_stale() != closed.as_ref() {
                    shown_unmarked
                        .get_or_insert_with(|| (bus_rows(&wall), wall.bus_stale().cloned()));
                }
                bus_rows(&wall) == other
            }),
            "the reopened sidebar still lists {:?}",
            bus_rows(&wall)
        );
        assert_eq!(
            shown_unmarked, None,
            "the old list, before the first snapshot, as (rows, stale)"
        );
        assert_eq!(wall.bus_stale(), None, "the first snapshot clears the mark");
        assert_eq!(
            agents.last_fleet.as_ref().map(|f| f.gen),
            Some(1),
            "the same generation, another fleet"
        );
        agents.shutdown();
    }

    #[test]
    fn local_clock_is_an_hh_mm_of_this_machines_zone() {
        // Every zone's offset from UTC is a multiple of 15 minutes, so the minutes agree
        // with UTC's to that step whatever zone the test runs in.
        for secs in [
            0u64,
            1_795_000_000,
            1_795_000_000 + 59,
            1_795_003_540,
            4_102_444_800,
        ] {
            let got = local_clock_hhmm(secs);
            let (h, m) = got.split_once(':').expect("HH:MM");
            let (h, m): (u64, u64) = (h.parse().unwrap(), m.parse().unwrap());
            assert!(got.len() == 5 && h < 24 && m < 60, "{got}");
            assert_eq!((m + 60 - (secs / 60) % 60) % 15, 0, "{got} at {secs}");
        }
    }

    /// The menu's management rows run `agent <action> <target>` off the window
    /// thread and say what `agent` answered as a notice; a verb `agent` would
    /// not take is refused before anything runs.
    #[test]
    fn managing_an_agent_runs_agent_and_says_what_it_answered() {
        let scratch = Scratch::new("manage");
        let calls_file = scratch.0.join("calls.log");
        let stub = scratch.0.join("agent");
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 case \"$1\" in cleanup) echo \"removed $2\" ;; revive) echo \"no handoff\" >&2; exit 1 ;; esac\n\
                 exit 0\n",
                calls_file.display()
            ),
        );
        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        let view: View = serde_json::from_value(serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "agents": [
                    {
                        "name": "lead",
                        "backend": "claude",
                        "live": true,
                        "status": "idle",
                        "session": "lead"
                    },
                    {
                        "name": "old-helper",
                        "backend": "claude",
                        "live": true,
                        "status": "ended",
                        "session_id": "sess-old"
                    }
                ]
            }]
        }))
        .unwrap();
        seed_test_view(&agents, view, true, false, &[Slice::Agents]);

        for bad in [
            "wall.agent.manage",
            "wall.agent.manage cleanup lead@laptop-2",
            "wall.agent.cleanup --all",
            "wall.agent.revive",
        ] {
            assert!(agents.run_verb(&mut wall, bad).is_err(), "{bad}");
        }
        // `cleanup` and `revive` are local-only and pass the bare agent name (not `name@host`).
        let asked = agents.run_verb(&mut wall, "wall.agent.cleanup lead@laptop-2");
        assert!(!asked.is_err(), "{asked:?}");
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.notice() == Some("agent cleanup lead@laptop-2: removed lead")
            }),
            "notice: {:?}",
            wall.notice()
        );
        let _ = agents.run_verb(&mut wall, "wall agent revive old-helper");
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.notice().is_some_and(|n| {
                    n.starts_with("agent revive old-helper failed:") && n.contains("no handoff")
                })
            }),
            "notice: {:?}",
            wall.notice()
        );
        let calls = fs::read_to_string(&calls_file).unwrap_or_default();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["cleanup lead", "revive old-helper"]
        );
        agents.shutdown();
    }

    #[test]
    fn idle_wall_spawns_zero_agent_commands() {
        let scratch = Scratch::new("idle");
        let calls_file = scratch.0.join("calls.log");
        let stub = scratch.0.join("agent");

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                calls_file.display()
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("zsh"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("vim"));
        let _ = wall.drain_effects();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                // Even with a tight 25ms backoff, an idle wall must never invoke `agent`.
                initial_backoff: Duration::from_millis(25),
                max_backoff: Duration::from_millis(50),
                ..WallAgentsOptions::default()
            },
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        for _ in 0..5 {
            assert!(
                !agents.pump(&mut wall, 0.0),
                "idle wall pump must report no changes"
            );
            thread::sleep(Duration::from_millis(25));
        }
        assert!(agents.is_idle(), "idle wall must report is_idle()");
        agents.shutdown();

        let invocations = fs::read_to_string(&calls_file).unwrap_or_default();
        assert!(
            invocations.is_empty(),
            "idle wall with plain terminals and closed views must invoke `agent` 0 times, got:\n{invocations}"
        );
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stub_agent_drives_bus_snapshot_open_view_live_follow_load_earlier_and_jump() {
        let scratch = Scratch::new("full");
        let stub = scratch.0.join("agent");
        let calls_file = scratch.0.join("calls.log");
        let transcript_file = scratch.0.join("coder-session.jsonl");
        let follow_extra = scratch.0.join("follow-extra.jsonl");
        let view_agents_only = scratch.0.join("view-agents.json");
        let view_with_sessions = scratch.0.join("view-all.json");
        let initial_page = scratch.0.join("page-tail.jsonl");
        let earlier_page = scratch.0.join("page-earlier.jsonl");

        // Ensure `transcript_file` has >= 1024 bytes on disk so `until = 700` in `load_earlier`
        // stays below `stat_size` without clamping.
        fs::write(&transcript_file, "\n".repeat(1200)).unwrap();
        fs::write(&follow_extra, "").unwrap();
        fs::write(&calls_file, "").unwrap();

        let agent_row = serde_json::json!({
            "name": "coder",
            "backend": "claude",
            "model": "claude-opus-4-6",
            "session": "coder",
            "namespace": "agents",
            "cwd": "/Users/user/work",
            "created_at": "2026-11-26T17:55:00Z",
            "live": true,
            "attached": true,
            "status": "processing",
            "session_id": "sess-coder-1",
            "transcript": transcript_file,
            "harness": "claude"
        });
        let session_row = serde_json::json!({
            "session_id": "sess-coder-1",
            "harness": "claude",
            "path": transcript_file,
            "size": 1200,
            "mtime": "2026-11-26T18:00:00Z",
            "cwd": "/Users/user/work",
            "project": "glyph3d-rs",
            "title": "Build native WallAgents",
            "status": "processing",
            "agent": "coder"
        });
        fs::write(
            &view_agents_only,
            serde_json::json!({
                "at": "2026-11-26T18:00:00Z",
                "host": "mac-dev",
                "hosts": [{
                    "host": "mac-dev",
                    "reachable": true,
                    "slices": ["agents"],
                    "data": { "dir": "/tmp/fake-store" },
                    "agents": [agent_row]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &view_with_sessions,
            serde_json::json!({
                "at": "2026-11-26T18:00:00Z",
                "host": "mac-dev",
                "hosts": [{
                    "host": "mac-dev",
                    "reachable": true,
                    "slices": ["agents", "sessions"],
                    "data": { "dir": "/tmp/fake-store" },
                    "agents": [agent_row],
                    "sessions": [session_row]
                }]
            })
            .to_string(),
        )
        .unwrap();

        // Initial tail window starts at `at: 500` (so `oldest_at = 500`, `has_earlier = true`),
        // includes an orphan `update` for `ev-0` (which preceded `at: 500`), and includes a
        // provisional Stop-hook `say` that must be pruned before `--follow` starts!
        let tail_lines = [
            serde_json::json!({
                "type": "session",
                "session_id": "sess-coder-1",
                "harness": "claude",
                "cwd": "/Users/user/work",
                "title": "Build native WallAgents",
                "status": "processing"
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "update",
                "id": "ev-0",
                "seq": 2,
                "at": 500,
                "line": 5,
                "ts": "2026-11-26T18:00:01Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "tool",
                "tool": {
                    "id": "c0",
                    "name": "Bash",
                    "action": "bash",
                    "detail": "cargo test",
                    "result": { "status": "ok", "output": "test result: ok. 17 passed" }
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-1",
                "seq": 3,
                "at": 700,
                "line": 8,
                "ts": "2026-11-26T18:00:02Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "prompt",
                "prompt": { "origin": "human", "text": "Wire WallAgents off the window thread" }
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-prov",
                "seq": 4,
                "at": 900,
                "line": 10,
                "ts": "2026-11-26T18:00:03Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "provisional stop hook", "final": true, "provisional": true }
            })
            .to_string(),
        ];
        fs::write(&initial_page, format!("{}\n", tail_lines.join("\n"))).unwrap();

        let older_lines = [serde_json::json!({
            "type": "event",
            "op": "add",
            "id": "ev-0",
            "seq": 1,
            "at": 0,
            "line": 1,
            "ts": "2026-11-26T18:00:00Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "tool",
            "tool": {
                "call_id": "c0",
                "name": "Bash",
                "action": "bash",
                "status": "pending",
                "input": "cargo test",
                "summary": "$ cargo test"
            }
        })
        .to_string()];
        fs::write(&earlier_page, format!("{}\n", older_lines.join("\n"))).unwrap();

        // Stub `agent` shell script serving `manage view`, `events`, and `transcript`.
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{calls}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 sub=\"${{1:-}}\"\n\
                 [ $# -gt 0 ] && shift\n\
                 case \"$sub\" in\n\
                   manage)\n\
                     case \" $* \" in\n\
                       *\"sessions\"*) cat '{view_all}' ;;\n\
                       *) cat '{view_agents}' ;;\n\
                     esac\n\
                     ;;\n\
                   events)\n\
                     printf '{{\"kind\":\"connected\"}}\\n'\n\
                     exec sleep 600\n\
                     ;;\n\
                   transcript)\n\
                     mode=\"window\"\n\
                     until_val=\"\"\n\
                     while [ $# -gt 0 ]; do\n\
                       case \"$1\" in\n\
                         --follow) mode=\"follow\" ;;\n\
                         --until) shift; until_val=\"$1\" ;;\n\
                       esac\n\
                       shift\n\
                     done\n\
                     if [ \"$mode\" = \"follow\" ]; then\n\
                       exec tail -n +1 -f '{follow_extra}'\n\
                     elif [ \"$until_val\" = \"700\" ]; then\n\
                       cat '{earlier}'\n\
                     else\n\
                       cat '{initial}'\n\
                     fi\n\
                     ;;\n\
                   *)\n\
                     exit 1\n\
                     ;;\n\
                 esac\n",
                calls = calls_file.display(),
                view_all = view_with_sessions.display(),
                view_agents = view_agents_only.display(),
                earlier = earlier_page.display(),
                initial = initial_page.display(),
                follow_extra = follow_extra.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("zsh"));
        let _ = wall.drain_effects();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                initial_backoff: Duration::from_millis(50),
                max_backoff: Duration::from_millis(200),
                ..WallAgentsOptions::default()
            },
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        // `gx-coder` is an agent terminal, so `pump` starts following `Slice::Agents` ONLY (not
        // `Slice::Sessions`) and delivers `Wall::set_bus_snapshot`.
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.run("wall.bus").text.contains("coder")
            }),
            "bus snapshot should populate wall.bus, got: {}",
            wall.run("wall.bus").text
        );
        let calls_before_view = fs::read_to_string(&calls_file).unwrap_or_default();
        assert!(
            !calls_before_view.contains("sessions"),
            "sessions slice must not be requested while no Agent View is open; calls:\n{calls_before_view}"
        );

        // Open Agent View on `gx-coder`: `pump` enables `Slice::Sessions`, pairs `sess-coder-1`,
        // reads the tail window, prunes the provisional reply, and starts `--follow`!
        let open_reply = agents.run_verb(&mut wall, "wall.agent gx-coder open");
        assert!(
            open_reply.text.contains("open"),
            "reply: {}",
            open_reply.text
        );

        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let host = WallHostAdapter {
                    wall: &wall,
                    fleet: agents.last_fleet.as_ref(),
                    live_meta: &agents.live_meta,
                };
                agents
                    .views()
                    .describe(&host, "gx-coder")
                    .is_some_and(|d| d.following && d.rows.len() == 1)
            }),
            "Agent View should hydrate `ev-1`, prune `ev-prov`, hold `ev-0` in orphans, and enter following"
        );

        // Unpin `stick_bottom`, stamp live terminal scrollback metadata, and append a live `add` +
        // `update` to `follow_extra`.
        agents.set_live_terminal_meta(
            "gx-coder",
            LiveTerminalMeta {
                scrollback_rows: 120,
                view: 0,
                cursor_row: 14,
                alt_screen: false,
                pwd: "/Users/user/work".to_string(),
                title: "claude".to_string(),
            },
        );
        agents.set_stick_bottom(&wall, "gx-coder", false).unwrap();

        let live_events = format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-live",
                "seq": 5,
                "at": 950,
                "line": 12,
                "ts": "2026-11-26T18:00:05Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "WallAgents is live!", "final": true }
            }),
            serde_json::json!({
                "type": "event",
                "op": "update",
                "id": "ev-live",
                "seq": 6,
                "at": 990,
                "line": 13,
                "ts": "2026-11-26T18:00:06Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "WallAgents is live and updated!", "final": true }
            }),
        );
        fs::write(&follow_extra, live_events).unwrap();

        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let host = WallHostAdapter {
                    wall: &wall,
                    fleet: agents.last_fleet.as_ref(),
                    live_meta: &agents.live_meta,
                };
                agents.views().describe(&host, "gx-coder").is_some_and(|d| {
                    d.rows.len() == 2
                        && d.unread_count == 1
                        && d.rows[1].summary.summary.contains("live and updated")
                })
            }),
            "live add + in-place update should fold into rows and increment unread_count"
        );

        // `wall.agent.earlier` loads `ev-0` before byte 700 (`ev-1`'s `at`) and adopts the orphan
        // `ok` update (clearing `"pending"`'s `"…"` status badge and attaching `"17 passed"`).
        let earlier_reply = agents.run_verb(&mut wall, "wall.agent.earlier gx-coder");
        assert!(
            !earlier_reply.text.starts_with("ERR:"),
            "earlier failed: {}",
            earlier_reply.text
        );

        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.describe(&wall, "gx-coder").is_some_and(|d| {
                    d.rows.len() == 3
                        && !d.has_earlier
                        && d.rows[0].summary.id == "ev-0"
                        && d.rows[0].summary.status == "ok"
                        && d.rows[0].summary.stat.is_empty()
                })
            }),
            "load_earlier should prepend `ev-0` and adopt its `status: ok` orphan update"
        );

        // `wall.agent.show` + `wall.agent.expand` + `wall.agent.collapse` work end-to-end.
        let show_reply = agents.run_verb(&mut wall, "wall.agent.show gx-coder ev-0 full");
        assert!(
            !show_reply.text.starts_with("ERR:"),
            "show failed: {}",
            show_reply.text
        );
        let shown_detail = agents
            .describe(&wall, "gx-coder")
            .and_then(|d| d.rows.into_iter().next()?.detail)
            .expect("ev-0 expanded detail");
        assert!(
            shown_detail.body.contains("17 passed"),
            "adopted orphan update should carry tool result: {shown_detail:?}"
        );
        let collapse_reply = agents.run_verb(&mut wall, "wall.agent.collapse gx-coder all");
        assert!(!collapse_reply.text.starts_with("ERR:"));

        // Advance scrollback so jumping to `ev-live` (stamped at scrollback 120, cursor_row 14)
        // scrolls up into primary history via `WallEffect::ScrollTerminal`!
        agents.set_live_terminal_meta(
            "gx-coder",
            LiveTerminalMeta {
                scrollback_rows: 200,
                view: 0,
                cursor_row: 5,
                alt_screen: false,
                pwd: "/Users/user/work".to_string(),
                title: "claude".to_string(),
            },
        );
        let _ = agents.pump(&mut wall, 0.0);
        let _ = wall.drain_effects();

        let jump_reply = agents.run_verb(&mut wall, "wall.agent.jump gx-coder ev-live");
        assert!(
            jump_reply.text.contains("jumped to ev-live"),
            "jump reply: {}",
            jump_reply.text
        );
        let effects = wall.drain_effects();
        assert!(
            effects.iter().any(|e| matches!(
                e,
                WallEffect::ScrollTerminal { id, lines, .. } if id == "gx-coder" && *lines > 0
            )),
            "jumping to an older write-time anchor must emit a positive (+up into history) ScrollTerminal effect, got: {effects:?}"
        );

        let live_jump = agents.run_verb(&mut wall, "wall.agent.jump gx-coder live");
        assert!(live_jump.text.contains("scrolled to live"));
        let live_effects = wall.drain_effects();
        assert!(
            live_effects
                .iter()
                .any(|e| matches!(e, WallEffect::ScrollTerminalLive { id } if id == "gx-coder")),
            "jumping to live must emit ScrollTerminalLive, got: {live_effects:?}"
        );

        // Test egui `panel_input` & `apply_panel_outputs` (`take_clicked_focus_id` +
        // `take_stick_bottom_changes`).
        #[cfg(feature = "egui-ui")]
        {
            wall.set_viewport(800.0, 500.0, 2.0);
            let _ = wall.run("wall.fit");
            for step in 1..=30 {
                let _ = wall.tick(0.05, f64::from(step) * 50.0);
            }
            let _ = wall.run("terminal.focus t2");
            assert_eq!(wall.focused_id(), Some("t2"));
            let pose_before = wall.camera().pose();

            let input = agents.panel_input(&wall, (1600, 1000), 2.0);
            assert_eq!(input.cards.len(), 1);
            assert_eq!(input.cards[0].view.id, "gx-coder");
            assert!(input.cards[0].terminal_screen_rect.is_some());

            let mut panel_state = AgentViewPanelState::new();
            panel_state.clicked_focus_id = Some("gx-coder".to_string());
            panel_state
                .stick_bottom_changes
                .push(("gx-coder".to_string(), true));
            let changed = agents.apply_panel_outputs(&mut wall, &mut panel_state, &[]);
            assert!(changed);
            assert_eq!(
                wall.focused_id(),
                Some("gx-coder"),
                "take_clicked_focus_id must focus terminal without camera-framing"
            );
            assert_eq!(
                wall.camera().pose(),
                pose_before,
                "clicking card focuses terminal without moving the camera"
            );
            let after_input = agents.panel_input(&wall, (1600, 1000), 2.0);
            assert_eq!(
                after_input.cards[0].view.unread_count, 0,
                "pinning stick_bottom back to true must clear unread_count"
            );
        }

        agents.shutdown();
    }

    #[test]
    fn note_terminal_scrolled_accumulates_primary_rows_only() {
        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        let _ = wall.drain_effects();

        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::new(PathBuf::from("/nonexistent/agent")),
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        agents.note_terminal_scrolled("t1", 18, false, false, false);
        agents.note_terminal_scrolled("t1", 5, true, false, false); // resize: ignored
        agents.note_terminal_scrolled("t1", 7, false, true, false); // scroll region: ignored
        agents.note_terminal_scrolled("t1", 9, false, false, true); // alt screen: ignored
        agents.note_terminal_scrolled("t1", 12, false, false, false);

        assert_eq!(
            agents.live_meta.get("t1").map(|m| m.scrollback_rows),
            Some(30)
        );
        agents.shutdown();
    }

    #[test]
    fn live_osc_title_overrides_stale_termd_status_title_and_rebinds_open_view() {
        let scratch = Scratch::new("osc-title-rebind");
        let stub = scratch.0.join("agent");
        let view_json = serde_json::json!({
            "at": "2026-11-26T18:30:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents", "sessions"],
                "agents": [],
                "sessions": [{
                    "session_id": "sess-coder-1",
                    "harness": "claude",
                    "path": scratch.0.join("coder.jsonl"),
                    "size": 128,
                    "mtime": "2026-11-26T18:30:00Z",
                    "cwd": scratch.0,
                    "title": "Coder session",
                    "status": "processing",
                    "agent": "coder"
                }]
            }]
        });
        let view_file = scratch.0.join("view.json");
        fs::write(&view_file, view_json.to_string()).unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\ncase \"${{1:-}}\" in\n  manage) cat '{}' ;;\n  events) printf '{{\"kind\":\"connected\"}}\\n'; exec sleep 30 ;;\n  transcript) printf '' ;;\nesac\n",
                view_file.display()
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("user@laptop-2:~"));
        let _ = wall.drain_effects();
        // Simulate a live News::Status push populating wall.termd() with zsh's initial shell title.
        let _ = wall.on_termd_status(
            serde_json::json!({
                "daemon": { "ns": "probe", "pid": 1 },
                "terminals": [{
                    "id": "t1",
                    "cols": 80,
                    "rows": 24,
                    "title": "user@laptop-2:~",
                    "cwd": "/Users/user",
                    "pwd": "/Users/user",
                    "scrollback_rows": 0
                }]
            }),
            1_000,
        );

        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        // With zero Agent Views open, termd status sync must NOT trigger a redraw.
        assert!(!agents.pump(&mut wall, 0.0));
        let _ = wall.on_termd_status(
            serde_json::json!({
                "daemon": { "ns": "probe", "pid": 1 },
                "terminals": [{
                    "id": "t1",
                    "cols": 80,
                    "rows": 24,
                    "title": "user@laptop-2:~",
                    "cwd": "/Users/user",
                    "pwd": "/Users/user",
                    "scrollback_rows": 5
                }]
            }),
            2_000,
        );
        assert!(
            !agents.pump(&mut wall, 0.0),
            "background termd status updates with zero open Agent Views must not trigger redraws"
        );

        // Open Agent View on t1 while title is still shell default -> falls through to /Users/user.
        let _ = agents.run_verb(&mut wall, "wall.agent t1 open");
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !agents.views().sessions().is_empty()
        }));
        assert_eq!(agents.views().resolved_session_of("t1"), None);

        // Now live glyph-vt OSC 0 title updates to `gx-coder` while wall.termd() STILL holds the
        // stale shell title `user@laptop-2:~`: live.title must override and rebind immediately!
        wall.terminal_title("t1", "gx-coder");
        agents.set_live_terminal_meta(
            "t1",
            LiveTerminalMeta {
                title: "gx-coder".to_string(),
                pwd: "/Users/user".to_string(),
                ..LiveTerminalMeta::default()
            },
        );
        assert!(
            agents.pump(&mut wall, 0.0),
            "live OSC title change to gx-coder must rebind and request one redraw"
        );
        assert_eq!(
            agents.views().resolved_session_of("t1"),
            Some("sess-coder-1"),
            "live OSC title gx-coder must override stale termd status title and pair sess-coder-1"
        );

        agents.shutdown();
    }

    /// Read-only live smoke check against the host's real `~/.local/bin/agent` (`agent manage
    /// view` and `agent events`), never spawning, sending to, attaching, or cleaning up any
    /// real agent.
    #[test]
    #[ignore = "live read-only host check against ~/.local/bin/agent; run explicitly with --ignored"]
    fn live_host_sessions_and_fleet_pump_readonly_smoke() {
        let cli = AgentCli::discover();
        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 100, 30).with_title("probe"));
        let _ = wall.drain_effects();

        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli,
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        // Open Agent View on `t1` (starts `agent events` + `manage view --only agents,sessions`).
        let cwd = std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        agents.set_live_terminal_meta(
            "t1",
            LiveTerminalMeta {
                pwd: cwd,
                ..LiveTerminalMeta::default()
            },
        );
        let _ = agents.run_verb(&mut wall, "wall.agent t1 open");

        let ready = wait_until(Duration::from_secs(8), || {
            let _ = agents.pump(&mut wall, 0.0);
            !agents.views().sessions().is_empty() && agents.last_fleet.is_some()
        });
        let _ = agents.pump(&mut wall, 0.0);

        let session_count = agents.views().sessions().len();
        let fleet_count = agents.last_fleet.as_ref().map_or(0, |f| f.agents.len());
        let paired = agents.views().resolved_session_of("t1").map(str::to_owned);
        println!(
            "live readonly pump smoke: ready={ready}, sessions={session_count}, fleet_agents={fleet_count}, t1_paired={paired:?}, unavailable={:?}",
            agents.views().unavailable_reason()
        );
        assert!(
            agents.views().unavailable_reason().is_none(),
            "real host agent CLI should be available: {:?}",
            agents.views().unavailable_reason()
        );
        assert!(
            session_count > 0,
            "expected real host to report >= 1 session"
        );

        agents.shutdown();
    }

    #[test]
    fn fleet_follows_every_host_unless_the_config_says_otherwise() {
        use crate::launch_config::LaunchConfig;
        let filter = |agent_hosts: Option<&str>| {
            let cfg = LaunchConfig {
                agent_hosts: agent_hosts.map(str::to_string),
                ..LaunchConfig::default()
            };
            WallAgentsOptions::from_launch_config(&cfg)
                .expect("options")
                .host_filter
        };
        assert_eq!(
            filter(None),
            HostFilter::All,
            "unset follows every host, as the JS relay did"
        );
        assert_eq!(
            filter(Some("")),
            HostFilter::LocalOnly,
            "an empty value keeps this machine only"
        );
        assert_eq!(
            filter(Some("workstation,far-host")),
            HostFilter::Only(vec!["workstation".to_string(), "far-host".to_string()])
        );
    }

    fn pid_is_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Zero-subprocess idle contract (monolith1-t7 / Phase 4a):
    /// - An idle wall spawns zero child processes.
    /// - Opening the sidebar starts `agent events` + `agent manage view`.
    /// - Closing the sidebar while a slow `agent manage view` read is in flight kills and reaps
    ///   `agent events`, joins the in-flight `manage view` read without triggering follow-ups,
    ///   and leaves ZERO live child processes (`kill -0` fails for every spawned pid).
    #[test]
    fn zero_subprocess_idle_contract_leaves_no_child_processes_after_stop() {
        let scratch = Scratch::new("zero-idle");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events_stream = scratch.0.join("events.jsonl");
        let pids_log = scratch.0.join("pids.log");
        let slow_gate = scratch.0.join("slow-manage");
        let slow_started = scratch.0.join("slow-started");

        fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
        fs::write(&events_stream, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&pids_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     printf 'manage:%s\\n' \"$$\" >> '{pids}'\n\
                     if [ -f '{slow_gate}' ]; then\n\
                       echo \"$$\" > '{slow_started}'\n\
                       sleep 0.25\n\
                     fi\n\
                     cat '{view}'\n\
                     ;;\n\
                   events)\n\
                     printf 'events:%s\\n' \"$$\" >> '{pids}'\n\
                     exec tail -n +1 -f '{events}'\n\
                     ;;\n\
                 esac\n",
                pids = pids_log.display(),
                slow_gate = slow_gate.display(),
                slow_started = slow_started.display(),
                view = view.display(),
                events = events_stream.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("zsh"));
        let _ = wall.drain_effects();

        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(!agents.pump(&mut wall, 0.0));
        thread::sleep(Duration::from_millis(50));
        assert!(agents.is_idle(), "wall must start idle");
        assert!(
            fs::read_to_string(&pids_log).unwrap().is_empty(),
            "idle wall must spawn zero child processes"
        );

        // Open sidebar -> `events` + `manage view` run, and `events` pid is live.
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !bus_rows(&wall).is_empty()
        }));
        let live_events_pid = wait_until(STUB_WAIT, || {
            fs::read_to_string(&pids_log)
                .unwrap_or_default()
                .lines()
                .any(|l| l.starts_with("events:"))
        });
        assert!(live_events_pid, "events child must have recorded its pid");
        let events_pid = fs::read_to_string(&pids_log)
            .unwrap()
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("events:"))
            .unwrap()
            .to_string();
        assert!(
            pid_is_alive(&events_pid),
            "events child {events_pid} must be alive while sidebar is open"
        );

        // Trigger a slow in-flight `manage view --host laptop-2 --only agents` read via a
        // waiting status event (redacted `tool_input` triggers an agents-slice refresh).
        fs::write(&slow_gate, "").unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&events_stream)
                .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "helper",
                    "status": "waiting",
                    "event": "PermissionRequest",
                    "tool": "Bash",
                    "detail": "cargo test",
                    "at": "2026-11-27T10:01:00Z"
                })
            )
            .unwrap();
        }
        assert!(
            wait_until(STUB_WAIT, || slow_started.exists()),
            "slow in-flight manage view must have started before stop_follow"
        );
        let slow_pid = fs::read_to_string(&slow_started)
            .unwrap()
            .trim()
            .to_string();

        // Close sidebar WHILE `slow_pid` is in flight: worker must stop `events`, join `slow_pid`,
        // spawn zero follow-up reads, and report `is_idle()`.
        assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.is_idle()
            }),
            "worker must reach idle after joining in-flight reads"
        );

        let all_logged = fs::read_to_string(&pids_log).unwrap();
        let pids: Vec<(&str, &str)> = all_logged
            .lines()
            .filter_map(|l| l.split_once(':'))
            .collect();
        assert!(
            pids.iter().any(|(k, p)| *k == "manage" && *p == slow_pid),
            "expected slow manage pid {slow_pid} in {pids:?}"
        );
        for (kind, pid) in &pids {
            assert!(
                !pid_is_alive(pid),
                "child process {kind}:{pid} must NOT still be alive after returning to idle"
            );
        }

        // Wait briefly and verify zero follow-up child processes spawn while idle.
        thread::sleep(Duration::from_millis(100));
        let _ = agents.pump(&mut wall, 0.0);
        assert_eq!(
            fs::read_to_string(&pids_log).unwrap(),
            all_logged,
            "returning to idle must spawn zero follow-up child processes"
        );
        agents.shutdown();
    }

    /// Replay parity test (monolith1-t7 / Phase 4a):
    /// Derives `manage view --departed` views and `agent events` JSONL directly from the same
    /// `crates/agent-feed/tests/fixtures/parity_de85497e/export_*.jsonl` stream that produced the
    /// `de85497e` `FleetState` oracle JSONs, and diffs both the projected `AgentsSnapshot` and the
    /// structured drained message list (plus `wall.graph`) against the oracle.
    #[test]
    fn replay_parity_against_de85497e_export_fold_oracle() {
        #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
        struct OracleMsg {
            msg: String,
            origin: String,
            from: String,
            to: String,
            at: String,
            state: String,
            via: String,
            preview: String,
            live: bool,
        }
        #[derive(serde::Deserialize)]
        struct OracleFile {
            snapshot: AgentsSnapshot,
            messages: Vec<OracleMsg>,
        }

        fn export_agent_to_manage_row(a: &serde_json::Value) -> serde_json::Value {
            let mut obj = a.as_object().cloned().expect("agent object");
            obj.remove("host");
            obj.remove("store");
            if let Some(dialect) = obj.remove("dialect") {
                obj.insert("harness".to_string(), dialect);
            }
            serde_json::Value::Object(obj)
        }

        fn derive_views_and_events_from_export_jsonl(
            export_jsonl: &str,
        ) -> (serde_json::Value, serde_json::Value, Vec<serde_json::Value>) {
            let mut lines = export_jsonl.lines().filter(|l| !l.trim().is_empty());
            let snap: serde_json::Value =
                serde_json::from_str(lines.next().expect("snapshot line"))
                    .expect("parse snapshot line");
            assert_eq!(snap["type"], "snapshot");
            let local_host = snap["host"].as_str().unwrap_or("").to_string();

            let mut host_order: Vec<String> = Vec::new();
            let mut host_agents: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
            let mut host_msgs: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
            let ensure_host = |h: &str, order: &mut Vec<String>| {
                if !order.iter().any(|x| x == h) {
                    order.push(h.to_string());
                }
            };
            for a in snap["agents"].as_array().expect("snapshot agents") {
                let h = a["host"].as_str().unwrap_or(&local_host).to_string();
                ensure_host(&h, &mut host_order);
                host_agents
                    .entry(h)
                    .or_default()
                    .push(export_agent_to_manage_row(a));
            }
            for m in snap["messages"].as_array().expect("snapshot messages") {
                let h = m["origin"].as_str().unwrap_or(&local_host).to_string();
                ensure_host(&h, &mut host_order);
                let mut m_obj = m.as_object().cloned().expect("message object");
                m_obj.remove("type");
                host_msgs
                    .entry(h)
                    .or_default()
                    .push(serde_json::Value::Object(m_obj));
            }

            let build_view =
                |at: &str,
                 order: &[String],
                 agents: &HashMap<String, Vec<serde_json::Value>>,
                 msgs: &HashMap<String, Vec<serde_json::Value>>| {
                    let hosts: Vec<serde_json::Value> = order
                        .iter()
                        .map(|h| {
                            serde_json::json!({
                                "host": h,
                                "local": h == &local_host,
                                "reachable": true,
                                "slices": ["agents"],
                                "agents": agents.get(h).cloned().unwrap_or_default(),
                                "messages": msgs.get(h).cloned().unwrap_or_default(),
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "at": at,
                        "host": local_host,
                        "hosts": hosts,
                    })
                };

            let initial_view = build_view(
                "2026-12-04T10:00:00Z",
                &host_order,
                &host_agents,
                &host_msgs,
            );
            let mut after_agents = host_agents;
            let mut events = Vec::new();
            let mut last_at = "2026-12-04T10:00:00Z".to_string();

            for raw in lines {
                let ev: serde_json::Value = serde_json::from_str(raw).expect("parse export line");
                if let Some(at) = ev["at"].as_str() {
                    last_at = at.to_string();
                }
                match ev["type"].as_str().unwrap_or("") {
                    "changed" => {
                        let a = &ev["agent"];
                        let h = a["host"].as_str().unwrap_or(&local_host).to_string();
                        let name = a["name"].as_str().unwrap_or("").to_string();
                        let row = export_agent_to_manage_row(a);
                        let list = after_agents.entry(h.clone()).or_default();
                        if let Some(slot) = list.iter_mut().find(|x| x["name"] == name) {
                            *slot = row;
                        } else {
                            list.push(row);
                        }
                        // Real `agent events` redacts `tool_input`; the wall fetches it via
                        // `Slice::Agents` host read when `status == "waiting"`.
                        events.push(serde_json::json!({
                            "kind": "status",
                            "host": h,
                            "agent": name,
                            "status": a["status"],
                            "event": a["event"],
                            "tool": a["tool"],
                            "detail": a["detail"],
                            "at": ev["at"],
                        }));
                    }
                    "message" => {
                        let mut m_obj = ev.as_object().cloned().expect("message object");
                        m_obj.remove("type");
                        m_obj.insert("kind".to_string(), serde_json::json!("message"));
                        events.push(serde_json::Value::Object(m_obj));
                    }
                    "removed" => {
                        let a = &ev["agent"];
                        let h = a["host"].as_str().unwrap_or(&local_host).to_string();
                        let name = a["name"].as_str().unwrap_or("").to_string();
                        let row = export_agent_to_manage_row(a);
                        let list = after_agents.entry(h.clone()).or_default();
                        if let Some(slot) = list.iter_mut().find(|x| x["name"] == name) {
                            *slot = row;
                        } else {
                            list.push(row);
                        }
                        events.push(serde_json::json!({
                            "kind": "agent",
                            "host": h,
                            "agent": name,
                            "change": "removed",
                            "reason": a["end_reason"].as_str().unwrap_or("closed"),
                            "at": ev["at"],
                        }));
                    }
                    other => panic!("unexpected export fixture line type: {other}"),
                }
            }

            let view_after = build_view(&last_at, &host_order, &after_agents, &host_msgs);
            (initial_view, view_after, events)
        }

        fn run_case(
            label: &str,
            filter: HostFilter,
            export_jsonl: &str,
            oracle_json: &str,
            expect_initial_live: usize,
        ) {
            let oracle: OracleFile = serde_json::from_str(oracle_json).expect("parse oracle JSON");
            let (initial_view, view_after, derived_events) =
                derive_views_and_events_from_export_jsonl(export_jsonl);

            let scratch = Scratch::new(label);
            let stub = scratch.0.join("agent");
            let view_file = scratch.0.join("view.json");
            let events_file = scratch.0.join("events.jsonl");

            fs::write(&view_file, initial_view.to_string()).unwrap();
            fs::write(&events_file, "{\"kind\":\"connected\"}\n").unwrap();
            write_stub(
                &stub,
                &format!(
                    "#!/bin/sh\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                     case \"${{1:-}}\" in\n\
                       manage) cat '{view}' ;;\n\
                       events) exec tail -n +1 -f '{events}' ;;\n\
                     esac\n",
                    view = view_file.display(),
                    events = events_file.display(),
                ),
            );

            let mut wall_new = Wall::in_memory(RulesOptions::default());
            let mut opts = fast_fleet_options(&stub);
            opts.host_filter = filter;
            let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
            assert!(wall_new.run("wall.sidebar open").text.starts_with("OK"));
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall_new, 1_000.0);
                wall_core::bus::bus_hosts(wall_new.bus_snapshot())
                    .iter()
                    .map(|h| h.agents.len())
                    .sum::<usize>()
                    == expect_initial_live
            }));

            fs::write(&view_file, view_after.to_string()).unwrap();
            {
                use std::io::Write as _;
                let mut f = fs::OpenOptions::new()
                    .append(true)
                    .open(&events_file)
                    .unwrap();
                for line in &derived_events {
                    writeln!(f, "{line}").unwrap();
                }
            }

            let expected_msg_count = oracle.messages.len();
            let parity_ready = wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall_new, 2_000.0);
                let worker_ok =
                    wall_core::bus::find_bus_agent(wall_new.bus_snapshot(), "worker@laptop-2")
                        .is_some_and(|w| {
                            w.agent.status.as_deref() == Some("waiting")
                                && w.agent.tool_input.as_deref()
                                    == Some("{\"command\":\"cargo test\"}")
                        });
                let eph_departed = wall_core::bus::find_departed_bus_agent(
                    wall_new.bus_snapshot(),
                    "ephemeral@laptop-2",
                )
                .is_some_and(|e| {
                    e.status.as_deref() == Some("ended")
                        && e.end_reason.as_deref() == Some("cleanup")
                });
                worker_ok && eph_departed && agents.delivered_messages().len() == expected_msg_count
            });
            assert!(parity_ready, "{label}: timed out waiting for parity state");
            agents.shutdown();

            // Normalize only the intentionally different fields (`gen` counts incremental updates;
            // `dirs`/`data_dir` belong to `Slice::Data`, omitted by the wall's `Slice::Agents`
            // subscription and unread by `wall-core`). Every other field must match the real
            // `de85497e` `FleetState` oracle byte-for-byte.
            let mut expected_snap = oracle.snapshot;
            expected_snap.dirs.clear();
            for a in &mut expected_snap.agents {
                a.data_dir.clear();
            }
            let mut actual_snap = wall_new.bus_snapshot().cloned().expect("bus snapshot");
            actual_snap.gen = expected_snap.gen;
            // `offers` is projected from `agent-manager-core::commands::agent_offers` (added in
            // monolith1-t8, absent in the historical `de85497e` export-fold oracle).
            for a in &mut actual_snap.agents {
                a.offers = None;
            }
            assert_eq!(actual_snap.host, expected_snap.host, "{label}: host");
            assert_eq!(actual_snap.agents, expected_snap.agents, "{label}: agents");
            assert_eq!(
                wall_core::bus::bus_hosts(Some(&actual_snap)),
                wall_core::bus::bus_hosts(Some(&expected_snap)),
                "{label}: bus_hosts"
            );
            for dep in [
                "old-departed@laptop-2",
                "remote-old@workstation",
                "ephemeral@laptop-2",
            ] {
                assert_eq!(
                    wall_core::bus::find_departed_bus_agent(Some(&actual_snap), dep),
                    wall_core::bus::find_departed_bus_agent(Some(&expected_snap), dep),
                    "{label}: departed {dep}"
                );
            }

            // Compare the drained message list as structured data, not only via `wall.graph`.
            let actual_msgs: Vec<OracleMsg> = agents
                .delivered_messages()
                .iter()
                .map(|(m, live)| OracleMsg {
                    msg: m.msg.clone(),
                    origin: m.origin.clone(),
                    from: m.from.clone(),
                    to: m.to.clone(),
                    at: m.at.clone(),
                    state: m.state.clone(),
                    via: m.via.clone(),
                    preview: m.preview.clone(),
                    live: *live,
                })
                .collect();
            assert_eq!(
                actual_msgs, oracle.messages,
                "{label}: structured drained message list must match de85497e oracle"
            );

            let mut wall_oracle = Wall::in_memory(RulesOptions::default());
            wall_oracle.set_bus_snapshot(Some(expected_snap), String::new());
            for m in &oracle.messages {
                let arrived = m.live.then_some(2_000.0);
                let _ = wall_oracle.note_message(&m.from, &m.to, &m.preview, Some(&m.at), arrived);
            }
            assert_eq!(
                wall_new.run("wall.graph").text,
                wall_oracle.run("wall.graph").text,
                "{label}: wall.graph edges must match de85497e oracle verbatim"
            );
        }

        // Feed the exact same `export_all_hosts.jsonl` through both unfiltered (`All`) and
        // filtered (`Only(["workstation"])`) modes to prove host filtering drops `ignored-host`
        // identically to `export_filtered_workstation.jsonl`.
        let all_jsonl = include_str!(
            "../../../crates/agent-feed/tests/fixtures/parity_de85497e/export_all_hosts.jsonl"
        );
        run_case(
            "parity-all",
            HostFilter::All,
            all_jsonl,
            include_str!(
                "../../../crates/agent-feed/tests/fixtures/parity_de85497e/expected_all_hosts.json"
            ),
            6,
        );
        run_case(
            "parity-filtered",
            HostFilter::Only(vec!["workstation".to_string()]),
            all_jsonl,
            include_str!(
                "../../../crates/agent-feed/tests/fixtures/parity_de85497e/expected_filtered_workstation.json"
            ),
            5,
        );
    }

    /// Normal bus outage lifecycle on `agent events`: a `waiting` line marks the fleet stale
    /// while keeping the same `events` child alive, and `connected` triggers a fresh read that
    /// clears the stale mark and updates the fleet.
    #[test]
    fn bus_waiting_and_connected_events_mark_and_clear_stale_without_killing_child() {
        let scratch = Scratch::new("waiting-connected");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let pid_file = scratch.0.join("events.pid");

        fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events)\n\
                     echo $$ > '{pid}'\n\
                     exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                view = view.display(),
                pid = pid_file.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
        }));
        assert!(wait_until(STUB_WAIT, || pid_file.exists()));
        let first_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        assert_eq!(wall.bus_stale(), None);

        // Emit `waiting` on the live stream -> wall marks fleet stale while keeping the child.
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(f, "{{\"kind\":\"waiting\"}}").unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_some()
        }));
        assert!(wall.bus_reason().contains("waiting for the agent bus"));
        assert!(
            pid_is_alive(&first_pid),
            "waiting event must keep the events child alive"
        );

        // Bus returns: update view to `idle` and emit `connected` -> stale mark clears and
        // fresh fleet loads on the same `events` child.
        fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(f, "{{\"kind\":\"connected\"}}").unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_none()
                && bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "idle".to_string())]
        }));
        assert_eq!(
            fs::read_to_string(&pid_file).unwrap().trim(),
            first_pid,
            "recovery via connected must not have spawned a second events child"
        );
        agents.shutdown();
    }

    /// Closing the last Agent View drops `Slice::Sessions` while keeping `Slice::Agents` alive:
    /// subsequent session-only bus events must not trigger `manage view --only ...sessions...`.
    #[test]
    fn sessions_slice_drops_when_agent_view_closes() {
        let scratch = Scratch::new("sessions-drop");
        let stub = scratch.0.join("agent");
        let calls_file = scratch.0.join("calls.log");
        let events_file = scratch.0.join("events.jsonl");
        let transcript_file = scratch.0.join("coder.jsonl");
        let view_agents = scratch.0.join("view-agents.json");
        let view_all = scratch.0.join("view-all.json");

        fs::write(&transcript_file, "").unwrap();
        fs::write(&calls_file, "").unwrap();
        fs::write(&events_file, "{\"kind\":\"connected\"}\n").unwrap();
        let agent_row = serde_json::json!({
            "name": "coder",
            "backend": "claude",
            "session": "coder",
            "namespace": "agents",
            "cwd": "/work",
            "created_at": "2026-12-04T09:00:00Z",
            "live": true,
            "attached": true,
            "status": "idle",
            "session_id": "sess-1",
            "transcript": transcript_file,
            "harness": "claude"
        });
        fs::write(
            &view_agents,
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [agent_row]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &view_all,
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents", "sessions"],
                    "agents": [agent_row],
                    "sessions": [{
                        "session_id": "sess-1",
                        "harness": "claude",
                        "path": transcript_file,
                        "size": 0,
                        "mtime": "2026-12-04T10:00:00Z",
                        "cwd": "/work",
                        "status": "idle",
                        "agent": "coder"
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{calls}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     case \" $* \" in\n\
                       *\"sessions\"*) cat '{view_all}' ;;\n\
                       *) cat '{view_agents}' ;;\n\
                     esac\n\
                     ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                   transcript) exit 0 ;;\n\
                 esac\n",
                calls = calls_file.display(),
                view_all = view_all.display(),
                view_agents = view_agents.display(),
                events = events_file.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
        let _ = wall.drain_effects();
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !bus_rows(&wall).is_empty()
        }));

        // Open Agent View -> `sessions` slice is requested and delivered.
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder open")
            .is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            !agents.views().sessions().is_empty()
        }));
        assert!(
            fs::read_to_string(&calls_file)
                .unwrap()
                .contains("sessions"),
            "opening Agent View must request Slice::Sessions"
        );

        // Close Agent View while sidebar remains open -> `Slice::Sessions` is dropped.
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder close")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);
        thread::sleep(Duration::from_millis(60));
        let calls_after_close = fs::read_to_string(&calls_file).unwrap();

        // Emit a standalone session event AND an agent status Stop event (which refreshes wanted
        // slices): the resulting host refresh must ask ONLY for `agents`, never `sessions`!
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&events_file)
                .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "session",
                    "host": "laptop-2",
                    "harness": "claude",
                    "session_id": "sess-untracked-9",
                    "event": "SessionStart",
                    "status": "processing",
                    "at": "2026-12-04T10:01:00Z"
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "coder",
                    "status": "idle",
                    "event": "Stop",
                    "at": "2026-12-04T10:01:05Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let now = fs::read_to_string(&calls_file).unwrap();
            now.len() > calls_after_close.len()
        }));
        thread::sleep(Duration::from_millis(60));
        let final_calls = fs::read_to_string(&calls_file).unwrap();
        let added = &final_calls[calls_after_close.len()..];
        assert!(
            added.contains("--only agents") && !added.contains("sessions"),
            "after Agent View closes, bus events must refresh only `agents`, never `sessions`; added calls:\n{added}"
        );
        agents.shutdown();
    }

    /// A failed full `manage view` read while `agent events` stays up recovers automatically via
    /// bounded backoff — both on initial startup failure and on a later refresh failure — and
    /// stops retrying once healthy.
    #[test]
    fn failed_full_read_recovers_via_bounded_backoff_while_bus_stays_up() {
        let scratch = Scratch::new("retry-read");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let fail_flag = scratch.0.join("fail-view");
        let pid_file = scratch.0.join("events.pid");
        let calls_file = scratch.0.join("manage.calls");

        fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&fail_flag, "").unwrap();
        fs::write(&calls_file, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     printf 'manage\\n' >> '{calls}'\n\
                     if [ -f '{fail}' ]; then echo 'temporary view failure' >&2; exit 1; fi\n\
                     cat '{view}'\n\
                     ;;\n\
                   events)\n\
                     echo $$ > '{pid}'\n\
                     exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                calls = calls_file.display(),
                fail = fail_flag.display(),
                view = view.display(),
                pid = pid_file.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

        // Phase A: first full read fails while `events` stays up.
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_reason().contains("temporary view failure")
        }));
        assert!(wait_until(STUB_WAIT, || pid_file.exists()));
        let events_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
        assert!(pid_is_alive(&events_pid));

        // Clear failure flag: bounded retry recovers automatically on the SAME `events` child.
        fs::remove_file(&fail_flag).unwrap();
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
                && wall.bus_stale().is_none()
        }));
        assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), events_pid);

        // Once healthy, retry timer stops completely (no further `manage` calls while quiet).
        thread::sleep(Duration::from_millis(60));
        let calls_at_healthy = fs::read_to_string(&calls_file).unwrap().lines().count();
        thread::sleep(Duration::from_millis(160));
        let _ = agents.pump(&mut wall, 0.0);
        assert_eq!(
            fs::read_to_string(&calls_file).unwrap().lines().count(),
            calls_at_healthy,
            "healthy feed must not keep polling manage view after recovery"
        );

        // Phase B: later full read (triggered by Waiting -> Connected) fails, leaving stale
        // banner, then recovers automatically when `fail_flag` clears.
        fs::write(&fail_flag, "").unwrap();
        fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(f, "{{\"kind\":\"waiting\"}}").unwrap();
            writeln!(f, "{{\"kind\":\"connected\"}}").unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_some() && wall.bus_reason().contains("temporary view failure")
        }));
        fs::remove_file(&fail_flag).unwrap();
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_stale().is_none()
                && bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "idle".to_string())]
        }));
        assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), events_pid);
        agents.shutdown();
    }

    /// Duplicate / no-op bus lines must not wake the window callback; only genuine fleet,
    /// message, session, or health changes may wake it.
    #[test]
    fn wakes_only_on_change_not_noop_bus_lines() {
        let scratch = Scratch::new("wake-noop");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");

        fs::write(
            &view,
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "helper",
                        "backend": "claude",
                        "session": "helper",
                        "namespace": "agents",
                        "created_at": "2026-12-04T09:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "processing",
                        "event": "PreToolUse",
                        "tool": "Read",
                        "detail": "a.rs",
                        "status_at": "2026-12-04T10:00:00Z",
                        "since": "2026-12-04T10:00:00Z",
                        "session_id": "sess-1",
                        "harness": "claude"
                    }],
                    "messages": [{
                        "id": 1,
                        "msg": "laptop-2:1",
                        "origin": "laptop-2",
                        "from": "lead@laptop-2",
                        "to": "helper@laptop-2",
                        "at": "2026-12-04T09:50:00Z",
                        "state": "delivered",
                        "via": "local",
                        "preview": "hi"
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                view = view.display(),
                events = events.display(),
            ),
        );

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(
            fast_fleet_options(&stub),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
        }));
        // Let startup settle (initial read + `Connected`'s `full_again` follow-up).
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        thread::sleep(Duration::from_millis(80));
        let _ = agents.pump(&mut wall, 0.0);
        let wakes_before = wakes.load(Ordering::SeqCst);

        // Send 5 identical status lines and a duplicate delivered message: zero wakes!
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            for _ in 0..5 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "kind": "status",
                        "host": "laptop-2",
                        "agent": "helper",
                        "status": "processing",
                        "event": "PreToolUse",
                        "tool": "Read",
                        "detail": "a.rs",
                        "at": "2026-12-04T10:00:00Z"
                    })
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "message",
                    "id": 1,
                    "msg": "laptop-2:1",
                    "origin": "laptop-2",
                    "from": "lead@laptop-2",
                    "to": "helper@laptop-2",
                    "at": "2026-12-04T09:50:00Z",
                    "state": "delivered",
                    "via": "local",
                    "preview": "hi"
                })
            )
            .unwrap();
        }
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            wakes_before,
            "identical status lines and duplicate messages must not wake the window"
        );

        // A real change (`tool: Read -> Edit`) wakes the window immediately.
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "helper",
                    "status": "processing",
                    "event": "PreToolUse",
                    "tool": "Edit",
                    "detail": "b.rs",
                    "at": "2026-12-04T10:00:05Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wakes.load(Ordering::SeqCst) > wakes_before
        }));
        agents.shutdown();
    }

    /// Model enriched from `Slice::Sessions` while an Agent View is open must not flip back to
    /// `None` when the Agent View closes (unloading `Slice::Sessions`).
    #[test]
    fn model_does_not_flip_when_agent_view_opens_and_closes() {
        let scratch = Scratch::new("model-stable");
        let stub = scratch.0.join("agent");
        let events = scratch.0.join("events.jsonl");
        let transcript = scratch.0.join("coder.jsonl");
        let view_agents = scratch.0.join("view-agents.json");
        let view_all = scratch.0.join("view-all.json");

        fs::write(&transcript, "").unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        let agent_no_model = serde_json::json!({
            "name": "coder",
            "backend": "claude",
            "session": "coder",
            "namespace": "agents",
            "cwd": "/work",
            "created_at": "2026-12-04T09:00:00Z",
            "live": true,
            "attached": true,
            "status": "processing",
            "session_id": "sess-coder",
            "transcript": transcript,
            "harness": "claude"
        });
        fs::write(
            &view_agents,
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [agent_no_model]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &view_all,
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents", "sessions"],
                    "agents": [agent_no_model],
                    "sessions": [{
                        "session_id": "sess-coder",
                        "harness": "claude",
                        "path": transcript,
                        "model": "claude-opus-5-5",
                        "agent": "coder",
                        "status": "processing"
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     case \" $* \" in\n\
                       *\"sessions\"*) cat '{view_all}' ;;\n\
                       *) cat '{view_agents}' ;;\n\
                     esac ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                   transcript) exit 0 ;;\n\
                 esac\n",
                view_all = view_all.display(),
                view_agents = view_agents.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
        let _ = wall.drain_effects();
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder open")
            .is_err());

        // While Agent View is open, `coder` learns `claude-opus-5-5` from `Slice::Sessions`.
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
                .is_some_and(|a| a.agent.model.as_deref() == Some("claude-opus-5-5"))
        }));

        // Close Agent View (unloads `Slice::Sessions`) and trigger an agents-only status change:
        // `coder`'s model must stay `Some("claude-opus-5-5")`!
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder close")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);
        let mut agent_after = agent_no_model;
        agent_after["status"] = serde_json::json!("processing");
        agent_after["event"] = serde_json::json!("PreToolUse");
        agent_after["tool"] = serde_json::json!("Edit");
        agent_after["detail"] = serde_json::json!("agents.rs");
        agent_after["status_at"] = serde_json::json!("2026-12-04T10:01:00Z");
        fs::write(
            &view_agents,
            serde_json::json!({
                "at": "2026-12-04T10:01:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [agent_after],
                }]
            })
            .to_string(),
        )
        .unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "coder",
                    "status": "processing",
                    "event": "PreToolUse",
                    "tool": "Edit",
                    "detail": "agents.rs",
                    "at": "2026-12-04T10:01:00Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
                .is_some_and(|a| a.agent.tool.as_deref() == Some("Edit"))
        }));
        assert_eq!(
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
                .and_then(|a| a.agent.model),
            Some("claude-opus-5-5".to_string()),
            "closing Agent View must not flip cached agent model back to None"
        );
        agents.shutdown();
    }

    /// Transitioning directly from `waiting` (tool A) to `waiting` (tool B) must clear tool A's
    /// stale `tool_input` immediately until the fresh `Slice::Agents` host read supplies tool B's.
    #[test]
    fn waiting_to_waiting_clears_stale_tool_input_until_refresh() {
        let scratch = Scratch::new("wait-wait");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let gate = scratch.0.join("hold-refresh");
        let manage_log = scratch.0.join("manage.log");
        fs::write(&manage_log, "").unwrap();

        let make_view = |tool: &str, input: &str| {
            serde_json::json!({
                "at": "2026-12-04T10:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "worker",
                        "backend": "claude",
                        "session": "worker",
                        "namespace": "agents",
                        "created_at": "2026-12-04T09:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "waiting",
                        "event": "PermissionRequest",
                        "tool": tool,
                        "tool_input": input,
                        "status_at": "2026-12-04T10:00:00Z",
                        "since": "2026-12-04T10:00:00Z",
                        "session_id": "sess-w"
                    }]
                }]
            })
            .to_string()
        };
        fs::write(&view, make_view("Bash", "{\"cmd\":\"old\"}")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     while [ -f '{gate}' ]; do sleep 0.02; done\n\
                     echo 1 >> '{mlog}'\n\
                     cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                gate = gate.display(),
                mlog = manage_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        // Wait for both startup full reads (initial + `Connected` `full_again`) to complete so
        // `gate` cleanly holds only the upcoming `waiting -> waiting` host read.
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let reads_done = fs::read_to_string(&manage_log)
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
                && agents.feed_state.lock().unwrap().in_flight_reads == 0;
            reads_done
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                    .is_some_and(|a| a.agent.tool_input.as_deref() == Some("{\"cmd\":\"old\"}"))
        }));

        // Hold the next host read, then emit a second `waiting` status for `Write`:
        // `tool_input` must clear to `None` immediately (never displaying `"old"` for `Write`).
        fs::write(&gate, "").unwrap();
        fs::write(&view, make_view("Write", "{\"path\":\"new.rs\"}")).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "worker",
                    "status": "waiting",
                    "event": "PermissionRequest",
                    "tool": "Write",
                    "detail": "Write: new.rs",
                    "at": "2026-12-04T10:01:00Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2").is_some_and(
                |a| a.agent.tool.as_deref() == Some("Write") && a.agent.tool_input.is_none(),
            )
        }));

        // Release the host read -> fresh `tool_input` populates.
        fs::remove_file(&gate).unwrap();
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                .is_some_and(|a| a.agent.tool_input.as_deref() == Some("{\"path\":\"new.rs\"}"))
        }));
        agents.shutdown();
    }

    /// A hung `agent manage view` child is killed and reaped when `view_read_timeout` expires
    /// (and immediately on `shutdown`), so neither idle transitions nor window `Drop` can hang.
    #[test]
    fn hung_manage_view_is_killed_on_timeout_and_stop() {
        let scratch = Scratch::new("hung-view");
        let stub = scratch.0.join("agent");
        let pids_log = scratch.0.join("pids.log");
        fs::write(&pids_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     printf 'manage:%s\\n' \"$$\" >> '{pids}'\n\
                     exec sleep 600 ;;\n\
                   events)\n\
                     printf 'events:%s\\n' \"$$\" >> '{pids}'\n\
                     printf '{{\"kind\":\"connected\"}}\\n'\n\
                     exec sleep 600 ;;\n\
                 esac\n",
                pids = pids_log.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.view_read_timeout = Duration::from_millis(120);
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

        // First hung `manage view` hits `view_read_timeout` -> killed, reaped, and reported.
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_reason().contains("timed out")
        }));
        let first_manage_pid = fs::read_to_string(&pids_log)
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("manage:"))
            .unwrap()
            .to_string();
        assert!(
            !pid_is_alive(&first_manage_pid),
            "timed-out manage view pid {first_manage_pid} must be killed and reaped"
        );

        // Wait for a retry manage view to start, then call `shutdown()` immediately: it must
        // kill the hung child and return well under 1s.
        let _ = wait_until(Duration::from_secs(2), || {
            fs::read_to_string(&pids_log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.starts_with("manage:"))
                .count()
                >= 2
        });
        let t0 = Instant::now();
        agents.shutdown();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "shutdown must not block on a hung manage view: {:?}",
            t0.elapsed()
        );
        for line in fs::read_to_string(&pids_log).unwrap().lines() {
            if let Some((kind, pid)) = line.split_once(':') {
                assert!(
                    !pid_is_alive(pid),
                    "child {kind}:{pid} must be dead after shutdown"
                );
            }
        }
    }

    /// Verify `--departed` and `--hosts` CLI flags passed to `agent manage view` and
    /// `agent events` (rmuxai monolith1-t27):
    /// - Full reads always pass `--departed`; routine `waiting` per-host reads omit `--departed`;
    ///   `agent removed` per-host reads pass `--departed`.
    /// - `HostFilter::All` uses `--all-hosts` / no `--hosts`; `HostFilter::Only(["workstation"])`
    ///   probes `--local --departed` first and then passes `--hosts laptop-2,workstation` to both
    ///   `manage view` and `events`; `HostFilter::LocalOnly` uses `--local --departed` and
    ///   `events --hosts laptop-2` (never `--all-hosts`).
    #[test]
    fn departed_and_hosts_flags_passed_to_manage_view_and_events() {
        let multi_host_view = serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [
                {
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [
                        {
                            "name": "worker",
                            "backend": "claude",
                            "session": "agent-worker",
                            "namespace": "agents",
                            "created_at": "2026-12-04T09:00:00Z",
                            "live": true,
                            "attached": true,
                            "status": "idle"
                        },
                        {
                            "name": "old-gone",
                            "backend": "claude",
                            "session": "agent-old",
                            "namespace": "agents",
                            "created_at": "2026-12-04T08:00:00Z",
                            "live": false,
                            "attached": false,
                            "status": "ended",
                            "end_reason": "quit"
                        }
                    ]
                },
                {
                    "host": "workstation",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [
                        {
                            "name": "remote",
                            "backend": "claude",
                            "session": "agent-remote",
                            "created_at": "2026-12-04T09:05:00Z",
                            "live": true,
                            "status": "idle"
                        }
                    ]
                }
            ]
        });

        // 1. `HostFilter::All`: verify `--departed` on full read & `removed` host read,
        //    omitted on routine `waiting` host read, and `--all-hosts` on `events`.
        {
            let scratch = Scratch::new("t27-flags-all");
            let stub = scratch.0.join("agent");
            let view = scratch.0.join("view.json");
            let events = scratch.0.join("events.jsonl");
            let argv_log = scratch.0.join("argv.log");

            fs::write(&view, multi_host_view.to_string()).unwrap();
            fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
            fs::write(&argv_log, "").unwrap();
            write_stub(
                &stub,
                &format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$*\" >> '{log}'\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                     case \"${{1:-}}\" in\n\
                       manage) cat '{view}' ;;\n\
                       events) exec tail -n +1 -f '{events}' ;;\n\
                     esac\n",
                    log = argv_log.display(),
                    view = view.display(),
                    events = events.display(),
                ),
            );

            let mut wall = Wall::in_memory(RulesOptions::default());
            let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
            assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_departed_bus_agent(wall.bus_snapshot(), "old-gone@laptop-2")
                    .is_some()
            }));

            // Trigger a routine `waiting` host read (should NOT pass `--departed`), then an
            // `agent removed` host read (SHOULD pass `--departed`).
            {
                use std::io::Write as _;
                let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "kind": "status",
                        "host": "laptop-2",
                        "agent": "worker",
                        "status": "waiting",
                        "event": "PermissionRequest",
                        "tool": "Bash",
                        "detail": "Bash: ls",
                        "at": "2026-12-04T10:01:00Z"
                    })
                )
                .unwrap();
            }
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                fs::read_to_string(&argv_log)
                    .unwrap_or_default()
                    .lines()
                    .any(|l| l.contains("--host laptop-2") && !l.contains("--departed"))
            }));

            {
                use std::io::Write as _;
                let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "kind": "agent",
                        "host": "laptop-2",
                        "agent": "worker",
                        "change": "removed",
                        "reason": "cleanup",
                        "at": "2026-12-04T10:02:00Z"
                    })
                )
                .unwrap();
            }
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                fs::read_to_string(&argv_log)
                    .unwrap_or_default()
                    .lines()
                    .any(|l| l.contains("--host laptop-2") && l.contains("--departed"))
            }));
            agents.shutdown();

            let log = fs::read_to_string(&argv_log).unwrap();
            assert!(
                log.lines().any(|l| l.contains("manage view")
                    && l.contains("--departed")
                    && !l.contains("--hosts")),
                "expected full manage view with --departed and no --hosts, got:\n{log}"
            );
            assert!(
                log.lines()
                    .any(|l| l.contains("events") && l.contains("--all-hosts")),
                "expected events --all-hosts, got:\n{log}"
            );
        }

        // 2. `HostFilter::Only(["workstation"])`: probes `--local --departed`, then passes
        //    `--hosts laptop-2,workstation` to both `manage view` and `events`, never `--all-hosts`.
        {
            let scratch = Scratch::new("t27-flags-only");
            let stub = scratch.0.join("agent");
            let view = scratch.0.join("view.json");
            let events = scratch.0.join("events.jsonl");
            let argv_log = scratch.0.join("argv.log");

            fs::write(&view, multi_host_view.to_string()).unwrap();
            fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
            fs::write(&argv_log, "").unwrap();
            write_stub(
                &stub,
                &format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$*\" >> '{log}'\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                     case \"${{1:-}}\" in\n\
                       manage) cat '{view}' ;;\n\
                       events) exec tail -n +1 -f '{events}' ;;\n\
                     esac\n",
                    log = argv_log.display(),
                    view = view.display(),
                    events = events.display(),
                ),
            );

            let mut wall = Wall::in_memory(RulesOptions::default());
            let mut opts = fast_fleet_options(&stub);
            opts.host_filter = HostFilter::Only(vec!["workstation".to_string()]);
            let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
            assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "remote@workstation").is_some()
                    && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                        .is_some()
            }));
            agents.shutdown();

            let log = fs::read_to_string(&argv_log).unwrap();
            assert!(
                !log.contains("--all-hosts"),
                "HostFilter::Only must never run events --all-hosts, got:\n{log}"
            );
            assert!(
                log.lines().any(|l| l.contains("manage view")
                    && l.contains("--local")
                    && l.contains("--departed")),
                "expected local discovery probe with --local --departed, got:\n{log}"
            );
            assert!(
                log.lines().any(|l| l.contains("manage view")
                    && l.contains("--departed")
                    && l.contains("--hosts laptop-2,workstation")),
                "expected manage view --departed --hosts laptop-2,workstation, got:\n{log}"
            );
            assert!(
                log.lines()
                    .any(|l| l.contains("events") && l.contains("--hosts laptop-2,workstation")),
                "expected events --hosts laptop-2,workstation, got:\n{log}"
            );
        }

        // 3. `HostFilter::LocalOnly`: uses `--local --departed` and `events --hosts laptop-2`,
        //    never `--all-hosts`.
        {
            let scratch = Scratch::new("t27-flags-local");
            let stub = scratch.0.join("agent");
            let view = scratch.0.join("view.json");
            let events = scratch.0.join("events.jsonl");
            let argv_log = scratch.0.join("argv.log");

            fs::write(&view, multi_host_view.to_string()).unwrap();
            fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
            fs::write(&argv_log, "").unwrap();
            write_stub(
                &stub,
                &format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$*\" >> '{log}'\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                     case \"${{1:-}}\" in\n\
                       manage) cat '{view}' ;;\n\
                       events) exec tail -n +1 -f '{events}' ;;\n\
                     esac\n",
                    log = argv_log.display(),
                    view = view.display(),
                    events = events.display(),
                ),
            );

            let mut wall = Wall::in_memory(RulesOptions::default());
            let mut opts = fast_fleet_options(&stub);
            opts.host_filter = HostFilter::LocalOnly;
            let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
            assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2").is_some()
                    && fs::read_to_string(&argv_log)
                        .unwrap_or_default()
                        .lines()
                        .any(|l| l.contains("events") && l.contains("--hosts laptop-2"))
            }));
            assert!(
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "remote@workstation").is_none(),
                "HostFilter::LocalOnly must exclude remote hosts"
            );
            agents.shutdown();

            let log = fs::read_to_string(&argv_log).unwrap();
            assert!(
                !log.contains("--all-hosts"),
                "HostFilter::LocalOnly must never run events --all-hosts, got:\n{log}"
            );
            assert!(
                log.lines().any(|l| l.contains("manage view")
                    && l.contains("--local")
                    && l.contains("--departed")),
                "expected manage view --local --departed, got:\n{log}"
            );
        }
    }

    /// Runtime `WallAgents::set_host_filter` calls `Model::set_hosts`, pruning dropped hosts from
    /// the wall's bus snapshot, restarting `agent events` with the new `--hosts`, and refreshing
    /// `manage view` with the new `--hosts`.
    #[test]
    fn set_host_filter_prunes_hosts_and_restarts_follow() {
        let scratch = Scratch::new("set-host-filter");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        let full_view = serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [
                {
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "local-a",
                        "backend": "claude",
                        "session": "agent-local-a",
                        "namespace": "agents",
                        "created_at": "2026-12-04T09:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    }]
                },
                {
                    "host": "workstation",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "ws-a",
                        "backend": "claude",
                        "session": "agent-ws-a",
                        "created_at": "2026-12-04T09:01:00Z",
                        "live": true,
                        "status": "idle"
                    }]
                },
                {
                    "host": "far-host",
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "far-a",
                        "backend": "claude",
                        "session": "agent-far-a",
                        "created_at": "2026-12-04T09:02:00Z",
                        "live": true,
                        "status": "idle"
                    }]
                }
            ]
        });

        fs::write(&view, full_view.to_string()).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2").is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_some()
        }));

        // Restrict to workstation (+ local): `far-host` pruned, events & view switch to `--hosts laptop-2,workstation`.
        agents.set_host_filter(HostFilter::Only(vec!["workstation".to_string()]));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let snap_ok = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2")
                .is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation")
                    .is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_none();
            let log = fs::read_to_string(&argv_log).unwrap_or_default();
            snap_ok
                && log
                    .lines()
                    .any(|l| l.contains("events") && l.contains("--hosts laptop-2,workstation"))
                && log.lines().any(|l| {
                    l.contains("manage view") && l.contains("--hosts laptop-2,workstation")
                })
        }));

        // Restrict to local only: `workstation` pruned, events switches to `--hosts laptop-2`.
        agents.set_host_filter(HostFilter::LocalOnly);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let snap_ok = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2")
                .is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation")
                    .is_none();
            let log = fs::read_to_string(&argv_log).unwrap_or_default();
            snap_ok
                && log
                    .lines()
                    .any(|l| l.contains("events") && l.contains("--hosts laptop-2 "))
        }));

        // Widen back to all hosts: `far-host` and `workstation` return.
        agents.set_host_filter(HostFilter::All);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_some()
        }));
        agents.shutdown();
    }

    /// A stub `agent manage view` that exits 0 while leaving a background child holding stdout
    /// open must hit `view_read_timeout`, kill the child's process group (including the leaked
    /// descendant), clear `model.reads.full`, and recover on the next healthy retry.
    #[test]
    fn stub_exiting_with_leaked_child_holding_stdout_does_not_hang_or_freeze_feed() {
        let scratch = Scratch::new("leaked-stdout-child");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let leak_flag = scratch.0.join("leak-once");
        let leaked_pid_file = scratch.0.join("leaked.pid");

        fs::write(&view, fleet_view_json("recovered", "idle")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&leak_flag, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     if [ -f '{leak}' ]; then\n\
                       rm -f '{leak}'\n\
                       sleep 600 &\n\
                       echo $! > '{lpid}'\n\
                       printf '{{\"partial\":true}}'\n\
                       exit 0\n\
                     fi\n\
                     cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                leak = leak_flag.display(),
                lpid = leaked_pid_file.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.view_read_timeout = Duration::from_millis(150);
        opts.initial_backoff = Duration::from_millis(40);
        opts.max_backoff = Duration::from_millis(100);
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

        // After the leaked-stdout read times out, the retry must succeed and populate `recovered`.
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "recovered@laptop-2").is_some()
                    && wall.bus_stale().is_none()
            }),
            "feed must time out the leaked-stdout read, clear its marker, and recover"
        );
        let leaked_pid = fs::read_to_string(&leaked_pid_file)
            .expect("leaked child pid recorded")
            .trim()
            .to_string();
        assert!(
            !leaked_pid.is_empty() && !pid_is_alive(&leaked_pid),
            "leaked descendant pid {leaked_pid} holding stdout must be killed with process group"
        );
        agents.shutdown();
    }

    /// When `BusLine::Agent { change: "removed", reason }` arrives while the follow-up
    /// `HostRead { departed: true }` is still in flight, the wall immediately backfills
    /// `status = "ended"` and `end_reason = reason` on the in-place flipped row before the
    /// departed host read returns.
    #[test]
    fn removed_event_backfills_status_and_reason_before_departed_host_read_returns() {
        let scratch = Scratch::new("removed-backfill");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let gate = scratch.0.join("hold-manage");
        let manage_log = scratch.0.join("manage.log");
        fs::write(&manage_log, "").unwrap();

        fs::write(&view, fleet_view_json("ephemeral", "processing")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     while [ -f '{gate}' ]; do sleep 0.02; done\n\
                     echo 1 >> '{mlog}'\n\
                     cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                gate = gate.display(),
                mlog = manage_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let reads_done = fs::read_to_string(&manage_log)
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
                && agents.feed_state.lock().unwrap().in_flight_reads == 0;
            reads_done
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ephemeral@laptop-2")
                    .is_some()
        }));

        // Hold `manage view` so `HostRead { departed: true }` cannot return yet, then send
        // `agent removed` with `reason: "cleanup"`.
        fs::write(&gate, "").unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "agent",
                    "host": "laptop-2",
                    "agent": "ephemeral",
                    "change": "removed",
                    "reason": "cleanup",
                    "at": "2026-12-04T10:01:10Z"
                })
            )
            .unwrap();
        }
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ephemeral@laptop-2").is_none()
                    && wall_core::bus::find_departed_bus_agent(
                        wall.bus_snapshot(),
                        "ephemeral@laptop-2",
                    )
                    .is_some_and(|e| {
                        e.status.as_deref() == Some("ended")
                            && e.end_reason.as_deref() == Some("cleanup")
                    })
            }),
            "in-place removed backfill must populate ended/cleanup before HostRead returns"
        );
        let _ = fs::remove_file(&gate);
        agents.shutdown();
    }

    /// A new live agent reusing the name of a departed agent must NOT inherit the departed
    /// agent's cached model from `last_known_model`.
    #[test]
    fn reused_departed_agent_name_does_not_inherit_old_model() {
        let scratch = Scratch::new("reused-name-model");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");

        let v1 = serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "worker",
                    "backend": "claude",
                    "model": "claude-opus-5-5",
                    "session": "agent-worker-1",
                    "namespace": "agents",
                    "created_at": "2026-12-04T09:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle"
                }]
            }]
        });
        let v2 = serde_json::json!({
            "at": "2026-12-04T10:05:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "worker",
                    "backend": "claude",
                    "session": "agent-worker-2",
                    "namespace": "agents",
                    "created_at": "2026-12-04T10:04:00Z",
                    "live": true,
                    "attached": true,
                    "status": "processing"
                }]
            }]
        });

        fs::write(&view, v1.to_string()).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                .is_some_and(|a| a.agent.model.as_deref() == Some("claude-opus-5-5"))
        }));

        // Depart the first `worker`, then spawn a new `worker` with a newer `created_at` and no model.
        fs::write(&view, v2.to_string()).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "agent",
                    "host": "laptop-2",
                    "agent": "worker",
                    "change": "removed",
                    "reason": "cleanup",
                    "at": "2026-12-04T10:03:00Z"
                })
            )
            .unwrap();
        }
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                    .is_some_and(|a| a.agent.session == "agent-worker-2" && a.agent.model.is_none())
            }),
            "new worker reusing a departed name must not inherit the old model"
        );
        agents.shutdown();
    }

    /// Switching `set_host_filter(HostFilter::All)` while a non-`All` local-host probe is failing
    /// or in flight must cleanly restart following (`events --all-hosts` + full read) instead of
    /// stalling with `model.follow == false`.
    #[test]
    fn switching_to_all_mid_local_probe_restarts_feed_without_stalling() {
        let scratch = Scratch::new("switch-all-mid-probe");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let fail_local = scratch.0.join("fail-local");

        fs::write(&view, fleet_view_json("alive", "idle")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&fail_local, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 raw=\"$*\"\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     case \"$raw\" in\n\
                       *--local*) if [ -f '{fail}' ]; then echo 'local probe failed' >&2; exit 1; fi ;;\n\
                     esac\n\
                     cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                fail = fail_local.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.host_filter = HostFilter::Only(vec!["workstation".to_string()]);
        opts.initial_backoff = Duration::from_millis(50);
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.bus_reason().contains("local probe failed")
        }));

        // Switch to `HostFilter::All` while the local probe is failing: feed must start following
        // and load `alive@laptop-2` without stalling.
        agents.set_host_filter(HostFilter::All);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "alive@laptop-2").is_some()
                    && wall.bus_stale().is_none()
            }),
            "switching to HostFilter::All after/during a failed probe must start following"
        );
        agents.shutdown();
    }

    /// Direct projection test from `agent_manage::TaskRow` / `DecisionRow` fixtures onto
    /// `wall_core::fleet::FleetWork` (`open_tasks`, `open_tasks_by_owner`, `open_decisions`,
    /// explicit `owner` vs `claim_agent@claim_host` fallback, and `known`/`stale` flags).
    #[test]
    fn fleet_work_projection_maps_task_and_decision_rows_and_owner_fallback() {
        let view = View {
            at: "2026-12-05T09:00:00Z".to_string(),
            host: "IL-Air-M2".to_string(),
            tasks_host: "monolith1".to_string(),
            tasks: vec![
                TaskRow {
                    id: "monolith1-t31".to_string(),
                    title: "Shared fleet base".to_string(),
                    state: "in_progress".to_string(),
                    priority: 2,
                    owner: "m2-lead@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    updated_at: "2026-12-05T08:50:00Z".to_string(),
                    ..TaskRow::default()
                },
                TaskRow {
                    id: "monolith1-t9".to_string(),
                    title: "GPU team chips".to_string(),
                    state: "review".to_string(),
                    priority: 1,
                    owner: String::new(),
                    claim_agent: "wall-ui".to_string(),
                    claim_host: "IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: "needs t31".to_string(),
                    blocked_by_decision: true,
                    updated_at: "2026-12-05T08:55:00Z".to_string(),
                    ..TaskRow::default()
                },
                TaskRow {
                    id: "monolith1-t7".to_string(),
                    title: "Feed swap".to_string(),
                    state: "landed".to_string(),
                    priority: 2,
                    owner: "m2-lead@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    ..TaskRow::default()
                },
                TaskRow {
                    id: "monolith1-t99".to_string(),
                    title: "Unclaimed open task".to_string(),
                    state: "open".to_string(),
                    priority: 3,
                    claim_agent: "orphan-without-host".to_string(),
                    claim_host: String::new(),
                    ..TaskRow::default()
                },
            ],
            decisions: vec![
                DecisionRow {
                    id: "monolith1-d17".to_string(),
                    item_id: "monolith1-t8".to_string(),
                    kind: "design".to_string(),
                    blocking: true,
                    question: "Topbar badge stale rule?".to_string(),
                    status: "open".to_string(),
                    ..DecisionRow::default()
                },
                DecisionRow {
                    id: "monolith1-d10".to_string(),
                    item_id: String::new(),
                    kind: "install".to_string(),
                    blocking: false,
                    question: "Install now?".to_string(),
                    status: "answered".to_string(),
                    ..DecisionRow::default()
                },
            ],
            ..View::default()
        };

        let work = view_to_fleet_work(&view, true, false);
        assert_eq!(work.tasks_host, "monolith1");
        assert!(work.known);
        assert!(!work.stale);
        assert_eq!(work.tasks.len(), 4);
        assert_eq!(work.tasks[1].owner, "wall-ui@IL-Air-M2");
        assert!(work.tasks[1].blocked_by_decision);
        assert_eq!(work.tasks[1].blocked_reason, "needs t31");
        assert_eq!(
            work.tasks[3].owner, "",
            "claim_agent without claim_host must yield \"\", never a bare name"
        );

        let open_ids: Vec<&str> = work
            .open_tasks()
            .into_iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(
            open_ids,
            vec!["monolith1-t31", "monolith1-t9", "monolith1-t99"]
        );

        let by_owner = work.open_tasks_by_owner();
        assert_eq!(by_owner.len(), 2);
        assert_eq!(
            by_owner["m2-lead@IL-Air-M2"]
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["monolith1-t31"]
        );
        assert_eq!(
            by_owner["wall-ui@IL-Air-M2"]
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["monolith1-t9"]
        );

        let open_dec = work.open_decisions();
        assert_eq!(open_dec.len(), 1);
        assert_eq!(open_dec[0].id, "monolith1-d17");
        assert_eq!(open_dec[0].item_id, "monolith1-t8");
        assert!(open_dec[0].blocking);
    }

    /// `tasks` and `decisions` slices are requested ONLY while the agent feed runs AND something
    /// shows work (docked Tasks/Decisions tab, topbar badge, or team chip), and zero child
    /// processes run while idle (preserving the last known work counts with `stale = true` per
    /// `monolith1-d17` option A).
    #[test]
    fn work_slices_wanted_only_when_feed_runs_and_something_shows_work_and_idle_spawns_zero() {
        let scratch = Scratch::new("work-slice-demand");
        let stub = scratch.0.join("agent");
        let view_agents = scratch.0.join("view-agents.json");
        let view_work = scratch.0.join("view-work.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
        fs::write(
            &view_work,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "laptop-2",
                "tasks_host": "monolith1",
                "hosts": [{
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "coder",
                        "backend": "claude",
                        "session": "coder",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    }]
                }],
                "tasks": [{
                    "id": "monolith1-t31",
                    "title": "Shared fleet work base",
                    "state": "in_progress",
                    "priority": 2,
                    "owner": "coder@laptop-2",
                    "source": "glyph3d-rs",
                    "updated_at": "2026-12-05T08:50:00Z"
                }],
                "decisions": [{
                    "id": "monolith1-d17",
                    "item_id": "monolith1-t8",
                    "kind": "design",
                    "blocking": true,
                    "question": "Topbar badge stale rule?",
                    "status": "open"
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 raw=\"$*\"\n\
                 printf '%s\\n' \"$raw\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     case \"$raw\" in\n\
                       *tasks*|*decisions*) cat '{vw}' ;;\n\
                       *) cat '{va}' ;;\n\
                     esac ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                vw = view_work.display(),
                va = view_agents.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Idle wall with topbar badge shown: ZERO child processes may spawn!
        agents.set_topbar_badge_shown(true);
        let _ = agents.pump(&mut wall, 0.0);
        thread::sleep(Duration::from_millis(80));
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            agents.is_idle(),
            "topbar badge alone must not wake an idle feed"
        );
        assert!(
            fs::read_to_string(&argv_log).unwrap().trim().is_empty(),
            "zero agent subprocesses may run while idle"
        );

        // 2. Open sidebar with badge off and fleet panel closed: feed runs `--only agents` ONLY,
        //    never asking for `tasks` or `decisions`, and `work.known == false`.
        agents.set_topbar_badge_shown(false);
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2").is_some()
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        let log_agents_only = fs::read_to_string(&argv_log).unwrap();
        assert!(
            !log_agents_only.contains("tasks") && !log_agents_only.contains("decisions"),
            "tasks/decisions slices must not be requested when nothing shows work:\n{log_agents_only}"
        );
        assert!(
            !wall.fleet_work().expect("snapshot").known,
            "work.known must be false before tasks/decisions slice is read"
        );

        // 3. Open docked Tasks tab (`wall.fleet.open tasks monolith1-t31`): `tasks` and
        //    `decisions` slices are requested and projected onto `wall.fleet_work()`.
        assert!(!wall.run("wall.fleet.open tasks monolith1-t31").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.known && !w.stale && w.open_tasks().len() == 1 && w.open_decisions().len() == 1
            })
        }));
        let log_with_work = fs::read_to_string(&argv_log).unwrap();
        assert!(
            log_with_work.lines().any(|l| l.contains("manage view")
                && l.contains("tasks")
                && l.contains("decisions")),
            "expected manage view requesting tasks & decisions slices:\n{log_with_work}"
        );

        // 4. Switch to a non-work tab (`wall.fleet.open friction`): work slices drop and
        //    last known work marks `stale = true` while preserving last known counts.
        assert!(!wall.run("wall.fleet.open friction").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.known && w.stale && w.open_tasks().len() == 1 && w.open_decisions().len() == 1
            })
        }));

        // 5. Enable topbar badge while feed runs: work slices come back and `stale` clears.
        agents.set_topbar_badge_shown(true);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work()
                .is_some_and(|w| w.known && !w.stale && w.open_decisions().len() == 1)
        }));

        // 6. Close sidebar & Fleet panel via `wall.fleet.close` (idle even with topbar badge
        //    shown): zero subprocesses remain alive, and last known decision count is preserved
        //    with `stale = true` (d17 A).
        assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
        assert!(!wall.run("wall.fleet.close").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        let work_idle = wall.fleet_work().expect("last snapshot kept while idle");
        assert!(work_idle.known, "d17 option A keeps known=true while idle");
        assert!(
            work_idle.stale,
            "d17 option A dims badge via stale=true while idle"
        );
        assert_eq!(work_idle.open_decisions().len(), 1);
        assert_eq!(work_idle.open_tasks().len(), 1);
        agents.shutdown();
    }

    /// `changed { what: "tasks" | "decisions", id }` triggers `ModelEffect::ReadItems`: each
    /// item read must complete via `Model::item_read_done` so updates land on repeated events
    /// for the SAME id and `model.reads.busy()` returns to `false` (regression for t31 HIGH #1).
    #[test]
    fn changed_task_and_decision_events_update_twice_and_clear_item_reads() {
        let scratch = Scratch::new("changed-item-reads");
        let stub = scratch.0.join("agent");
        let view_work = scratch.0.join("view-work.json");
        let task_file = scratch.0.join("task.json");
        let dec_file = scratch.0.join("decision.json");
        let events = scratch.0.join("events.jsonl");

        fs::write(
            &view_work,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "laptop-2",
                "tasks_host": "monolith1",
                "hosts": [{
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "coder",
                        "backend": "claude",
                        "session": "coder",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    }]
                }],
                "tasks": [{
                    "id": "monolith1-t31",
                    "title": "Shared base",
                    "state": "in_progress",
                    "priority": 2,
                    "owner": "coder@laptop-2",
                    "source": "glyph3d-rs"
                }],
                "decisions": [{
                    "id": "monolith1-d17",
                    "item_id": "monolith1-t8",
                    "kind": "design",
                    "blocking": true,
                    "question": "Initial question?",
                    "status": "open"
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{vw}' ;;\n\
                   task) cat '{tf}' ;;\n\
                   decide) cat '{df}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                vw = view_work.display(),
                tf = task_file.display(),
                df = dec_file.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.known
                    && !w.stale
                    && w.tasks
                        .iter()
                        .any(|t| t.id == "monolith1-t31" && t.state == "in_progress")
            }) && !agents.feed_state.lock().unwrap().model_reads_busy
        }));

        // First changed event for both task and decision.
        fs::write(
            &task_file,
            serde_json::json!({
                "id": "monolith1-t31",
                "title": "Shared base",
                "state": "review",
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &dec_file,
            serde_json::json!({
                "id": "monolith1-d17",
                "item_id": "monolith1-t8",
                "kind": "design",
                "blocking": true,
                "question": "Answered once?",
                "status": "answered"
            })
            .to_string(),
        )
        .unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{{\"kind\":\"changed\",\"host\":\"monolith1\",\"what\":\"tasks\",\"id\":\"monolith1-t31\"}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"kind\":\"changed\",\"host\":\"monolith1\",\"what\":\"decisions\",\"id\":\"monolith1-d17\"}}"
            )
            .unwrap();
        }
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.fleet_work().is_some_and(|w| {
                    w.tasks
                        .iter()
                        .any(|t| t.id == "monolith1-t31" && t.state == "review")
                        && w.decisions
                            .iter()
                            .any(|d| d.id == "monolith1-d17" && d.status == "answered")
                }) && !agents.feed_state.lock().unwrap().model_reads_busy
            }),
            "first changed events must update task/decision and clear model.reads.busy()"
        );

        // Second changed event for the SAME task and decision ids!
        fs::write(
            &task_file,
            serde_json::json!({
                "id": "monolith1-t31",
                "title": "Shared base",
                "state": "green",
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &dec_file,
            serde_json::json!({
                "id": "monolith1-d17",
                "item_id": "monolith1-t8",
                "kind": "design",
                "blocking": true,
                "question": "Updated second time?",
                "status": "open"
            })
            .to_string(),
        )
        .unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{{\"kind\":\"changed\",\"host\":\"monolith1\",\"what\":\"tasks\",\"id\":\"monolith1-t31\"}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"kind\":\"changed\",\"host\":\"monolith1\",\"what\":\"decisions\",\"id\":\"monolith1-d17\"}}"
            )
            .unwrap();
        }
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.fleet_work().is_some_and(|w| {
                    w.tasks
                        .iter()
                        .any(|t| t.id == "monolith1-t31" && t.state == "green")
                        && w.decisions.iter().any(|d| {
                            d.id == "monolith1-d17"
                                && d.question == "Updated second time?"
                                && d.status == "open"
                        })
                }) && !agents.feed_state.lock().unwrap().model_reads_busy
            }),
            "second changed events for the same ids must also land and clear model.reads.busy()"
        );
        agents.shutdown();
    }

    /// Re-wanting work after unwanting must keep `work.stale == true` across unrelated
    /// agents-only publishes until the fresh work-slice read actually succeeds (regression
    /// for t31 MEDIUM #3).
    #[test]
    fn rewanting_work_keeps_stale_until_fresh_work_read_lands() {
        let scratch = Scratch::new("rewant-work-stale");
        let stub = scratch.0.join("agent");
        let view_agents = scratch.0.join("view-agents.json");
        let view_work = scratch.0.join("view-work.json");
        let gate = scratch.0.join("work.gate");
        let events = scratch.0.join("events.jsonl");

        fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
        let make_work = |state: &str| {
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "laptop-2",
                "tasks_host": "monolith1",
                "hosts": [{
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "coder",
                        "backend": "claude",
                        "session": "coder",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    }]
                }],
                "tasks": [{
                    "id": "monolith1-t31",
                    "title": "Shared base",
                    "state": state,
                    "priority": 2,
                    "owner": "coder@laptop-2",
                    "source": "glyph3d-rs"
                }],
                "decisions": []
            })
            .to_string()
        };
        fs::write(&view_work, make_work("in_progress")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 raw=\"$*\"\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     case \"$raw\" in\n\
                       *tasks*|*decisions*)\n\
                         while [ -f '{gate}' ]; do sleep 0.02; done\n\
                         cat '{vw}' ;;\n\
                       *) cat '{va}' ;;\n\
                     esac ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                gate = gate.display(),
                vw = view_work.display(),
                va = view_agents.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Load initial work via Tasks tab.
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.known
                    && !w.stale
                    && w.tasks
                        .iter()
                        .any(|t| t.id == "monolith1-t31" && t.state == "in_progress")
            }) && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));

        // 2. Unwant work -> stale = true, counts survive; wait for the friction-tab slice read to
        //    settle before gating the re-want work read in step 3.
        assert!(!wall.run("wall.fleet.open friction").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work()
                .is_some_and(|w| w.known && w.stale && w.open_tasks().len() == 1)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));

        // 3. Gate the next work read, update view_work to `review`, and re-want work.
        fs::write(&gate, "").unwrap();
        fs::write(&view_work, make_work("review")).unwrap();
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().in_flight_reads > 0
        }));

        // 4. Emit an agents-only status line while the work read is still blocked on `gate`:
        //    the agent status publishes, and `work.stale` MUST remain `true` until the gated
        //    work read actually lands!
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{{\"kind\":\"status\",\"host\":\"laptop-2\",\"agent\":\"coder\",\"status\":\"processing\",\"event\":\"UserPromptSubmit\",\"at\":\"2026-12-05T09:01:00Z\"}}"
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
                .is_some_and(|a| a.status.as_deref() == Some("processing"))
        }));
        let mid_work = wall.fleet_work().expect("work present");
        assert!(
            mid_work.stale,
            "work.stale must stay true across unrelated publishes until the re-wanted work read finishes"
        );
        assert_eq!(mid_work.tasks[0].state, "in_progress");

        // 5. Release the gate: fresh work lands and `stale` clears to `false`.
        let _ = fs::remove_file(&gate);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.known
                    && !w.stale
                    && w.tasks
                        .iter()
                        .any(|t| t.id == "monolith1-t31" && t.state == "review")
            })
        }));

        // 6. Close sidebar + fleet via `wall.fleet.close` -> zero subprocesses.
        assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
        assert!(!wall.run("wall.fleet.close").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        agents.shutdown();
    }

    /// Deterministic regression test for the `in_flight_reads` thread-teardown race: holding the
    /// read thread alive for 80ms AFTER it calls `cvar.notify_one()` forces `handle.is_finished()`
    /// to be `false` when the worker wakes. `finish_in_flight_read(read_id)` must still join that
    /// thread and clear `in_flight_reads` to 0 before the worker sleeps on `cvar.wait()`.
    #[test]
    fn completing_read_joins_thread_deterministically_even_when_teardown_lags_notify() {
        let scratch = Scratch::new("read-join-race");
        let stub = scratch.0.join("agent");
        let view_agents = scratch.0.join("view-agents.json");
        let events = scratch.0.join("events.jsonl");

        fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{}' ;;\n\
                   events) exec tail -n +1 -f '{}' ;;\n\
                 esac\n",
                view_agents.display(),
                events.display(),
            ),
        );

        let mut opts = fast_fleet_options(&stub);
        opts.post_read_notify_delay = Duration::from_millis(80);
        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));

        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(
            wait_until(Duration::from_secs(5), || {
                let _ = agents.pump(&mut wall, 0.0);
                wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2").is_some()
                    && agents.feed_state.lock().unwrap().in_flight_reads == 0
            }),
            "in_flight_reads must deterministically return to 0 even when thread exit lags notify_one"
        );
        agents.shutdown();
    }

    fn seed_test_view(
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

    fn rich_action_test_view() -> View {
        serde_json::from_value(serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "laptop-2",
            "tasks_host": "monolith1",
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
                    "host": "monolith1",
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
                    "id": "monolith1-t-open",
                    "title": "Open task",
                    "state": "open",
                    "priority": 1,
                    "source": "glyph3d-rs"
                },
                {
                    "id": "monolith1-t8",
                    "title": "Docked Fleet panel",
                    "state": "in_progress",
                    "priority": 1,
                    "owner": "coder@laptop-2",
                    "source": "glyph3d-rs"
                },
                {
                    "id": "monolith1-t-blocked",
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
                    "id": "monolith1-d17",
                    "item_id": "monolith1-t-blocked",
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
                    "id": "monolith1-d10",
                    "item_id": "monolith1-t8",
                    "kind": "design",
                    "blocking": false,
                    "question": "Already answered?",
                    "status": "answered"
                }
            ]
        }))
        .unwrap()
    }

    /// Every first-class fleet/agent/task/decision/friction verb runs the expected `agent` CLI
    /// arguments validated against the live `Model` view, `wall.decision.answer` stages the exact
    /// `agent decide answer` command through `agent stage -- ...` (never directly), and retired
    /// `wall.agent.manage` is refused (zero aliases).
    #[test]
    fn first_class_fleet_verbs_invoke_expected_cli_and_refuse_retired_alias() {
        let scratch = Scratch::new("fleet-verbs");
        let calls_file = scratch.0.join("calls.log");
        let stub = scratch.0.join("agent");
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 first=1\n\
                 for a in \"$@\"; do\n\
                   if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
                 done\n\
                 printf '\\n' >> '{log}'\n\
                 echo \"ok: $*\"\n",
                log = calls_file.display()
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);

        // Retired alias and malformed forms must fail without invoking the CLI.
        for bad in [
            "wall.agent.manage approve coder@laptop-2",
            "wall.agent.approve",
            "wall.agent.deny --all",
            "wall.task.claim",
            "wall.task.update monolith1-t8",
            "wall.decision.answer monolith1-d17",
            "wall.decision.answer monolith1-d17 --option A missing-double-dash",
            "wall.friction.resolve 14",
            "wall.friction.resolve 0 zero-id",
            "wall.friction.resolve -5 negative-id",
            "wall.fleet.prune 0",
            "wall.fleet.untrack",
            "wall.fleet.track",
        ] {
            assert!(
                agents.run_verb(&mut wall, bad).is_err(),
                "should fail: {bad}"
            );
        }

        let cases: &[(&str, &str)] = &[
            (
                "wall.agent.approve coder@laptop-2 --expect Bash",
                "approve\tcoder\t--expect\tBash",
            ),
            (
                "wall.agent.deny remote-coder@monolith1 --expect Edit",
                "deny\tremote-coder@monolith1\t--expect\tEdit",
            ),
            (
                "wall.agent.resume remote-old@monolith1",
                "resume\tremote-old@monolith1",
            ),
            ("wall.agent.revive old-coder@laptop-2", "revive\told-coder"),
            ("wall.agent.cleanup coder@laptop-2", "cleanup\tcoder"),
            (
                "wall.task.claim monolith1-t-open",
                "task\tclaim\t--\tmonolith1-t-open",
            ),
            (
                "wall.task.update monolith1-t8 --state review --note \"ready\"",
                "task\tupdate\t--state=review\t--note=ready\t--\tmonolith1-t8",
            ),
            (
                "wall.task.done monolith1-t8 --note \"landed\"",
                "task\tdone\t--note=landed\t--\tmonolith1-t8",
            ),
            (
                "wall.decision.answer monolith1-d17 --option A -- Option A stands",
                "stage\t--\tagent decide answer --option=A -- monolith1-d17 'Option A stands'",
            ),
            (
                "wall.friction.resolve 14 \"-leading dash note\"",
                "friction\tresolve\t14\t--note=-leading dash note",
            ),
            ("wall.fleet.backup", "manage\tbackup"),
            ("wall.fleet.prune 14", "manage\tprune\t--older-than\t14d"),
            (
                "wall.fleet.untrack agy:sess-stopped",
                "manage\tuntrack\tagy:sess-stopped",
            ),
            (
                "wall.fleet.untrack --force agy:sess-running",
                "manage\tuntrack\t--force\tagy:sess-running",
            ),
            (
                "wall.fleet.track agy:sess-untracked",
                "manage\ttrack\tagy:sess-untracked",
            ),
        ];

        for (i, (verb, expected_tab_argv)) in cases.iter().enumerate() {
            let reply = agents.run_verb(&mut wall, verb);
            assert!(!reply.is_err(), "verb {verb} failed: {reply:?}");
            let expected_count = i + 1;
            assert!(
                wait_until(STUB_WAIT, || {
                    let _ = agents.pump(&mut wall, 0.0);
                    fs::read_to_string(&calls_file)
                        .unwrap_or_default()
                        .lines()
                        .count()
                        >= expected_count
                }),
                "verb {verb} never ran stub"
            );
            let logged = fs::read_to_string(&calls_file).unwrap_or_default();
            let last_line = logged.lines().last().unwrap_or_default();
            assert_eq!(
                last_line, *expected_tab_argv,
                "verb {verb}: exact argv mismatch"
            );
            assert!(
                !last_line.starts_with("decide\tanswer"),
                "wall.decision.answer must stage via `agent stage -- ...`, never run directly"
            );
        }
        assert!(
            wall.fleet_data().last_action_output.is_some(),
            "last action output should be surfaced on wall.fleet_data()"
        );
        agents.shutdown();
    }

    /// Round-2 + Round-3 review regression suite (F1-F5, L2, L4, V2, V3, LOWs):
    /// - F1 + V2: `--expect` mismatch fails loud without running `agent`; unknown/empty waiting
    ///   tool refuses bare approve/deny without `--expect`, and allows explicit `--expect`.
    /// - F2 + V3 + LOW: plain `wall.fleet.prune 14 --dry-run` does NOT pop UI confirm
    ///   (`prune_preview` stays `None`); `wall.fleet.prune 14 --dry-run --preview` populates
    ///   `prune_preview`, caps oversized output to `MAX_PRUNE_PREVIEW_BYTES`, and expires after
    ///   `PRUNE_PREVIEW_TTL_MS`.
    /// - F3: `agent-manager-core` state-machine / blocking-decision / answered-decision /
    ///   unknown-option / `stage_display == Some(false)` / running-untrack violations fail loud
    ///   and spawn zero subprocesses.
    /// - F4 + LOW: `call <b64>` bundles decode cleanly at one level; nested `call`-in-`call` is
    ///   rejected matching `CommandRouter`; multi-item tails after `--` in `call` bundles are
    ///   rejected for `decision.answer` and `friction.resolve`.
    /// - F5 + LOW: `--option` after `--` stays verbatim; friction notes preserve double spaces
    ///   and quotes verbatim via `--` and single-arg `call` bundles.
    /// - L4: Remote `cleanup` and `revive` are rejected loudly (`this host only`).
    #[test]
    fn fleet_verbs_validate_against_live_model_decode_call_bundles_and_preserve_verbatim_answers() {
        let scratch = Scratch::new("fleet-r2-validation");
        let calls_file = scratch.0.join("calls.log");
        let stub = scratch.0.join("agent");
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 first=1\n\
                 for a in \"$@\"; do\n\
                   if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
                 done\n\
                 printf '\\n' >> '{log}'\n\
                 case \"$1 $2 $4\" in\n\
                   'manage prune 99d')\n\
                     i=0\n\
                     while [ $i -lt 300 ]; do\n\
                       echo 'would delete /var/tmp/very-long-old-session-log-file-number-'$i'.jsonl'\n\
                       i=$((i + 1))\n\
                     done\n\
                     ;;\n\
                   'manage prune '*) echo 'would delete 3 old logs (14 MB)' ;;\n\
                   *) echo 'ok' ;;\n\
                 esac\n",
                log = calls_file.display()
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                ..WallAgentsOptions::default()
            },
            Arc::new(|| {}),
        );

        // 1. Seed a healthy live view and verify every F1/F3/L4 rejection fails loud.
        seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
        for (verb, expected_err_substr) in [
            (
                "wall.agent.approve coder@laptop-2 --expect Edit",
                "waiting on 'Bash', not 'Edit'",
            ),
            (
                "wall.agent.cleanup remote-coder@monolith1",
                "this host only",
            ),
            ("wall.agent.revive remote-old@monolith1", "this host only"),
            (
                "wall.task.claim monolith1-t8",
                "only open tasks can be claimed",
            ),
            (
                "wall.task.update monolith1-t-blocked --unblock",
                "blocked by open decision",
            ),
            (
                "wall.decision.answer monolith1-d10 -- too late",
                "already answered",
            ),
            (
                "wall.decision.answer monolith1-d17 --option Z -- unknown opt",
                "unknown option",
            ),
            ("wall.fleet.untrack agy:sess-running", "requires --force"),
        ] {
            let reply = agents.run_verb(&mut wall, verb);
            assert!(reply.is_err(), "expected `{verb}` to fail, got {reply:?}");
            assert!(
                reply
                    .text
                    .to_lowercase()
                    .contains(&expected_err_substr.to_lowercase()),
                "verb `{verb}` error `{}` should mention `{expected_err_substr}`",
                reply.text
            );
        }

        // V2: Waiting agent with unknown/empty `tool` refuses bare approve/deny without `--expect`.
        let mut unknown_tool_view = rich_action_test_view();
        unknown_tool_view.hosts[0].agents[0].tool.clear();
        seed_test_view(&agents, unknown_tool_view, true, false, &Slice::ALL);
        let no_tool_reply = agents.run_verb(&mut wall, "wall.agent.approve coder@laptop-2");
        assert!(no_tool_reply.is_err());
        assert!(
            no_tool_reply.text.contains("tool is unknown"),
            "got: {}",
            no_tool_reply.text
        );
        let no_tool_deny = agents.run_verb(&mut wall, "wall.agent.deny coder@laptop-2");
        assert!(no_tool_deny.is_err());

        // `stage_display == Some(false)` must refuse staging a decision answer loudly.
        let mut headless_view = rich_action_test_view();
        headless_view.stage_display = Some(false);
        seed_test_view(&agents, headless_view, true, false, &Slice::ALL);
        let no_disp = agents.run_verb(&mut wall, "wall.decision.answer monolith1-d17 -- yes");
        assert!(no_disp.is_err());
        assert!(no_disp.text.contains("no_display"), "got: {}", no_disp.text);

        // LOW: Nested `call`-in-`call` bundle must be rejected matching `CommandRouter`.
        seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
        let inner_call = wall_core::router::encode_call_invocation(&[
            "wall.task.claim".to_string(),
            "monolith1-t-open".to_string(),
        ]);
        let inner_parts: Vec<String> = inner_call
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        let nested_call = wall_core::router::encode_call_invocation(&inner_parts);
        let nested_reply = agents.run_verb(&mut wall, &nested_call);
        assert!(nested_reply.is_err());
        assert!(
            nested_reply.text.contains("call cannot wrap call"),
            "got: {}",
            nested_reply.text
        );

        // LOW: Multi-item tails in `call` bundles are rejected for decision.answer and
        // friction.resolve instead of being silently dropped or rejoined.
        let bad_dec_call = wall_core::router::encode_call_invocation(&[
            "wall.decision.answer".to_string(),
            "monolith1-d17".to_string(),
            "--".to_string(),
            "first".to_string(),
            "second".to_string(),
        ]);
        assert!(agents.run_verb(&mut wall, &bad_dec_call).is_err());
        let bad_fric_call = wall_core::router::encode_call_invocation(&[
            "wall.friction.resolve".to_string(),
            "14".to_string(),
            "--".to_string(),
            "first".to_string(),
            "second".to_string(),
        ]);
        assert!(agents.run_verb(&mut wall, &bad_fric_call).is_err());

        // Zero subprocesses should have run across all rejections above.
        assert!(
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "rejected actions must never spawn `agent`"
        );

        // 2. Restore healthy view with display: test F5 verbatim raw line (`--option` after `--`,
        //    quotes, backslashes, leading `-`).
        seed_test_view(&agents, rich_action_test_view(), true, false, &Slice::ALL);
        let verbatim_line =
            r#"wall.decision.answer monolith1-d17 --option A -- -say "hi" \path --option B"#;
        let r1 = agents.run_verb(&mut wall, verbatim_line);
        assert!(!r1.is_err(), "raw verbatim answer failed: {r1:?}");
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count()
                >= 1
        }));
        let logged1 = fs::read_to_string(&calls_file).unwrap();
        let line1 = logged1.lines().next().unwrap();
        assert_eq!(
            line1,
            "stage\t--\tagent decide answer --option=A -- monolith1-d17 '-say \"hi\" \\path --option B'"
        );

        // 3. F4: Send a spaced/quoted decision answer through a `call <b64>` bundle!
        let call_line = wall_core::router::encode_call_invocation(&[
            "wall.decision.answer".to_string(),
            "monolith1-d17".to_string(),
            "--option".to_string(),
            "B".to_string(),
            "--".to_string(),
            "-keep \"spaces\" and \\slash".to_string(),
        ]);
        let r2 = agents.run_verb(&mut wall, &call_line);
        assert!(!r2.is_err(), "call bundle decision answer failed: {r2:?}");
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
        }));
        let logged2 = fs::read_to_string(&calls_file).unwrap();
        let line2 = logged2.lines().nth(1).unwrap();
        assert_eq!(
            line2,
            "stage\t--\tagent decide answer --option=B -- monolith1-d17 '-keep \"spaces\" and \\slash'"
        );

        // 4. LOW: Friction notes preserve verbatim spacing/quotes via `--` AND single-arg `call`.
        let r_fric1 = agents.run_verb(
            &mut wall,
            r#"wall.friction.resolve 14 -- keep  two  spaces "quoted""#,
        );
        assert!(
            !r_fric1.is_err(),
            "verbatim friction resolve failed: {r_fric1:?}"
        );
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count()
                >= 3
        }));
        assert_eq!(
            fs::read_to_string(&calls_file)
                .unwrap()
                .lines()
                .nth(2)
                .unwrap(),
            "friction\tresolve\t14\t--note=keep  two  spaces \"quoted\""
        );

        let fric_call = wall_core::router::encode_call_invocation(&[
            "wall.friction.resolve".to_string(),
            "14".to_string(),
            "fixed  in  commit  abc".to_string(),
        ]);
        let r_fric2 = agents.run_verb(&mut wall, &fric_call);
        assert!(
            !r_fric2.is_err(),
            "call friction resolve failed: {r_fric2:?}"
        );
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count()
                >= 4
        }));
        assert_eq!(
            fs::read_to_string(&calls_file)
                .unwrap()
                .lines()
                .nth(3)
                .unwrap(),
            "friction\tresolve\t14\t--note=fixed  in  commit  abc"
        );

        // 5. LOW + V3: Plain `wall.fleet.prune 14 --dry-run` (e.g. from wallctl) MUST NOT pop UI
        //    confirm (`prune_preview` stays `None`), whereas `--dry-run --preview` sets
        //    `prune_preview`, caps oversized >8 KiB stdout, and expires after PRUNE_PREVIEW_TTL_MS.
        let r_cli_dry = agents.run_verb(&mut wall, "wall.fleet.prune 14 --dry-run");
        assert!(
            !r_cli_dry.is_err(),
            "cli prune dry-run failed: {r_cli_dry:?}"
        );
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 1_000.0);
            fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count()
                >= 5
        }));
        assert!(
            wall.fleet_data().prune_preview.is_none(),
            "plain `wall.fleet.prune --dry-run` from wallctl must not pop UI confirm preview"
        );

        let r3 = agents.run_verb(&mut wall, "wall.fleet.prune 99 --dry-run --preview");
        assert!(!r3.is_err(), "prune dry-run preview failed: {r3:?}");
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 2_000.0);
            wall.fleet_data().prune_preview.is_some()
        }));
        let preview = wall.fleet_data().prune_preview.as_ref().unwrap();
        assert_eq!(preview.days, 99);
        assert!(preview.body.contains("truncated"));
        assert!(preview.body.len() <= MAX_PRUNE_PREVIEW_BYTES + 256);

        // Advancing past `PRUNE_PREVIEW_TTL_MS` expires `wall.fleet_data().prune_preview`.
        let _ = agents.pump(
            &mut wall,
            2_000.0 + wall_core::fleet::PRUNE_PREVIEW_TTL_MS + 1.0,
        );
        assert!(
            wall.fleet_data().prune_preview.is_none(),
            "pump() must expire stale prune_preview after PRUNE_PREVIEW_TTL_MS"
        );
        agents.shutdown();
    }

    /// V1 + A2 + A4: CLI / `wallctl` fleet verbs succeed even when EVERY panel is closed and the
    /// wall is completely idle: each verb runs ONE bounded `manage view --only <slices>` read
    /// (NO `events` follower), validates via `agent-manager-core::commands`, returns the REAL
    /// `CommandReply` (`OK` on success, `ERR` on validation refusal like approving a non-waiting
    /// agent or CLI exit failure), leaves any existing UI `prune_preview` intact on plain
    /// `--dry-run` (`A4`), and returns the wall to zero child processes (`agents.is_idle() == true`).
    #[test]
    fn wallctl_fleet_verbs_run_on_demand_with_all_panels_closed_and_return_to_idle() {
        let scratch = Scratch::new("fleet-v1-ondemand");
        let calls_file = scratch.0.join("calls.log");
        let view_file = scratch.0.join("view.json");
        let stub = scratch.0.join("agent");
        fs::write(
            &view_file,
            serde_json::to_string(&rich_action_test_view()).unwrap(),
        )
        .unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 first=1\n\
                 for a in \"$@\"; do\n\
                   if [ $first -eq 1 ]; then printf '%s' \"$a\" >> '{log}'; first=0; else printf '\\t%s' \"$a\" >> '{log}'; fi\n\
                 done\n\
                 printf '\\n' >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}} ${{2:-}}\" in\n\
                   'manage view') cat '{vf}' ;;\n\
                   'manage backup') echo 'backup disk full' >&2; exit 1 ;;\n\
                   'events '*) echo 'EVENTS_SHOULD_NEVER_RUN' >&2; exit 99 ;;\n\
                   *) echo 'ok' ;;\n\
                 esac\n",
                log = calls_file.display(),
                vf = view_file.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // Verify completely idle with every panel closed.
        let _ = agents.pump(&mut wall, 0.0);
        assert!(agents.is_idle(), "wall must start idle with panels closed");

        // 1. Task claim, decision answer, and agent approve while every panel is closed:
        //    `wallctl` (control reply path) receives real `OK` after read + validation + action.
        for (verb, expected_slice, expected_action_line) in [
            (
                "wall.task.claim monolith1-t-open",
                "tasks,decisions",
                "task\tclaim\t--\tmonolith1-t-open",
            ),
            (
                "wall.decision.answer monolith1-d17 --option A -- Option A stands",
                "decisions",
                "stage\t--\tagent decide answer --option=A -- monolith1-d17 'Option A stands'",
            ),
            (
                "wall.agent.approve coder@laptop-2 --expect Bash",
                "agents",
                "approve\tcoder\t--expect\tBash",
            ),
        ] {
            let before_lines = fs::read_to_string(&calls_file)
                .unwrap_or_default()
                .lines()
                .count();
            let reply = agents.run_control_verb_blocking(&mut wall, verb);
            assert!(!reply.is_err(), "idle verb `{verb}` failed: {reply:?}");
            let _ = agents.pump(&mut wall, 0.0);
            let logged = fs::read_to_string(&calls_file).unwrap();
            let new_lines: Vec<&str> = logged.lines().skip(before_lines).collect();
            assert_eq!(
                new_lines.len(),
                2,
                "expected view + action for `{verb}`: {new_lines:?}"
            );
            assert!(
                new_lines[0].contains("manage\tview") && new_lines[0].contains(expected_slice),
                "first call for `{verb}` must be bounded `manage view --only {expected_slice}`, got: {}",
                new_lines[0]
            );
            assert_eq!(
                new_lines[1], expected_action_line,
                "second call for `{verb}` mismatch"
            );
            assert!(
                agents.is_idle(),
                "wall must remain idle (zero background processes) after `{verb}`"
            );
        }

        // 2. A2: Idle `wallctl` approve on a non-waiting agent (`old-coder@laptop-2` is ended)
        //    returns `ERR` directly to `wallctl` (NOT `OK: asked`) without spawning `approve`.
        let before_nonwait = fs::read_to_string(&calls_file).unwrap().lines().count();
        let nonwait_reply = agents.run_control_verb_blocking(
            &mut wall,
            "wall.agent.approve old-coder@laptop-2 --expect Bash",
        );
        assert!(
            nonwait_reply.is_err(),
            "idle wallctl approve on non-waiting agent MUST return ERR, got: {nonwait_reply:?}"
        );
        assert!(
            nonwait_reply.text.contains("not waiting on a prompt"),
            "unexpected refusal: {}",
            nonwait_reply.text
        );
        let nonwait_lines: Vec<String> = fs::read_to_string(&calls_file)
            .unwrap()
            .lines()
            .skip(before_nonwait)
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            nonwait_lines.len(),
            1,
            "refused approve must run only the on-demand view read: {nonwait_lines:?}"
        );

        // 3. A2: Disallowed `wall.task.claim monolith1-t8` returns `ERR` directly to `wallctl`.
        let before_bad = fs::read_to_string(&calls_file).unwrap().lines().count();
        let bad_reply = agents.run_control_verb_blocking(&mut wall, "wall.task.claim monolith1-t8");
        assert!(
            bad_reply.is_err(),
            "disallowed idle task claim must return ERR, got: {bad_reply:?}"
        );
        assert!(
            bad_reply.text.contains("only open tasks can be claimed"),
            "got: {}",
            bad_reply.text
        );
        let logged = fs::read_to_string(&calls_file).unwrap();
        let bad_lines: Vec<&str> = logged.lines().skip(before_bad).collect();
        assert_eq!(
            bad_lines.len(),
            1,
            "disallowed verb must run only the on-demand view read, never the mutation: {bad_lines:?}"
        );

        // 4. A2: Action CLI non-zero exit (`manage backup`) returns `ERR` directly to `wallctl`.
        let fail_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.backup");
        assert!(
            fail_reply.is_err(),
            "failed idle backup must return ERR to wallctl, got: {fail_reply:?}"
        );
        assert!(
            fail_reply.text.contains("backup disk full"),
            "got: {}",
            fail_reply.text
        );

        // 5. A4: On the idle path, plain `wall.fleet.prune 14 --dry-run` (no `--preview`) MUST
        //    NOT clear an existing `prune_preview` on `wall`.
        wall.set_fleet_prune_preview(Some(wall_core::fleet::FleetPrunePreview {
            days: 30,
            title: "Existing preview".to_string(),
            body: "keep me".to_string(),
            created_at_ms: 1_000.0,
        }));
        let dry_reply =
            agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 14 --dry-run");
        assert!(!dry_reply.is_err(), "idle dry-run failed: {dry_reply:?}");
        let _ = agents.pump(&mut wall, 1_500.0);
        assert_eq!(
            wall.fleet_data().prune_preview.as_ref().map(|p| p.days),
            Some(30),
            "idle plain `wall.fleet.prune --dry-run` must not clear an existing UI prune_preview"
        );

        let final_log = fs::read_to_string(&calls_file).unwrap();
        assert!(
            !final_log.contains("events"),
            "on-demand CLI verbs must NEVER start the `agent events` follower:\n{final_log}"
        );
        assert!(agents.is_idle());
        agents.shutdown();
    }

    /// Round-4 + Round-5 + Round-6 regression suite:
    /// - Read-only `--dry-run` keeps the 15 s `view_read_timeout` bound.
    /// - Mutating actions outlive `view_read_timeout` and cap large stdout (`output truncated`).
    /// - An `ssh ControlPersist`-style grandchild holding stderr open still yields the real stderr
    ///   text immediately (no pipe EOF stall, no dropped error, no leaked reader thread).
    /// - A mutation exceeding the safety ceiling prints sub-second ms (not `0s`), sends `SIGTERM`
    ///   first, and still `SIGKILL`s lingering children in `-pgid` after `term_grace` even when
    ///   the leader exited on `SIGTERM`.
    /// - Closing all wall-side handles while a mutation keeps writing to stdout/stderr never
    ///   triggers `SIGPIPE`/`EPIPE`, and `agents.shutdown()` leaves a running mutation to finish.
    /// - `terminate_and_reap_mutation_child` on an already-reaped child (`ECHILD`) fails cleanly
    ///   without signalling `-pgid`.
    /// - `ControlReplyGuard::drop` distinguishes a panicked action thread from wall shutdown.
    #[test]
    fn mutations_outlive_view_read_timeout_and_interrupt_with_sigterm_first() {
        let scratch = Scratch::new("fleet-a1-mutation-sigterm");
        let view_file = scratch.0.join("view.json");
        let leader_pid_file = scratch.0.join("prune-leader.pid");
        let child_pid_file = scratch.0.join("prune-child.pid");
        let term_file = scratch.0.join("prune.term");
        let shutdown_pid_file = scratch.0.join("shutdown-mut.pid");
        let shutdown_term_file = scratch.0.join("shutdown-mut.term");
        let shutdown_done_file = scratch.0.join("shutdown-mut.done");
        let stub = scratch.0.join("agent");
        fs::write(
            &view_file,
            serde_json::to_string(&rich_action_test_view()).unwrap(),
        )
        .unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}} ${{2:-}}\" in\n\
                   'manage view') cat '{vf}' ;;\n\
                   'manage backup')\n\
                     sleep 0.25\n\
                     i=0\n\
                     while [ $i -lt 300 ]; do\n\
                       echo 'backed-up-archive-entry-very-long-line-'$i\n\
                       i=$((i + 1))\n\
                     done\n\
                     ;;\n\
                   'manage prune')\n\
                     case \" $* \" in\n\
                       *' --dry-run '*) sleep 0.45; echo 'dry-run too slow' ;;\n\
                       *' 8d '*)\n\
                         i=0\n\
                         while [ $i -lt 260 ]; do\n\
                           echo 'early-ssh-debug-noise-line-0000-'$i >&2\n\
                           i=$((i + 1))\n\
                         done\n\
                         echo 'real ssh error: permission denied' >&2\n\
                         (echo 'late grandchild noise' >&2; sleep 0.35; echo 'very late noise' >&2) &\n\
                         exit 1\n\
                         ;;\n\
                       *' 7d '*)\n\
                         trap 'echo got_sigterm > \"{term}\"; exit 0' TERM\n\
                         echo $$ > '{lpid}'\n\
                         sh -c 'trap \"\" TERM; echo $$ > \"{cpid}\"; sleep 10' &\n\
                         sleep 10 &\n\
                         wait\n\
                         ;;\n\
                       *' 9d '*)\n\
                         trap 'echo got_sigterm > \"{sterm}\"; exit 1' TERM\n\
                         echo $$ > '{spid}'\n\
                         sleep 0.25\n\
                         echo 'progress after shutdown'\n\
                         echo finished_after_shutdown > '{sdone}'\n\
                         exit 0\n\
                         ;;\n\
                       *) echo 'ok' ;;\n\
                     esac\n\
                     ;;\n\
                   *) echo 'ok' ;;\n\
                 esac\n",
                vf = view_file.display(),
                term = term_file.display(),
                lpid = leader_pid_file.display(),
                cpid = child_pid_file.display(),
                sterm = shutdown_term_file.display(),
                spid = shutdown_pid_file.display(),
                sdone = shutdown_done_file.display(),
            ),
        );

        let mut opts = fast_fleet_options(&stub);
        opts.view_read_timeout = Duration::from_millis(120);
        opts.mutation_timeout = Duration::from_millis(450);
        opts.mutation_term_grace = Duration::from_millis(180);
        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));

        // 1. Read-only dry-run STILL respects `view_read_timeout` (120 ms < 450 ms sleep).
        let dry_reply =
            agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 14 --dry-run");
        assert!(
            dry_reply.is_err() && dry_reply.text.contains("timed out"),
            "read-only prune dry-run must remain bounded by view_read_timeout, got: {dry_reply:?}"
        );

        // 2. Real mutation (`manage backup`) sleeps 250 ms (> 120 ms `view_read_timeout`), finishes
        //    cleanly instead of being SIGKILLed at 120 ms, and caps huge stdout.
        let backup_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.backup");
        assert!(
            !backup_reply.is_err() && backup_reply.text.contains("output truncated"),
            "mutation past view_read_timeout must finish cleanly and cap stdout, got: {backup_reply:?}"
        );
        assert!(backup_reply.text.len() <= MAX_PRUNE_PREVIEW_BYTES + 256);

        // 3. `ssh ControlPersist`-style grandchild holding stderr open and writing AFTER leader
        //    exits with > 8 KiB of stderr: `O_APPEND` + `pread` keeps the final error text intact
        //    (last 8 KiB) and never blocks on EOF.
        let ssh_start = Instant::now();
        let ssh_reply = agents.run_control_verb_blocking(&mut wall, "wall.fleet.prune 8");
        assert!(
            ssh_reply.is_err()
                && ssh_reply.text.contains("earlier stderr omitted")
                && ssh_reply.text.contains("real ssh error: permission denied"),
            "held-open grandchild writing to >8K stderr must keep final error text intact, got: {ssh_reply:?}"
        );
        assert!(
            ssh_start.elapsed() < Duration::from_millis(350),
            "held-open grandchild stderr must not block waiting for pipe EOF (took {:?})",
            ssh_start.elapsed()
        );

        // 3b. Direct `MutationCaptureFile` invariant (genuinely RED without `O_APPEND`/`pread`):
        //     write > 8 KiB + 1 bytes, call `read_head_capped` (which under seek+take would leave
        //     the shared offset in the middle of the file at byte 8193), write again through the
        //     cloned child fd, and verify the file grew (did not overwrite the middle), head is
        //     untouched, and the late write landed at EOF.
        {
            use std::io::Write as _;
            let cap = MutationCaptureFile::create("pread-append").unwrap();
            let mut child_end = cap.file.try_clone().unwrap();
            writeln!(child_end, "HEAD_SENTINEL").unwrap();
            let pad = "a".repeat(MAX_PRUNE_PREVIEW_BYTES + 2048);
            writeln!(child_end, "{pad}").unwrap();
            writeln!(child_end, "TAIL_BEFORE_READ").unwrap();
            let len_before = cap.file.metadata().unwrap().len();
            assert!(len_before > (MAX_PRUNE_PREVIEW_BYTES + 1) as u64);

            let head_before = cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES);
            assert!(head_before.starts_with("HEAD_SENTINEL\n"));
            assert!(head_before.contains("output truncated"));

            let late = "LATE_APPEND_SENTINEL\n";
            child_end.write_all(late.as_bytes()).unwrap();
            let len_after = cap.file.metadata().unwrap().len();
            assert_eq!(
                len_after,
                len_before + late.len() as u64,
                "late write after read_head_capped on >8K file must append at EOF, not overwrite middle"
            );
            assert_eq!(
                cap.read_head_capped(MAX_PRUNE_PREVIEW_BYTES),
                head_before,
                "head must stay intact after late child write"
            );
            let tail_after = cap.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
            assert!(
                tail_after.contains("TAIL_BEFORE_READ\nLATE_APPEND_SENTINEL\n"),
                "late write must appear at EOF right after TAIL_BEFORE_READ, got: {tail_after}"
            );

            let big_err = MutationCaptureFile::create("tail-8k").unwrap();
            let mut big_writer = big_err.file.try_clone().unwrap();
            writeln!(big_writer, "EARLY_STDERR_0").unwrap();
            for i in 0..400 {
                writeln!(big_writer, "intermediate-noise-line-{i:04}-padding-padding").unwrap();
            }
            writeln!(big_writer, "FINAL_FATAL_ERROR").unwrap();
            let tail = big_err.read_tail_capped(MAX_PRUNE_PREVIEW_BYTES);
            assert!(tail.contains("earlier stderr omitted"), "tail={tail}");
            assert!(tail.contains("FINAL_FATAL_ERROR"), "tail={tail}");
            assert!(
                !tail.contains("EARLY_STDERR_0"),
                "tail should drop earliest bytes"
            );

            // 3c. Multi-byte UTF-8 cut safety: cutting at every alignment (0..4) across 2/3/4-byte
            //     UTF-8 characters must never emit a synthetic U+FFFD in either head or tail.
            for sample in ["🎉", "漢字", "é"] {
                for pad_len in 0..4 {
                    let utf8_cap = MutationCaptureFile::create("utf8-cut").unwrap();
                    let mut w = utf8_cap.file.try_clone().unwrap();
                    let mut payload = "x".repeat(pad_len);
                    for _ in 0..24 {
                        payload.push_str(sample);
                    }
                    w.write_all(payload.as_bytes()).unwrap();
                    let head = utf8_cap.read_head_capped(32);
                    assert!(
                        head.contains("output truncated") && !head.contains('\u{FFFD}'),
                        "head cut split UTF-8 for {sample:?} (pad={pad_len}): {head:?}"
                    );
                    let tail = utf8_cap.read_tail_capped(32);
                    assert!(
                        tail.contains("earlier stderr omitted") && !tail.contains('\u{FFFD}'),
                        "tail cut split UTF-8 for {sample:?} (pad={pad_len}): {tail:?}"
                    );
                }
            }
            // Genuine invalid UTF-8 (0xFF) is preserved as lossy rather than stripped.
            assert_eq!(trim_trailing_incomplete_utf8(b"abc\xff"), b"abc\xff");
        }

        // 3d. Real process-group membership check (`other_live_in_process_group`):
        //     a group with an unreaped zombie leader + one live child MUST report `Some(true)`
        //     (would have falsely returned `Some(false)` under the old `/ sizeof(pid_t)` bug),
        //     and MUST report `Some(false)` once that child exits while the leader is still an
        //     unreaped zombie.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::process::CommandExt as _;
            let grp_child_pid_file = scratch.0.join("grp-child.pid");
            let grp_child_exit_gate = scratch.0.join("grp-child.exit");
            let mut grp_cmd = Process::new("/bin/sh");
            grp_cmd
                .arg("-c")
                .arg(format!(
                    "sh -c 'trap \"\" TERM; echo $$ > \"{cpid}\"; while [ ! -f \"{gate}\" ]; do sleep 0.01; done' &\n\
                     exit 0\n",
                    cpid = grp_child_pid_file.display(),
                    gate = grp_child_exit_gate.display(),
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            let mut grp_leader = grp_cmd.spawn().unwrap();
            let grp_pgid = grp_leader.id();
            assert!(
                wait_until(STUB_WAIT, || {
                    grp_child_pid_file.exists()
                        && child_exited_without_reaping(grp_pgid).unwrap_or(false)
                }),
                "group leader must become an unreaped zombie while child runs"
            );
            let grp_child_pid = fs::read_to_string(&grp_child_pid_file)
                .unwrap()
                .trim()
                .to_string();
            assert_eq!(
                other_live_in_process_group(grp_pgid),
                Some(true),
                "zombie leader + 1 live descendant must report Some(true)"
            );
            fs::write(&grp_child_exit_gate, "go").unwrap();
            assert!(
                wait_until(STUB_WAIT, || !pid_is_alive(&grp_child_pid)),
                "group child must exit after gate"
            );
            assert!(
                wait_until(Duration::from_secs(2), || {
                    other_live_in_process_group(grp_pgid) == Some(false)
                }),
                "once live child exits with only unreaped zombie leader remaining, must report Some(false), got: {:?}",
                other_live_in_process_group(grp_pgid)
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                other_live_in_process_group(u32::MAX / 2),
                None,
                "proc_listpgrppids returning 0 must map to None (unknown)"
            );
            let _ = grp_leader.wait();
        }

        // 4. Mutation exceeding `mutation_timeout` (450 ms safety ceiling):
        //    - Worker stays unblocked for concurrent control verbs while it runs.
        //    - Sub-second ceiling prints `450ms` (not `0s`).
        //    - SIGTERM hits leader first (`got_sigterm`), AND even though leader exits on SIGTERM,
        //      the lingering child ignoring SIGTERM is STILL SIGKILLed after `term_grace`.
        let (prune_tx, prune_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        let lookup = wall_core::wall::screen_lookup(|_| None);
        agents.run_control_verb_with_screens(&mut wall, "wall.fleet.prune 7", &lookup, move |r| {
            let _ = prune_tx.send(r);
        });
        assert!(
            wait_until(STUB_WAIT, || leader_pid_file.exists()
                && child_pid_file.exists()),
            "real prune mutation and child never started"
        );
        let leader_pid = fs::read_to_string(&leader_pid_file)
            .unwrap()
            .trim()
            .to_string();
        let child_pid = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .to_string();

        let concurrent_reply = agents.run_control_verb_blocking(
            &mut wall,
            "wall.agent.approve old-coder@laptop-2 --expect Bash",
        );
        assert!(
            concurrent_reply.is_err() && concurrent_reply.text.contains("not waiting on a prompt"),
            "worker must stay unblocked during long mutations: {concurrent_reply:?}"
        );

        let prune_reply = prune_rx
            .recv_timeout(STUB_WAIT)
            .expect("ceiling-timed-out mutation must answer control reply");
        assert!(
            prune_reply.is_err()
                && prune_reply.text.contains("timed out after 450ms")
                && prune_reply.text.contains("interrupted, state unknown"),
            "expected sub-second ms timeout + unknown state, got: {prune_reply:?}"
        );
        assert_eq!(
            fs::read_to_string(&term_file).unwrap_or_default().trim(),
            "got_sigterm",
            "ceiling timeout must send SIGTERM first, never SIGKILL first"
        );
        assert!(
            wait_until(Duration::from_secs(2), || !pid_is_alive(&leader_pid)
                && !pid_is_alive(&child_pid)),
            "both leader ({leader_pid}) and lingering child ({child_pid}) must be terminated and reaped"
        );

        // 5a. Simulate wall exit closing EVERY fd the wall holds while the child keeps writing
        //     progress to both stdout and stderr: with unlinked temp files (not pipes), the child
        //     never receives SIGPIPE/EPIPE and completes with status 0.
        let gate_file = scratch.0.join("wall-closed.gate");
        let write_done_file = scratch.0.join("write-after-close.done");
        let out_cap = MutationCaptureFile::create("test-out").unwrap();
        let err_cap = MutationCaptureFile::create("test-err").unwrap();
        let mut writer_cmd = Process::new("/bin/sh");
        writer_cmd
            .arg("-c")
            .arg(format!(
                "while [ ! -f '{gate}' ]; do sleep 0.01; done\n\
                 i=0\n\
                 while [ $i -lt 100 ]; do\n\
                   echo \"stdout-progress-$i\" || exit 41\n\
                   echo \"stderr-progress-$i\" >&2 || exit 42\n\
                   i=$((i + 1))\n\
                 done\n\
                 echo survived_wall_exit > '{done}'\n",
                gate = gate_file.display(),
                done = write_done_file.display(),
            ))
            .stdin(Stdio::null())
            .stdout(out_cap.stdio_for_child().unwrap())
            .stderr(err_cap.stdio_for_child().unwrap());
        let mut writer_child = writer_cmd.spawn().unwrap();
        // Drop both wall-side handles before letting the child write (simulating wall exit).
        drop(out_cap);
        drop(err_cap);
        fs::write(&gate_file, "closed").unwrap();
        let writer_status = writer_child.wait().unwrap();
        assert!(
            writer_status.success(),
            "child writing to stdout/stderr after wall drops its fds must not hit SIGPIPE/EPIPE: {writer_status:?}"
        );
        assert_eq!(
            fs::read_to_string(&write_done_file).unwrap().trim(),
            "survived_wall_exit"
        );

        // 5b. Closing the wall (`agents.shutdown()`) does NOT signal an in-flight mutation — it
        //     finishes cleanly in its own process group.
        let (sd_tx, sd_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        agents.run_control_verb_with_screens(&mut wall, "wall.fleet.prune 9", &lookup, move |r| {
            let _ = sd_tx.send(r);
        });
        assert!(
            wait_until(STUB_WAIT, || shutdown_pid_file.exists()),
            "shutdown-test mutation never started"
        );
        agents.shutdown();
        assert!(
            wait_until(STUB_WAIT, || shutdown_done_file.exists()),
            "closing the wall must leave a running mutation to finish cleanly"
        );
        assert_eq!(
            fs::read_to_string(&shutdown_done_file).unwrap().trim(),
            "finished_after_shutdown"
        );
        assert!(
            !shutdown_term_file.exists(),
            "wall shutdown must NOT send SIGTERM to an in-flight mutation"
        );
        let _ = sd_rx.recv_timeout(Duration::from_secs(2));

        // 6. ECHILD safety + early grace exit:
        //    - Once a child has been reaped, `terminate_and_reap_mutation_child` returns
        //      `Err(ECHILD)` without signalling `-pgid`.
        //    - When a leader catches SIGTERM and its process group exits cleanly, the grace wait
        //      ends early (well under the 3 s grace ceiling).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            let mut short_child = Process::new("/bin/sh")
                .arg("-c")
                .arg("exit 0")
                .spawn()
                .unwrap();
            let reaped_pid = short_child.id();
            let _ = short_child.wait().unwrap();
            let res = terminate_and_reap_mutation_child(
                &mut short_child,
                reaped_pid,
                Duration::from_millis(50),
            );
            assert!(
                res.as_ref().err().and_then(std::io::Error::raw_os_error) == Some(libc::ECHILD),
                "reaped child must return ECHILD without signalling -pgid, got: {res:?}"
            );

            let ready_file = scratch.0.join("early-exit.ready");
            let mut clean_cmd = Process::new("/bin/sh");
            clean_cmd
                .arg("-c")
                .arg(format!(
                    "trap 'exit 0' TERM; echo ready > '{}'; sleep 10 & wait $!",
                    ready_file.display()
                ))
                .process_group(0);
            let mut clean_child = clean_cmd.spawn().unwrap();
            let clean_pid = clean_child.id();
            assert!(wait_until(STUB_WAIT, || ready_file.exists()));
            let t0 = Instant::now();
            terminate_and_reap_mutation_child(&mut clean_child, clean_pid, Duration::from_secs(3))
                .unwrap();
            assert!(
                t0.elapsed() < Duration::from_millis(800),
                "grace wait should end early once process group exits (took {:?})",
                t0.elapsed()
            );
        }

        // 7. ControlReplyGuard::drop distinguishes a panicked thread from wall shutdown.
        let (panic_tx, panic_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        let guard = ControlReplyGuard::new(move |r| {
            let _ = panic_tx.send(r);
        });
        let _ = thread::spawn(move || {
            let _g = guard;
            panic!("simulated action thread panic");
        })
        .join();
        let panic_reply = panic_rx.recv().unwrap();
        assert!(
            panic_reply.is_err() && panic_reply.text.contains("panicked"),
            "panicked action thread drop must report panic, got: {panic_reply:?}"
        );

        let (drop_tx, drop_rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        drop(ControlReplyGuard::new(move |r| {
            let _ = drop_tx.send(r);
        }));
        let drop_reply = drop_rx.recv().unwrap();
        assert!(
            drop_reply.is_err() && drop_reply.text.contains("wall shutting down"),
            "normal drop must report wall shutting down, got: {drop_reply:?}"
        );
    }

    /// Per-tab slices (`sessions`, `friction`, `history`, `data`, `usage`) are requested ONLY
    /// while that tab is open in the docked Fleet panel, and closing the panel (`wall.fleet.close`)
    /// returns the wall to zero child processes even while the topbar badge is visible.
    #[test]
    fn fleet_panel_per_tab_slices_gating_and_close_returns_to_zero_processes() {
        let scratch = Scratch::new("fleet-tab-slices");
        let stub = scratch.0.join("agent");
        let view_full = scratch.0.join("view-full.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(
            &view_full,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "laptop-2",
                "tasks_host": "monolith1",
                "hosts": [{
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents", "sessions", "friction", "history", "data", "usage"],
                    "agents": [{
                        "name": "coder",
                        "backend": "claude",
                        "session": "coder",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "waiting",
                        "tool": "Bash"
                    }],
                    "sessions": [{
                        "session_id": "sess-99",
                        "harness": "agy",
                        "state": "running",
                        "agent": "coder",
                        "project": "glyph3d-rs",
                        "title": "Fleet test",
                        "mtime": "2026-12-05T08:59:00Z",
                        "size": 2048
                    }],
                    "friction": [{
                        "id": 7,
                        "kind": "bug",
                        "status": "open",
                        "summary": "Tab slice test",
                        "votes": 2,
                        "created_at": "2026-12-05T08:50:00Z"
                    }],
                    "history": [{
                        "at": "2026-12-05T08:55:00Z",
                        "agent": "coder",
                        "command": ["agent", "list"],
                        "exit_code": 0,
                        "duration_ms": 12
                    }],
                    "data": {
                        "total_bytes": 1024,
                        "sessions_bytes": 1024
                    },
                    "usage": {
                        "fresh": true
                    }
                }],
                "tasks": [{
                    "id": "monolith1-t8",
                    "title": "Docked Fleet panel",
                    "state": "in_progress",
                    "priority": 1,
                    "owner": "coder@laptop-2",
                    "source": "glyph3d-rs",
                    "updated_at": "2026-12-05T08:55:00Z"
                }],
                "decisions": [{
                    "id": "monolith1-d17",
                    "item_id": "monolith1-t8",
                    "kind": "design",
                    "blocking": true,
                    "question": "Badge rule?",
                    "status": "open"
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{vf}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                vf = view_full.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // Topbar badge visible while idle: ZERO child processes.
        agents.set_topbar_badge_shown(true);
        let _ = agents.pump(&mut wall, 0.0);
        thread::sleep(Duration::from_millis(60));
        let _ = agents.pump(&mut wall, 0.0);
        assert!(agents.is_idle());
        assert!(fs::read_to_string(&argv_log).unwrap().trim().is_empty());

        // Open Tasks tab: requests tasks+decisions+agents, NOT sessions/friction/history/data/usage.
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        assert!(
            wait_until(Duration::from_secs(5), || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.fleet_work()
                    .is_some_and(|w| w.known && !w.stale && w.open_decisions().len() == 1)
                    && agents.feed_state.lock().unwrap().in_flight_reads == 0
            }),
            "work={:?} feed_err={:?} argv={:?}",
            wall.fleet_work(),
            agents.feed_state.lock().unwrap().error,
            fs::read_to_string(&argv_log).unwrap_or_default()
        );
        let log_has_only_slice = |log: &str, name: &str| -> bool {
            log.lines().any(|line| {
                let mut words = line.split_whitespace();
                while let Some(w) = words.next() {
                    if w == "--only" {
                        if let Some(csv) = words.next() {
                            if csv.split(',').any(|s| s == name) {
                                return true;
                            }
                        }
                    }
                }
                false
            })
        };

        let log_tasks = fs::read_to_string(&argv_log).unwrap();
        for excluded in ["sessions", "friction", "history", "data", "usage"] {
            assert!(
                !log_has_only_slice(&log_tasks, excluded),
                "slice `{excluded}` must not be requested while only Tasks tab is open:\n{log_tasks}"
            );
        }
        // Projected AgentOffers should be present on the waiting agent in `wall.bus_snapshot()`.
        let waiting_agent = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
            .expect("waiting agent present");
        let offers = waiting_agent
            .offers
            .as_ref()
            .expect("AgentOffers projected onto AgentRecord");
        assert!(offers.approve.ready);
        assert!(offers.deny.ready);

        // Open each non-work tab in turn and verify its slice is requested ONLY once opened.
        for (tab, slice_name) in [
            ("sessions", "sessions"),
            ("friction", "friction"),
            ("history", "history"),
            ("data", "data"),
            ("usage", "usage"),
        ] {
            let before = fs::read_to_string(&argv_log).unwrap();
            assert!(
                !log_has_only_slice(&before, slice_name),
                "slice `{slice_name}` requested before opening tab `{tab}`:\n{before}"
            );
            assert!(!wall.run(format!("wall.fleet.open {tab}")).is_err());
            assert!(
                wait_until(STUB_WAIT, || {
                    let _ = agents.pump(&mut wall, 0.0);
                    let cur = fs::read_to_string(&argv_log).unwrap_or_default();
                    log_has_only_slice(&cur, slice_name)
                        && agents.feed_state.lock().unwrap().in_flight_reads == 0
                }),
                "tab `{tab}` should request slice `{slice_name}`"
            );
        }

        // L1: Switching away from `usage` back to `tasks` unwants `usage` (and every other
        // non-work tab slice) so a subsequent refresh does NOT request `usage` again.
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        let log_before_reopen = fs::read_to_string(&argv_log).unwrap();
        // Switch to `sessions` to force a fresh view read and verify `usage`/`data`/`history`/
        // `friction` are no longer requested.
        assert!(!wall.run("wall.fleet.open sessions").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let cur = fs::read_to_string(&argv_log).unwrap_or_default();
            cur.len() > log_before_reopen.len()
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        let log_after_reopen = fs::read_to_string(&argv_log).unwrap();
        let delta = &log_after_reopen[log_before_reopen.len()..];
        assert!(
            log_has_only_slice(delta, "sessions"),
            "expected sessions slice in refresh delta:\n{delta}"
        );
        for unwanted in ["usage", "data", "history", "friction"] {
            assert!(
                !log_has_only_slice(delta, unwanted),
                "unwanted tab slice `{unwanted}` must not be requested after switching away:\n{delta}"
            );
        }

        // Close Fleet panel while topbar badge stays visible: zero child processes, last known
        // decision count preserved with `stale = true` (monolith1-d17 option A).
        assert!(!wall.run("wall.fleet.close").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        let work_after = wall.fleet_work().expect("last work preserved");
        assert!(work_after.known);
        assert!(work_after.stale);
        assert_eq!(work_after.open_decisions().len(), 1);
        agents.shutdown();
    }

    /// Hiding the window (minimised or occluded) tears down pixel-only feeds (`want_fleet`,
    /// `want_work`, `wanted_tab_slice`, `want_sessions`, `ReadItemDetail`) to zero processes,
    /// and becoming visible again issues exactly ONE `fresh: true` read (`--fresh`) for the
    /// wanted slices without re-reading on subsequent pumps or focus changes.
    #[test]
    fn visibility_hide_stops_feed_and_restore_does_one_fresh_read() {
        let scratch = Scratch::new("vis-fresh");
        let stub = scratch.0.join("agent");
        let view_json = scratch.0.join("view.json");
        let task_detail_json = scratch.0.join("task-detail.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(
            &view_json,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "host-a",
                "tasks_host": "host-a",
                "hosts": [{
                    "host": "host-a",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "worker",
                        "backend": "claude",
                        "session": "worker",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    }]
                }],
                "tasks": [{
                    "id": "task-1",
                    "title": "First task",
                    "state": "open",
                    "priority": 1,
                    "source": "repo",
                    "updated_at": "2026-12-05T08:55:00Z"
                }, {
                    "id": "task-2",
                    "title": "Second task",
                    "state": "open",
                    "priority": 2,
                    "source": "repo",
                    "updated_at": "2026-12-05T08:56:00Z"
                }],
                "decisions": []
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &task_detail_json,
            serde_json::json!({
                "id": "task-1",
                "title": "First task",
                "state": "open",
                "priority": 1,
                "source": "repo",
                "updated_at": "2026-12-05T08:55:00Z"
            })
            .to_string(),
        )
        .unwrap();
        // Keep `events.jsonl` empty so no background `Connected` handshake races `argv_log`
        // against the visibility-restore fresh read (order- and count-robust).
        fs::write(&events, "").unwrap();
        fs::write(&argv_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{vf}' ;;\n\
                   task) cat '{td}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                vf = view_json.display(),
                td = task_detail_json.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Visible with Fleet panel open on Tasks tab (and task-1 selected): wait for initial
        //    load to settle cleanly.
        assert!(!wall.run("wall.fleet.open tasks task-1").is_err());
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                    && agents.feed_state.lock().unwrap().in_flight_reads == 0
                    && !agents.feed_state.lock().unwrap().model_reads_busy
            }),
            "initial load timed out; argv=\n{}",
            fs::read_to_string(&argv_log).unwrap_or_default()
        );
        assert!(!agents.is_idle());
        assert_eq!(
            agents.last_selected_item,
            Some((ItemKind::Task, "task-1".to_string()))
        );

        // 2. Window becomes hidden (minimised or occluded): stops all child processes and
        //    clears `last_selected_item` so `ReadItemDetail` does not fire while hidden.
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.is_idle()
            }),
            "hiding the window must stop all pixel-only agent child processes"
        );
        assert!(wall.fleet_work().is_some_and(|w| w.known && w.stale));
        assert_eq!(agents.last_selected_item, None);

        let log_while_hidden = fs::read_to_string(&argv_log).unwrap();
        // Selecting another task while hidden + pumping repeatedly must not spawn any read or
        // arm `ReadItemDetail`.
        assert!(!wall.run("wall.fleet.open tasks task-2").is_err());
        for _ in 0..5 {
            agents.set_visible(false);
            let _ = agents.pump(&mut wall, 0.0);
        }
        assert!(agents.is_idle());
        assert_eq!(agents.last_selected_item, None);
        assert_eq!(
            fs::read_to_string(&argv_log).unwrap(),
            log_while_hidden,
            "hidden window must not spawn manage view, events, or item detail reads"
        );

        // 3. Window becomes visible again: exactly ONE fresh `manage view --fresh` read, and
        //    `last_selected_item` re-arms for `task-2`.
        agents.set_visible(true);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.feed_state.lock().unwrap().observed_visible_gen == 1
                    && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                    && agents.feed_state.lock().unwrap().in_flight_reads == 0
                    && !agents.feed_state.lock().unwrap().model_reads_busy
            }),
            "restore timed out; argv=\n{}",
            fs::read_to_string(&argv_log).unwrap_or_default()
        );
        assert_eq!(
            agents.last_selected_item,
            Some((ItemKind::Task, "task-2".to_string()))
        );

        let log_after_restore = fs::read_to_string(&argv_log).unwrap();
        let delta = &log_after_restore[log_while_hidden.len()..];
        let view_reads: Vec<&str> = delta
            .lines()
            .filter(|l| l.contains("manage view"))
            .collect();
        let fresh_reads = view_reads
            .iter()
            .filter(|l| l.split_whitespace().any(|w| w == "--fresh"))
            .count();
        assert_eq!(
            view_reads.len(),
            1,
            "restoring visibility must perform exactly ONE manage view read; delta:\n{delta}"
        );
        assert_eq!(
            fresh_reads, 1,
            "visibility-restore read must pass --fresh; delta:\n{delta}"
        );

        // 4. Subsequent pumps and redundant `set_visible(true)` calls (e.g. focus changes or
        //    frame wakes while already visible) must NOT trigger additional reads.
        for _ in 0..10 {
            agents.set_visible(true);
            let _ = agents.pump(&mut wall, 0.0);
        }
        let log_after_wakes = fs::read_to_string(&argv_log).unwrap();
        let extra_views = log_after_wakes[log_after_restore.len()..]
            .lines()
            .filter(|l| l.contains("manage view"))
            .count();
        assert_eq!(
            extra_views, 0,
            "pumps while already visible must not issue extra manage view reads"
        );
        agents.shutdown();
    }

    /// Rapid visibility flapping never stacks concurrent reads or leaks `events` followers, and
    /// closing the Fleet panel while hidden keeps the wall idle on restore with zero spawns.
    #[test]
    fn visibility_flapping_and_panel_close_while_hidden_never_stack_or_leak() {
        let scratch = Scratch::new("vis-flap");
        let stub = scratch.0.join("agent");
        let view_json = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");
        let events_pids = scratch.0.join("events.pids");
        let view_gate = scratch.0.join("view.gate");
        let view_entered = scratch.0.join("view.entered");

        struct GateGuard(PathBuf);
        impl Drop for GateGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _gate_guard = GateGuard(view_gate.clone());

        fs::write(
            &view_json,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "host-a",
                "tasks_host": "host-a",
                "hosts": [{
                    "host": "host-a",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": []
                }],
                "tasks": [],
                "decisions": []
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();
        fs::write(&events_pids, "").unwrap();
        fs::write(&view_gate, "hold").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     printf '1\\n' >> '{entered}'\n\
                     while [ -f '{gate}' ]; do sleep 0.01; done\n\
                     cat '{vf}' ;;\n\
                   events)\n\
                     printf '%s\\n' \"$$\" >> '{pids}'\n\
                     exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                entered = view_entered.display(),
                gate = view_gate.display(),
                vf = view_json.display(),
                pids = events_pids.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Open Tasks tab while gated so the initial read is actively in flight.
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            view_entered.exists()
        }));

        // 2. Rapidly flap visibility `false -> true -> false -> true -> false -> true` while the
        //    read is gated.
        for _ in 0..3 {
            agents.set_visible(false);
            let _ = agents.pump(&mut wall, 0.0);
            agents.set_visible(true);
            let _ = agents.pump(&mut wall, 0.0);
        }
        let expected_gen = agents.visible_gen;
        assert_eq!(expected_gen, 3);

        // Release the gate and wait for the worker to settle at the latest `visible_gen`.
        let _ = fs::remove_file(&view_gate);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().observed_visible_gen == expected_gen
                && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));

        let log_after_flap = fs::read_to_string(&argv_log).unwrap();
        let last_view = log_after_flap
            .lines()
            .rev()
            .find(|l| l.contains("manage view"))
            .expect("at least one manage view after flap");
        assert!(
            last_view.split_whitespace().any(|w| w == "--fresh"),
            "final read after visibility flap must be --fresh; got: {last_view}"
        );

        // 3. Hide, wait for idle, verify EVERY prior `events` follower PID has exited (zero leaks).
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        #[cfg(unix)]
        {
            let pids: Vec<i32> = fs::read_to_string(&events_pids)
                .unwrap()
                .lines()
                .filter_map(|l| l.trim().parse::<i32>().ok())
                .collect();
            assert!(
                !pids.is_empty(),
                "expected at least one recorded events pid"
            );
            for pid in pids {
                assert!(
                    wait_until(STUB_WAIT, || {
                        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
                        unsafe { libc::kill(pid, 0) != 0 }
                    }),
                    "events follower pid {pid} leaked after hiding"
                );
            }
        }

        // 4. Close the Fleet panel while hidden, then restore visibility: wall must stay idle
        //    with ZERO new `manage view` or `events` spawns.
        let log_before_close_restore = fs::read_to_string(&argv_log).unwrap();
        assert!(!wall.run("wall.fleet.close").is_err());
        let _ = agents.pump(&mut wall, 0.0);
        agents.set_visible(true);
        let next_gen = agents.visible_gen;
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().observed_visible_gen == next_gen
        }));
        assert!(agents.is_idle());
        assert_eq!(
            fs::read_to_string(&argv_log).unwrap(),
            log_before_close_restore,
            "restoring visibility after closing the panel while hidden must spawn zero processes"
        );
        agents.shutdown();
    }

    /// While the window is hidden:
    /// - `wallctl` fleet action verbs still run on demand and return their real outcome, leaving
    ///   zero background processes behind.
    /// - A mutation already running when the window hides finishes undisturbed.
    /// - Prior `wall.attach` / `wall.bus` calls from while visible do NOT keep `agent events`
    ///   running after hiding; and a `wall.bus` invoked while hidden fetches one agents-only
    ///   snapshot and then lapses back to zero processes.
    /// - Becoming visible while a hidden `wall.bus` is in flight issues a `--fresh` read of all
    ///   wanted slices.
    #[test]
    fn hidden_window_keeps_wallctl_actions_and_bus_requested_alive() {
        let scratch = Scratch::new("vis-nonpixel");
        let stub = scratch.0.join("agent");
        let view_json = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");
        let claim_gate = scratch.0.join("claim.gate");
        let claim_entered = scratch.0.join("claim.entered");
        let view_gate = scratch.0.join("view.gate");
        let view_entered = scratch.0.join("view.entered");

        struct GateGuard(PathBuf);
        impl Drop for GateGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _claim_guard = GateGuard(claim_gate.clone());
        let _view_guard = GateGuard(view_gate.clone());

        fs::write(
            &view_json,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "host-a",
                "tasks_host": "host-a",
                "hosts": [{
                    "host": "host-a",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "worker",
                        "backend": "claude",
                        "session": "worker",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": false,
                        "status": "idle"
                    }]
                }],
                "tasks": [{
                    "id": "task-open",
                    "title": "Claimable task",
                    "state": "open",
                    "priority": 1,
                    "source": "repo",
                    "updated_at": "2026-12-05T08:55:00Z"
                }],
                "decisions": []
            })
            .to_string(),
        )
        .unwrap();
        fs::write(&events, "").unwrap();
        fs::write(&argv_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage)\n\
                     if [ -f '{vgate}' ]; then\n\
                       printf '1\\n' > '{ventered}'\n\
                       while [ -f '{vgate}' ]; do sleep 0.01; done\n\
                     fi\n\
                     cat '{vf}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                   task)\n\
                     if [ -f '{gate}' ]; then\n\
                       printf '1\\n' > '{entered}'\n\
                       while [ -f '{gate}' ]; do sleep 0.01; done\n\
                     fi\n\
                     printf 'claimed task-open\\n' ;;\n\
                 esac\n",
                log = argv_log.display(),
                vgate = view_gate.display(),
                ventered = view_entered.display(),
                vf = view_json.display(),
                events = events.display(),
                gate = claim_gate.display(),
                entered = claim_entered.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Open Tasks tab, hide, wait for idle, then run a `wallctl` action while hidden.
        assert!(!wall.run("wall.fleet.open tasks").is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));

        let reply = agents.run_control_verb_blocking(&mut wall, "wall.task.claim task-open");
        assert!(
            !reply.is_err(),
            "wallctl action while hidden must succeed; got: {reply:?}"
        );
        assert!(
            agents.is_idle(),
            "on-demand wallctl action while hidden must leave zero background processes"
        );

        // 2. Start a gated mutation while visible, hide while it is running, verify feed stops
        //    and the mutation finishes cleanly once unblocked.
        agents.set_visible(true);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        fs::write(&claim_gate, "hold").unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
        let lookup = wall_core::wall::screen_lookup(|_| None);
        agents.run_control_verb_with_screens(
            &mut wall,
            "wall.task.claim task-open",
            &lookup,
            move |r| {
                let _ = tx.send(r);
            },
        );
        assert!(wait_until(STUB_WAIT, || claim_entered.exists()));
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        let _ = fs::remove_file(&claim_gate);
        let inflight_reply = rx
            .recv_timeout(STUB_WAIT)
            .expect("in-flight mutation must deliver reply after hiding");
        assert!(
            !inflight_reply.is_err(),
            "in-flight mutation must succeed across hide; got: {inflight_reply:?}"
        );

        // 3. MED 4: A prior `wall.attach` / `wall.bus` from while visible must NOT pin `agent
        //    events` alive after hiding.
        agents.set_visible(true);
        let _ = agents.run_verb(&mut wall, "wall.bus");
        let _ = agents.run_verb(&mut wall, "wall.attach worker@host-a");
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.is_idle()
            }),
            "past wall.bus/wall.attach from while visible must not keep the feed alive when hidden"
        );

        // 4. A `wall.bus` invoked while hidden fetches one agents-only snapshot (no pixel slices)
        //    and then lapses back to zero processes once answered.
        let log_before_hidden_bus = fs::read_to_string(&argv_log).unwrap();
        let _ = agents.run_control_verb_blocking(&mut wall, "wall.bus");
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let cur = fs::read_to_string(&argv_log).unwrap_or_default();
                cur[log_before_hidden_bus.len()..].contains("manage view") && agents.is_idle()
            }),
            "hidden wall.bus must fetch one agents-only snapshot and lapse back to idle; argv=\n{}",
            fs::read_to_string(&argv_log).unwrap_or_default()
        );
        let hidden_bus_delta =
            &fs::read_to_string(&argv_log).unwrap()[log_before_hidden_bus.len()..];
        assert!(
            !hidden_bus_delta.contains("tasks") && !hidden_bus_delta.contains("decisions"),
            "hidden wall.bus must not request pixel-only work slices:\n{hidden_bus_delta}"
        );

        // 5. Restoring visibility while a hidden `wall.bus` read is still in flight upgrades the
        //    restored pixel slices to `--fresh`.
        fs::write(&view_gate, "hold").unwrap();
        let _ = fs::remove_file(&view_entered);
        agents.request_bus();
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            view_entered.exists()
        }));
        let log_before_bus_restore = fs::read_to_string(&argv_log).unwrap();
        agents.set_visible(true);
        let restore_gen = agents.visible_gen;
        let _ = agents.pump(&mut wall, 0.0);
        let _ = fs::remove_file(&view_gate);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().observed_visible_gen == restore_gen
                && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
                && !agents.feed_state.lock().unwrap().model_reads_busy
        }));
        let log_after_bus_restore = fs::read_to_string(&argv_log).unwrap();
        let delta = &log_after_bus_restore[log_before_bus_restore.len()..];
        let view_reads: Vec<&str> = delta
            .lines()
            .filter(|l| l.contains("manage view"))
            .collect();
        assert_eq!(
            view_reads.len(),
            1,
            "restoring visibility during an in-flight hidden bus read must issue ONE follow-up view read; delta:\n{delta}"
        );
        assert!(
            view_reads[0].split_whitespace().any(|w| w == "--fresh"),
            "visibility-restore read must pass --fresh; got: {}",
            view_reads[0]
        );
        agents.shutdown();
    }

    /// HIGH 1 + LOW 5:
    /// - Opening an Agent View while hidden (when `AgentViews` already has cached sessions)
    ///   defers `ReadSession` rather than dropping it; while hidden zero transcript reads run and
    ///   the view stays `loading`, and on restore the deferred read executes, `loading` clears,
    ///   events populate, and live follow starts.
    /// - A `WorkerCmd::FollowSession` already queued in `WorkerControl` when hiding is dropped
    ///   by the worker (`!active_want_sessions`) so no follower starts while hidden.
    /// - Opening and closing an Agent View while hidden drops its deferred read so restore runs
    ///   zero transcript reads for the closed view.
    #[test]
    fn agent_view_opened_while_hidden_defers_read_and_clears_loading_on_restore() {
        let scratch = Scratch::new("vis-agent-view");
        let stub = scratch.0.join("agent");
        let view_json = scratch.0.join("view.json");
        let transcript_page = scratch.0.join("page.jsonl");
        let follow_extra = scratch.0.join("follow.jsonl");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        let transcript_file = scratch.0.join("sess-1.jsonl");
        fs::write(&transcript_file, "").unwrap();
        let transcript_path = transcript_file.to_string_lossy().into_owned();

        fs::write(
            &view_json,
            serde_json::json!({
                "at": "2026-12-05T09:00:00Z",
                "host": "host-a",
                "tasks_host": "host-a",
                "hosts": [{
                    "host": "host-a",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents", "sessions"],
                    "agents": [{
                        "name": "coder",
                        "backend": "claude",
                        "harness": "claude",
                        "session": "coder",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle",
                        "session_id": "sess-1",
                        "transcript": transcript_path,
                        "cwd": "/tmp/proj"
                    }],
                    "sessions": [{
                        "session_id": "sess-1",
                        "harness": "claude",
                        "path": transcript_path,
                        "size": 128,
                        "mtime": "2026-12-05T08:59:00Z",
                        "cwd": "/tmp/proj",
                        "project": "repo",
                        "title": "Deferred read test",
                        "status": "idle",
                        "agent": "coder"
                    }]
                }],
                "tasks": [],
                "decisions": []
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &transcript_page,
            format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "session",
                    "session_id": "sess-1",
                    "harness": "claude",
                    "cwd": "/tmp/proj",
                    "title": "Deferred read test",
                    "status": "idle"
                }),
                serde_json::json!({
                    "type": "event",
                    "op": "add",
                    "id": "ev-1",
                    "seq": 1,
                    "at": 100,
                    "line": 1,
                    "ts": "2026-12-05T08:59:00Z",
                    "turn": { "id": "t1", "index": 1 },
                    "kind": "prompt",
                    "prompt": { "origin": "human", "text": "hello from deferred read" }
                })
            ),
        )
        .unwrap();
        fs::write(&follow_extra, "").unwrap();
        fs::write(&events, "").unwrap();
        fs::write(&argv_log, "").unwrap();

        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{vf}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                   transcript)\n\
                     mode=\"window\"\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --follow) mode=\"follow\" ;; esac; shift; done\n\
                     if [ \"$mode\" = \"follow\" ]; then\n\
                       exec tail -n +1 -f '{follow}'\n\
                     else\n\
                       cat '{page}'\n\
                     fi ;;\n\
                 esac\n",
                log = argv_log.display(),
                vf = view_json.display(),
                events = events.display(),
                follow = follow_extra.display(),
                page = transcript_page.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
        let _ = wall.drain_effects();
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

        // 1. Open and close once while visible so `AgentViews` has `feed_ready == true` and
        //    cached `sess-1` (matching a real running wall whose Agent View was opened earlier).
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder open")
            .is_err());
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents
                .describe(&wall, "gx-coder")
                .is_some_and(|d| !d.loading && !d.rows.is_empty())
        }));
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder close")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);

        // 2. Hide the wall and wait for zero processes.
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));

        // 3. LOW 5: Even if a `FollowSession` was queued just as the hide happened, the worker
        //    must drop it while `!active_want_sessions` instead of spawning a follower.
        let log_before_hidden_open = fs::read_to_string(&argv_log).unwrap();
        {
            let (lock, cvar) = &*agents.control;
            let mut ctrl = lock.lock().unwrap();
            ctrl.commands.push_back(WorkerCmd::FollowSession {
                session_id: "sess-1".to_string(),
                from_byte: None,
            });
            cvar.notify_one();
        }
        assert!(wait_until(STUB_WAIT, || {
            agents.control.0.lock().unwrap().commands.is_empty()
        }));
        assert!(
            agents.is_idle(),
            "queued FollowSession while hidden must not start a transcript follower"
        );
        assert_eq!(
            fs::read_to_string(&argv_log).unwrap(),
            log_before_hidden_open,
            "dropped FollowSession must not spawn `agent transcript --follow` while hidden"
        );

        // 4. HIGH 1: Open the Agent View while hidden (`ensure_stream` sets `loading = true` and
        //    emits `ReadSession`). Must stay idle with zero transcript calls while hidden, then
        //    flush the deferred read on restore so `loading` clears and live follow starts.
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder open")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);
        assert!(agents.is_idle());
        assert_eq!(
            fs::read_to_string(&argv_log).unwrap(),
            log_before_hidden_open,
            "opening an Agent View while hidden must defer ReadSession, not spawn while hidden"
        );
        let hidden_desc = agents
            .describe(&wall, "gx-coder")
            .expect("open view descriptor while hidden");
        assert!(
            hidden_desc.loading,
            "stream should remain loading while hidden"
        );

        agents.set_visible(true);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let ready = agents
                    .describe(&wall, "gx-coder")
                    .is_some_and(|d| !d.loading && !d.rows.is_empty());
                let following = agents.followers.lock().unwrap().contains_key("sess-1");
                ready && following
            }),
            "restoring visibility must flush the deferred ReadSession, clear loading, and start follow; desc={:?}",
            agents.describe(&wall, "gx-coder")
        );

        // 5. Closing a view that was opened while hidden must drop its deferred read so restore
        //    spawns zero transcript reads for the closed view.
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder close")
            .is_err());
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }));
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder open")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);
        assert!(!agents
            .run_verb(&mut wall, "wall.agent gx-coder close")
            .is_err());
        let _ = agents.pump(&mut wall, 0.0);
        let log_before_closed_restore = fs::read_to_string(&argv_log).unwrap();
        agents.set_visible(true);
        let next_gen = agents.visible_gen;
        let _ = agents.pump(&mut wall, 0.0);
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().observed_visible_gen == next_gen
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }));
        let closed_delta =
            &fs::read_to_string(&argv_log).unwrap()[log_before_closed_restore.len()..];
        assert!(
            !closed_delta.contains("transcript"),
            "closing a view while hidden must drop its deferred ReadSession:\n{closed_delta}"
        );
        agents.shutdown();
    }
}
