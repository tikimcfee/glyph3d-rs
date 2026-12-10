//! Projecting the bus's canonical fleet view (`agent_wire::ManageView`, held by
//! `agent-manager-core`'s model) straight onto the wall: the bus snapshot, Agent View sessions,
//! agent offers, the Fleet panel's data, tasks, decisions and work. Every fact is the bus's;
//! this only reshapes it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use agent_manager_core::commands::{
    agent_offers as manager_agent_offers, cleanup_confirm as manager_cleanup_confirm,
    task_cancel_confirm, task_offers as manager_task_offers, Offer as ManagerOffer,
};
use agent_manager_core::{
    data as manager_data, history as manager_history, human_age, human_bytes, human_tokens,
    usage as manager_usage, AgentRow, DecisionDetail, DecisionRow, SessionRow, Slice, TaskDetail,
    TaskRow, View,
};
use chrono::{DateTime, Local, Utc};
use wall_core::agent_view::{AgentSession, ParentSessionMeta, WorkgroupMeta};
use wall_core::agent_views::AgentStreamFrame;
use wall_core::bus::{AgentRecord, AgentsSnapshot, BusHostStatus, HostUnreachable};
use wall_core::config::AgentSide;
use wall_core::fleet::{
    AgentOffers, FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote,
    FleetDecisionOption, FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData,
    FleetSessionRow, FleetTab, FleetTask, FleetTaskArtifact, FleetTaskDetail, FleetTaskNote,
    FleetTaskRef, FleetUsageLevel, FleetUsageLine, FleetWork, OfferState, TaskOffers,
};
use wall_core::practice::{
    FleetPractice, PracticeAgentStatus, PracticeBaseline, PracticeChangelogEntry, PracticeCommit,
    PracticeFrictionCite, PracticeHostStatus, PracticeItem, PracticeProposal, PracticeProposalNote,
    PracticeRenderedSet, PracticeRubbing,
};
use wall_core::sidebar::BusStale;

use crate::hosts::HostFilter;

pub(super) fn agent_side_str(side: AgentSide) -> &'static str {
    match side {
        AgentSide::Right => "right",
        AgentSide::Left => "left",
        AgentSide::Top => "top",
        AgentSide::Bottom => "bottom",
    }
}

fn opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn rfc3339_ms(s: &str) -> Option<u64> {
    let t = DateTime::parse_from_rfc3339(s).ok()?;
    u64::try_from(t.timestamp_millis()).ok()
}

/// The bus's name for this machine in `view` (`View::host`, else its local host row).
pub(crate) fn local_host_of(view: &View) -> &str {
    if !view.host.is_empty() {
        return view.host.as_str();
    }
    view.hosts
        .get(agent_manager_core::local_index(view))
        .map_or("", |h| h.host.as_str())
}

fn agent_record(
    a: &AgentRow,
    host: &str,
    data_dir: &str,
    reachable: bool,
    host_error: &str,
    offers: Option<AgentOffers>,
) -> AgentRecord {
    AgentRecord {
        name: a.name.clone(),
        host: opt(host),
        parent: a.parent.clone(),
        backend: a.backend.clone(),
        model: opt(&a.model),
        session: a.session.clone(),
        namespace: opt(&a.namespace),
        data_dir: data_dir.to_string(),
        cwd: opt(&a.cwd),
        created_at: a.created_at.clone(),
        ended_at: a.ended_at.clone(),
        live: a.live,
        attached: a.attached,
        status: opt(&a.status),
        end_reason: opt(&a.end_reason),
        event: opt(&a.event),
        detail: opt(&a.detail),
        tool: opt(&a.tool),
        tool_input: opt(&a.tool_input),
        // When the status was reported, else since when the agent has been in it.
        status_at: opt(&a.status_at).or_else(|| opt(&a.since)),
        session_id: opt(&a.session_id),
        transcript: opt(&a.transcript),
        harness: opt(&a.harness),
        transcript_size: u64::try_from(a.transcript_size).ok().filter(|&n| n > 0),
        transcript_mtime: rfc3339_ms(&a.transcript_mtime),
        host_reachable: reachable,
        host_error: (!reachable).then(|| opt(host_error)).flatten(),
        offers,
    }
}

/// Project the bus's view onto the wall's [`AgentsSnapshot`] for the hosts `filter` keeps:
/// agents oldest first (then by name and host), with their offers. `gen` and `work` are the
/// caller's.
pub(crate) fn view_to_bus_snapshot(
    view: &View,
    filter: &HostFilter,
    offers: &HashMap<(String, String), AgentOffers>,
) -> AgentsSnapshot {
    let local_host = local_host_of(view);
    let mut agents = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut hosts = Vec::new();
    let mut unreachable_hosts = Vec::new();
    for hv in &view.hosts {
        if !filter.includes(&hv.host, local_host) {
            continue;
        }
        if !hv.host.is_empty() {
            hosts.push(BusHostStatus {
                host: hv.host.clone(),
                reachable: hv.reachable,
                error: opt(&hv.error),
            });
        }
        if !hv.reachable {
            unreachable_hosts.push(HostUnreachable {
                host: hv.host.clone(),
                error: opt(&hv.error),
            });
        }
        if !hv.data.dir.is_empty() && !dirs.contains(&hv.data.dir) {
            dirs.push(hv.data.dir.clone());
        }
        for a in hv.agents.iter().filter(|a| !a.name.is_empty()) {
            let key = (hv.host.clone(), a.name.clone());
            agents.push(agent_record(
                a,
                &hv.host,
                &hv.data.dir,
                hv.reachable,
                &hv.error,
                offers.get(&key).cloned(),
            ));
        }
    }
    let created = |a: &AgentRecord| {
        DateTime::parse_from_rfc3339(&a.created_at)
            .map(|t| t.timestamp_nanos_opt().unwrap_or(i64::MAX))
            .unwrap_or(i64::MIN)
    };
    agents.sort_by(|x, y| {
        created(x)
            .cmp(&created(y))
            .then_with(|| x.name.cmp(&y.name))
            .then_with(|| x.host.cmp(&y.host))
    });
    dirs.sort();
    hosts.sort_by(|a, b| a.host.cmp(&b.host));
    unreachable_hosts.sort_by(|a, b| a.host.cmp(&b.host));
    AgentsSnapshot {
        gen: 0,
        host: opt(local_host),
        dirs,
        agents,
        hosts,
        unreachable_hosts,
        work: FleetWork::default(),
    }
}

fn session_row_to_agent_session(row: &SessionRow, host: &str) -> AgentSession {
    AgentSession {
        session_id: row.session_id.clone(),
        harness: row.harness.clone(),
        path: row.path.clone(),
        size: u64::try_from(row.size).unwrap_or(0),
        mtime: row.mtime.clone(),
        cwd: opt(&row.cwd),
        project: opt(&row.project),
        title: opt(&row.title),
        agent_name: None,
        model: opt(&row.model),
        workgroup: (!row.agent.is_empty()).then(|| WorkgroupMeta {
            name: row.agent.clone(),
            parent: None,
            store: None,
            host: opt(host),
        }),
        status: row.status.clone(),
        end_reason: opt(&row.end_reason),
        status_at: None,
        parent_session: (!row.parent_session.is_empty()).then(|| ParentSessionMeta {
            session_id: row.parent_session.clone(),
            tool_id: None,
        }),
        continued_in: None,
    }
}

fn opt_time(t: &agent_wire::Time) -> Option<String> {
    opt(&t.format_or_empty())
}

/// A transcript's session metadata as the bus serves it (path-free, scrubbed) as an Agent
/// View session.
pub(crate) fn transcript_session(s: &agent_wire::TranscriptSession) -> AgentSession {
    AgentSession {
        session_id: s.session_id.clone(),
        harness: s.harness.clone(),
        path: String::new(),
        size: u64::try_from(s.size).unwrap_or(0),
        mtime: s.mtime.format_or_empty(),
        cwd: None,
        project: opt(&s.project),
        title: opt(&s.title),
        agent_name: opt(&s.agent_name),
        model: opt(&s.model),
        workgroup: None,
        status: s.status.clone(),
        end_reason: opt(&s.end_reason),
        status_at: opt_time(&s.status_at),
        parent_session: s.parent_session.as_ref().map(|p| ParentSessionMeta {
            session_id: p.session_id.clone(),
            tool_id: opt(&p.tool_id),
        }),
        continued_in: opt(&s.continued_in),
    }
}

/// The bus's transcript events as Agent View frames; an event the view can't read is logged and
/// skipped (one bad event must not blank a page).
pub(crate) fn event_frames<'a>(
    events: impl IntoIterator<Item = &'a serde_json::Value>,
    ctx: &str,
) -> Vec<AgentStreamFrame> {
    events
        .into_iter()
        .filter_map(|e| match AgentStreamFrame::from_event_value(e, ctx) {
            Ok(f) => Some(f),
            Err(err) => {
                log::warn!("{err}");
                None
            }
        })
        .collect()
}

/// This host's tracked sessions in `view` as Agent View sessions, in the bus's order.
pub(crate) fn local_sessions(view: &View) -> Vec<AgentSession> {
    let Some(local) = view.hosts.get(agent_manager_core::local_index(view)) else {
        return Vec::new();
    };
    local
        .sessions
        .iter()
        .filter(|s| !s.untracked)
        .map(|s| session_row_to_agent_session(s, &local.host))
        .collect()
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

/// The practice store view, from the host that serves it (`HostView.practice`), with every
/// host's practice versions beside it. `None` when no host serves one.
/// Every host's roster from the bus's `roster` slice, as the new-agent form reads it. The
/// suggested names come from the agents each host lists now, by rmuxai's naming rule
/// (`suggest_agent_name`), so they follow the agents without a roster event.
pub(crate) fn project_roster(view: &View) -> Vec<wall_core::new_agent::RosterHost> {
    use wall_core::new_agent::{RosterHost, RosterModel, RosterPick, SpawnDefault};
    view.hosts
        .iter()
        .filter_map(|h| {
            let r = h.roster.as_ref()?;
            let taken: Vec<&str> = h.agents.iter().map(|a| a.name.as_str()).collect();
            Some(RosterHost {
                host: h.host.clone(),
                reachable: h.reachable,
                harnesses: r.harnesses.clone(),
                models: r
                    .entries
                    .iter()
                    .map(|e| RosterModel {
                        harness: e.harness.clone(),
                        model: e.model.clone(),
                        effort: e.effort.clone().unwrap_or_default(),
                        available: e.available,
                        unavailable: e.unavailable.clone().unwrap_or_default(),
                    })
                    .collect(),
                defaults: r
                    .defaults
                    .iter()
                    .map(|(harness, d)| {
                        (
                            harness.clone(),
                            SpawnDefault {
                                model: d.model.clone().unwrap_or_default(),
                                effort: d.effort.clone().unwrap_or_default(),
                            },
                        )
                    })
                    .collect(),
                suggested_names: r
                    .harnesses
                    .iter()
                    .map(|harness| {
                        (
                            harness.clone(),
                            agent_manager_core::suggest_agent_name(harness, &taken),
                        )
                    })
                    .collect(),
                recommended: r.recommended.as_ref().map(|p| RosterPick {
                    harness: p.harness.clone(),
                    model: p.model.clone().unwrap_or_default(),
                }),
            })
        })
        .collect()
}

pub(crate) fn project_practice(view: &View) -> Option<FleetPractice> {
    let store = view.hosts.iter().find(|h| h.practice.is_some())?;
    let p = store.practice.as_ref()?;
    Some(FleetPractice {
        store_host: store.host.clone(),
        store_id: p.store_id.clone(),
        head: p.head.clone(),
        proposals_seq: p.proposals_seq,
        published_ver: p.published_ver,
        published_rev: p.published_rev.clone(),
        unpublished: p
            .unpublished
            .iter()
            .map(|c| PracticeCommit {
                sha: c.sha.clone(),
                by: c.by.clone(),
                at: c.at.clone(),
                subject: c.subject.clone(),
            })
            .collect(),
        editable: p.editable,
        budget_bytes: p.budget_bytes,
        rendered: p
            .rendered
            .iter()
            .map(|r| PracticeRenderedSet {
                set: r.set.clone(),
                harness: r.harness.clone(),
                bytes: r.bytes,
            })
            .collect(),
        items: p
            .items
            .iter()
            .map(|i| PracticeItem {
                path: i.path.clone(),
                kind: i.kind.clone(),
                title: i.title.clone(),
                scopes: i.scopes.clone(),
                harnesses: i.harnesses.clone(),
                priority: i.priority,
                summary: i.summary.clone(),
                bytes: i.bytes,
                rendered_bytes: i.rendered_bytes,
                content: i.content.clone(),
                blob: i.blob.clone(),
                boundary: i.boundary,
                changed_since_baseline: i.changed_since_baseline,
                editable: i.editable,
            })
            .collect(),
        changelog: p
            .changelog
            .iter()
            .map(|e| PracticeChangelogEntry {
                heading: e.heading.clone(),
                version: e.version.clone(),
                date: e.date.clone(),
                what: e.what.clone(),
                why: e.why.clone(),
                hypothesis: e.hypothesis.clone(),
                measure: e.measure.clone(),
                result: e.result.clone(),
                measure_open: e.measure_open,
                body: e.body.clone(),
            })
            .collect(),
        baseline: PracticeBaseline {
            tag: p.baseline.tag.clone(),
            rev: p.baseline.rev.clone(),
            changed_boundary_paths: p.baseline.changed_boundary_paths.clone(),
        },
        proposals: p
            .proposals
            .iter()
            .map(|pr| PracticeProposal {
                id: pr.id,
                status: pr.status.clone(),
                path: pr.path.clone(),
                what: pr.what.clone(),
                why: pr.why.clone(),
                patch: pr.patch.clone(),
                base_blob: pr.base_blob.clone(),
                proposed_by: pr.proposed_by.clone(),
                created_at: pr.created_at.clone(),
                loosens_boundary_candidate: pr.loosens_boundary_candidate,
                notes: pr
                    .notes
                    .iter()
                    .map(|n| PracticeProposalNote {
                        by: n.by.clone(),
                        at: n.at.clone(),
                        kind: n.kind.clone(),
                        text: n.text.clone(),
                    })
                    .collect(),
                commit: pr.commit.clone(),
            })
            .collect(),
        rubbing: p
            .rubbing
            .iter()
            .map(|r| PracticeRubbing {
                path: r.path.clone(),
                open: r.open,
                items: r
                    .items
                    .iter()
                    .map(|f| PracticeFrictionCite {
                        id: f.id,
                        host: f.host.clone(),
                        summary: f.summary.clone(),
                        status: f.status.clone(),
                        votes: f.votes,
                    })
                    .collect(),
            })
            .collect(),
        hosts: view
            .hosts
            .iter()
            .map(|h| PracticeHostStatus {
                host: h.host.clone(),
                reachable: h.reachable,
                active_ver: h.practice_ver,
                applied_ver: h.practice_applied_ver,
                drift: h.practice_drift,
            })
            .collect(),
        agents: view
            .hosts
            .iter()
            .flat_map(|h| {
                h.agents
                    .iter()
                    .filter(|a| a.live)
                    .map(move |a| PracticeAgentStatus {
                        host: h.host.clone(),
                        name: a.name.clone(),
                        ver: a.practice_ver,
                        stale: a.practice_stale,
                    })
            })
            .collect(),
        // The worker's, set where the snapshot is published.
        read_error: String::new(),
    })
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
            FleetTab::Practice => loaded_slices.contains(&Slice::Practice),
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
        roster: loaded_slices
            .contains(&Slice::Roster)
            .then(|| project_roster(view)),
        practice: if loaded_slices.contains(&Slice::Practice) {
            project_practice(view)
        } else {
            None
        },
        history,
        data,
        data_local_host: local_host,
        usage,
        unavailable_tabs: Vec::new(),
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
