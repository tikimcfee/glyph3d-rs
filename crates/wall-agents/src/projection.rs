//! Projecting `agent-manager-core`'s model and views onto the wall: the bus snapshot,
//! agent offers, the Fleet panel's data, tasks, decisions and work.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use agent_feed::{
    human_age, human_bytes, human_tokens, local_host_of, manager_agent_offers,
    manager_cleanup_confirm, manager_data, manager_history, manager_task_offers, manager_usage,
    task_cancel_confirm, DecisionDetail, DecisionRow, FleetAgent, FleetSnapshot, Local,
    ManagerOffer, SessionInfo, Slice, TaskDetail, TaskRow, Utc, View,
};
use wall_core::agent_view::AgentSession;
use wall_core::bus::{AgentRecord, AgentsSnapshot, BusHostStatus, HostUnreachable};
use wall_core::config::AgentSide;
use wall_core::fleet::{
    AgentOffers, FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote,
    FleetDecisionOption, FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData,
    FleetSessionRow, FleetTab, FleetTask, FleetTaskArtifact, FleetTaskDetail, FleetTaskNote,
    FleetTaskRef, FleetUsageLevel, FleetUsageLine, FleetWork, OfferState, TaskOffers,
};
use wall_core::sidebar::BusStale;

pub(super) fn agent_side_str(side: AgentSide) -> &'static str {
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
        ended_at: a.ended_at.clone(),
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
        host_reachable: a.host_reachable,
        host_error: a.host_error.clone(),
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

pub(super) fn fleet_snapshot_to_bus(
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
        hosts: snap
            .hosts
            .iter()
            .map(|h| BusHostStatus {
                host: h.host.clone(),
                reachable: h.reachable,
                error: h.error.clone(),
            })
            .collect(),
        unreachable_hosts: snap
            .unreachable_hosts
            .iter()
            .map(|u| HostUnreachable {
                host: u.host.clone(),
                error: u.error.clone(),
            })
            .collect(),
        work,
    }
}

/// The outage mark for a fleet last known current at `at`.
pub(super) fn bus_stale_at(at: std::time::SystemTime) -> BusStale {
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

pub(super) fn session_info_to_agent_session(info: &SessionInfo) -> Option<AgentSession> {
    serde_json::to_value(info)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}
