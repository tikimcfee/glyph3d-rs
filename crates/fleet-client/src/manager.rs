//! Shared Agent Manager state, `agent-manager-core` row projection, and destructive confirmations.
//!
//! Zero bus I/O, zero terminal-crate dependencies, and zero UI layout here: callers supply an
//! [`agent_manager_core::View`] (owned by [`crate::Fleet`]) and plain-data [`TerminalSummary`]
//! records, and this module projects them into filtered rows and explicit confirmation dialogs.

use std::collections::BTreeSet;

use agent_manager_core::{agents, sessions, SessionState, View};
use jiff::Timestamp;

/// Active tab of the Agent Manager view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ManagerTab {
    Agents,
    Sessions,
    Terminals,
}

/// Status filter applied on the [`ManagerTab::Agents`] tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentFilter {
    All,
    Ended,
    Idle,
    Active,
}

/// Destructive manager action requiring explicit confirmation before execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagerAction {
    CleanupAgent {
        host: String,
        name: String,
    },
    CleanupEnded {
        targets: Vec<(String, String)>,
    },
    UntrackLocalSessions {
        keys: Vec<String>,
        force: bool,
    },
    KillTerminal {
        host: String,
        ns: String,
        id: String,
    },
}

/// Confirmation dialog payload produced by [`ManagerState`] builders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagerConfirm {
    pub title: String,
    pub body: String,
    pub yes_label: String,
    pub action: ManagerAction,
}

/// Live agent counts within the active host filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentCounts {
    pub total: usize,
    pub ended: usize,
    pub idle: usize,
    pub active: usize,
}

/// Plain-data terminal summary passed into [`ManagerState`] so `fleet-client` stays independent of
/// `term-session`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSummary {
    pub host: String,
    pub ns: String,
    pub id: String,
    pub group_label: String,
    pub display_name: String,
    pub cols: u16,
    pub rows: u16,
    pub cwd: String,
    pub title: String,
    pub preview_line: String,
}

/// One projected agent row in the manager list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCardRow {
    pub host: String,
    pub name: String,
    pub display_name: String,
    pub status: String,
    pub status_badge: String,
    pub is_ended: bool,
    pub is_active: bool,
    pub can_revive: bool,
    pub can_resume: bool,
    pub backend_model: String,
    pub tokens_meta: String,
    pub detail_line: String,
    pub held: i64,
}

/// One projected session row in the manager list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCardRow {
    pub host: String,
    pub is_local: bool,
    pub key: String,
    pub state_badge: String,
    pub is_running: bool,
    pub is_untracked: bool,
    pub linked_agent: Option<String>,
    pub headline: String,
    pub meta_line: String,
    pub title_line: String,
}

/// One projected terminal row in the manager list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCardRow {
    pub host: String,
    pub ns: String,
    pub id: String,
    pub display_name: String,
    pub dims: String,
    pub subtitle: String,
    pub preview_line: String,
}

/// Flat row projected for any [`ManagerTab`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagerRow {
    Header(String),
    Note(String),
    Agent(AgentCardRow),
    Session(SessionCardRow),
    Terminal(TerminalCardRow),
}

/// Pure UI-agnostic controller state for the Agent Manager.
#[derive(Clone, Debug)]
pub struct ManagerState {
    pub tab: ManagerTab,
    /// `None` = all hosts; `Some(host)` = filter to that host.
    pub host_filter: Option<String>,
    pub agent_filter: AgentFilter,
    /// Canonical `agent-manager-core` session filter.
    pub session_filter: sessions::Filter,
    /// Pixel scroll offset down from the top (`0.0` = top).
    pub scroll_px: f32,
    /// Active destructive confirmation modal (if any).
    pub confirm: Option<ManagerConfirm>,
    /// Bumped whenever tab/filter changes so cached UI surfaces rebuild immediately.
    pub filter_ver: u64,
}

impl Default for ManagerState {
    fn default() -> Self {
        Self {
            tab: ManagerTab::Agents,
            host_filter: None,
            agent_filter: AgentFilter::All,
            session_filter: sessions::Filter::default(),
            scroll_px: 0.0,
            confirm: None,
            filter_ver: 1,
        }
    }
}

impl ManagerState {
    /// Increments [`Self::filter_ver`] (never returning to `0`).
    pub fn bump(&mut self) {
        self.filter_ver = self.filter_ver.wrapping_add(1).max(1);
    }

    /// Switches active tab, resetting scroll offset and dismissing any open confirmation.
    pub fn set_tab(&mut self, tab: ManagerTab) {
        if self.tab != tab {
            self.tab = tab;
            self.scroll_px = 0.0;
            self.confirm = None;
            self.bump();
        }
    }

    /// Sets the agent status filter and resets scroll position on change.
    pub fn set_agent_filter(&mut self, f: AgentFilter) {
        if self.agent_filter != f {
            self.agent_filter = f;
            self.scroll_px = 0.0;
            self.bump();
        }
    }

    /// Sets the session state filter and resets scroll position on change.
    pub fn set_session_state(&mut self, st: Option<SessionState>) {
        if self.session_filter.state != st {
            self.session_filter.state = st;
            self.scroll_px = 0.0;
            self.bump();
        }
    }

    /// Toggles the stale-only session filter.
    pub fn toggle_session_stale(&mut self) {
        self.session_filter.stale_only = !self.session_filter.stale_only;
        self.scroll_px = 0.0;
        self.bump();
    }

    /// Toggles showing untracked sessions.
    pub fn toggle_session_untracked(&mut self) {
        self.session_filter.show_untracked = !self.session_filter.show_untracked;
        self.scroll_px = 0.0;
        self.bump();
    }

    /// Returns `true` when `host` matches [`Self::host_filter`] (or no filter is active).
    #[must_use]
    pub fn host_matches(&self, host: &str) -> bool {
        self.host_filter
            .as_deref()
            .is_none_or(|want| want.eq_ignore_ascii_case(host))
    }

    /// Sorted distinct hosts present in `view` and `terminals`.
    #[must_use]
    pub fn available_hosts(&self, view: &View, terminals: &[TerminalSummary]) -> Vec<String> {
        let mut set = BTreeSet::new();
        for h in &view.hosts {
            if !h.host.is_empty() {
                set.insert(h.host.clone());
            }
        }
        for c in terminals {
            if !c.host.is_empty() {
                set.insert(c.host.clone());
            }
        }
        set.into_iter().collect()
    }

    /// Cycles [`Self::host_filter`] through `All -> hosts[0] -> ... -> All`.
    pub fn cycle_host(&mut self, view: &View, terminals: &[TerminalSummary]) {
        let hosts = self.available_hosts(view, terminals);
        if hosts.is_empty() {
            self.host_filter = None;
            self.scroll_px = 0.0;
            self.bump();
            return;
        }
        self.host_filter = match self.host_filter.as_deref() {
            None => Some(hosts[0].clone()),
            Some(cur) => match hosts.iter().position(|h| h.eq_ignore_ascii_case(cur)) {
                Some(idx) if idx + 1 < hosts.len() => Some(hosts[idx + 1].clone()),
                _ => None,
            },
        };
        self.scroll_px = 0.0;
        self.bump();
    }

    /// Counts live agents in `view` matching [`Self::host_filter`].
    #[must_use]
    pub fn agent_counts(&self, view: &View) -> AgentCounts {
        let mut c = AgentCounts::default();
        for h in &view.hosts {
            if !self.host_matches(&h.host) {
                continue;
            }
            for a in agents::live_agents(h) {
                c.total += 1;
                if a.status == "ended" {
                    c.ended += 1;
                } else if a.status == "idle" {
                    c.idle += 1;
                } else {
                    c.active += 1;
                }
            }
        }
        c
    }

    /// Counts tracked sessions in `view` matching [`Self::host_filter`].
    #[must_use]
    pub fn tracked_session_count(&self, view: &View) -> usize {
        view.hosts
            .iter()
            .filter(|h| self.host_matches(&h.host))
            .map(|h| h.sessions.iter().filter(|s| !s.untracked).count())
            .sum()
    }

    /// All recorded-but-ended agents (`live && status == "ended"`) on reachable hosts matching
    /// [`Self::host_filter`].
    #[must_use]
    pub fn ended_agents_in_scope(&self, view: &View) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for h in &view.hosts {
            if !h.reachable || !self.host_matches(&h.host) {
                continue;
            }
            for a in agents::live_agents(h) {
                if a.status == "ended" {
                    out.push((h.host.clone(), a.name.clone()));
                }
            }
        }
        out
    }

    /// Local-host idle/ended tracked sessions matching the current session and host filters.
    #[must_use]
    pub fn local_untrackable_idle_sessions(
        &self,
        view: &View,
        local_host: Option<&str>,
    ) -> Vec<String> {
        let mut filter = self.session_filter.clone();
        filter.host = self.host_filter.clone();
        let order = sessions::Order::default();
        let mut keys = Vec::new();
        for line in sessions::lines(view, &filter, &order) {
            let h = &view.hosts[line.host];
            let is_local = local_host.is_some_and(|l| l == h.host);
            let s = line.row(view);
            if is_local && !s.untracked && s.state != SessionState::Running {
                keys.push(s.key());
            }
        }
        keys
    }

    /// Projects the active tab into flat display rows plus a concise summary string.
    #[must_use]
    pub fn project_rows(
        &self,
        view: &View,
        local_host: Option<&str>,
        terminals: &[TerminalSummary],
    ) -> (Vec<ManagerRow>, String) {
        match self.tab {
            ManagerTab::Agents => self.project_agents(view),
            ManagerTab::Sessions => self.project_sessions(view, local_host),
            ManagerTab::Terminals => self.project_terminals(terminals),
        }
    }

    fn project_agents(&self, view: &View) -> (Vec<ManagerRow>, String) {
        let order = agents::Order::default();
        let lines = agents::lines(view, &order);
        let counts = self.agent_counts(view);
        let summary = format!(
            "{} live · {} ended · {} idle",
            counts.total, counts.ended, counts.idle
        );

        let mut rows = Vec::new();
        let mut cur_host_hdr: Option<(String, bool)> = None;

        for line in lines {
            match line {
                agents::AgentLine::Host { host: hi } => {
                    let h = &view.hosts[hi];
                    if !self.host_matches(&h.host) {
                        cur_host_hdr = None;
                        continue;
                    }
                    let live_n = agents::live_agents(h).count();
                    let ended_n = agents::live_agents(h)
                        .filter(|a| a.status == "ended")
                        .count();
                    let label = if !h.reachable {
                        format!("{} · OFFLINE", h.host.to_uppercase())
                    } else if ended_n > 0 {
                        format!(
                            "{} · {} AGENTS ({ended_n} ENDED)",
                            h.host.to_uppercase(),
                            live_n
                        )
                    } else {
                        format!("{} · {} AGENTS", h.host.to_uppercase(), live_n)
                    };
                    cur_host_hdr = Some((label, false));
                }
                agents::AgentLine::Note { host: hi, text } => {
                    let h = &view.hosts[hi];
                    if !self.host_matches(&h.host) || self.agent_filter != AgentFilter::All {
                        continue;
                    }
                    if let Some((hdr, emitted)) = cur_host_hdr.as_mut() {
                        if !*emitted {
                            rows.push(ManagerRow::Header(hdr.clone()));
                            *emitted = true;
                        }
                    }
                    rows.push(ManagerRow::Note(text));
                }
                agents::AgentLine::Agent {
                    host: hi,
                    agent: ai,
                    depth,
                } => {
                    let h = &view.hosts[hi];
                    if !self.host_matches(&h.host) {
                        continue;
                    }
                    let a = &h.agents[ai];
                    let is_ended = a.status == "ended";
                    let is_idle = a.status == "idle";
                    let is_active = !is_ended && !is_idle;
                    let keep = match self.agent_filter {
                        AgentFilter::All => true,
                        AgentFilter::Ended => is_ended,
                        AgentFilter::Idle => is_idle,
                        AgentFilter::Active => is_active,
                    };
                    if !keep {
                        continue;
                    }
                    if let Some((hdr, emitted)) = cur_host_hdr.as_mut() {
                        if !*emitted {
                            rows.push(ManagerRow::Header(hdr.clone()));
                            *emitted = true;
                        }
                    }
                    let c = agents::cells(view, hi, ai, depth);
                    let status_badge = match a.status.as_str() {
                        "processing" => "RUN".to_owned(),
                        "waiting" => "WAIT".to_owned(),
                        "idle" => "IDLE".to_owned(),
                        "ended" => "ENDED".to_owned(),
                        other => other.to_ascii_uppercase(),
                    };
                    let backend_model = match (c.backend.is_empty(), c.model.is_empty()) {
                        (false, false) => format!("{} · {}", c.backend, c.model),
                        (false, true) => c.backend.clone(),
                        (true, false) => c.model.clone(),
                        (true, true) => String::new(),
                    };
                    let mut tokens_meta = String::new();
                    if !c.context.is_empty() && c.context != "…" {
                        tokens_meta.push_str(&format!("ctx {}", c.context));
                    }
                    if !c.tokens.is_empty() && c.tokens != "…" {
                        if !tokens_meta.is_empty() {
                            tokens_meta.push_str(" · ");
                        }
                        tokens_meta.push_str(&format!("tok {}", c.tokens));
                    }
                    if a.held > 0 {
                        if !tokens_meta.is_empty() {
                            tokens_meta.push_str(" · ");
                        }
                        tokens_meta.push_str(&format!("{} held", a.held));
                    }
                    let mut detail_parts = Vec::new();
                    if !c.status.is_empty() && c.status != a.status {
                        detail_parts.push(c.status.clone());
                    }
                    if !c.flags.is_empty() {
                        detail_parts.push(c.flags.clone());
                    }
                    if !a.detail.is_empty() {
                        detail_parts.push(a.detail.clone());
                    } else if !c.cwd.is_empty() {
                        detail_parts.push(c.cwd.clone());
                    }
                    let detail_line = detail_parts.join(" · ");
                    let is_cli = matches!(a.backend.as_str(), "claude" | "agy");
                    rows.push(ManagerRow::Agent(AgentCardRow {
                        host: h.host.clone(),
                        name: a.name.clone(),
                        display_name: c.name,
                        status: c.status,
                        status_badge,
                        is_ended,
                        is_active,
                        can_revive: h.reachable && is_ended && is_cli,
                        can_resume: h.reachable && is_ended && is_cli && a.resumable,
                        backend_model,
                        tokens_meta,
                        detail_line,
                        held: a.held,
                    }));
                }
            }
        }
        if rows.is_empty() {
            let msg = match self.agent_filter {
                AgentFilter::Ended => "No ended agents to clean up — fleet is tidy!".to_owned(),
                AgentFilter::Idle => "No idle agents match this filter.".to_owned(),
                AgentFilter::Active => "No active/waiting agents right now.".to_owned(),
                AgentFilter::All => "No agents reported yet — refresh to check.".to_owned(),
            };
            rows.push(ManagerRow::Note(msg));
        }
        (rows, summary)
    }

    fn project_sessions(&self, view: &View, local_host: Option<&str>) -> (Vec<ManagerRow>, String) {
        let mut filter = self.session_filter.clone();
        filter.host = self.host_filter.clone();
        let order = sessions::Order::default();
        let lines = sessions::lines(view, &filter, &order);
        let totals = sessions::totals(view, &lines);
        let summary = totals.text();
        let now = Timestamp::now();

        const MAX_SESSION_ROWS: usize = 120;
        let mut rows = Vec::with_capacity(lines.len().min(MAX_SESSION_ROWS) + 2);
        for line in lines.iter().take(MAX_SESSION_ROWS) {
            let h = &view.hosts[line.host];
            let s = line.row(view);
            let c = sessions::cells(view, line, now);
            let is_local = local_host.is_some_and(|l| l == h.host);
            let state_badge = match s.state {
                SessionState::Running => "RUN",
                SessionState::Dormant => "IDLE",
                SessionState::Ended => "ENDED",
                SessionState::Missing => "MISS",
                SessionState::Unknown => "UNK",
            }
            .to_owned();
            let linked_agent = (!s.agent.is_empty())
                .then(|| {
                    h.agents
                        .iter()
                        .find(|a| a.live && a.name == s.agent)
                        .map(|a| a.name.clone())
                })
                .flatten();
            let mut head_parts = vec![
                h.host.clone(),
                c.harness.clone(),
                sessions::short_id(&s.session_id).to_owned(),
            ];
            if !c.when.is_empty() && c.when != "—" {
                head_parts.push(c.when.clone());
            }
            if !s.agent.is_empty() {
                head_parts.push(format!("agent: {}", s.agent));
            }
            let mut meta_parts = Vec::new();
            if !c.model.is_empty() {
                meta_parts.push(c.model.clone());
            }
            if !c.tokens.is_empty() && c.tokens != "…" {
                meta_parts.push(format!("tok {}", c.tokens));
            }
            if !c.size.is_empty() {
                meta_parts.push(c.size.clone());
            }
            if s.stale {
                meta_parts.push("STALE".to_owned());
            }
            if !c.project.is_empty() {
                meta_parts.push(c.project.clone());
            }
            rows.push(ManagerRow::Session(SessionCardRow {
                host: h.host.clone(),
                is_local,
                key: s.key(),
                state_badge,
                is_running: s.state == SessionState::Running,
                is_untracked: s.untracked,
                linked_agent,
                headline: head_parts.join(" · "),
                meta_line: meta_parts.join(" · "),
                title_line: c.title,
            }));
        }
        if lines.len() > MAX_SESSION_ROWS {
            rows.push(ManagerRow::Note(format!(
                "Showing first {MAX_SESSION_ROWS} of {} sessions — narrow host or state filter to see more.",
                lines.len()
            )));
        }
        if rows.is_empty() {
            rows.push(ManagerRow::Note(
                "No sessions match the current filters.".to_owned(),
            ));
        }
        (rows, summary)
    }

    fn project_terminals(&self, terminals: &[TerminalSummary]) -> (Vec<ManagerRow>, String) {
        let filtered: Vec<&TerminalSummary> = terminals
            .iter()
            .filter(|c| self.host_matches(&c.host))
            .collect();
        let summary = format!(
            "{} live terminal{}",
            filtered.len(),
            if filtered.len() == 1 { "" } else { "s" }
        );
        let mut rows = Vec::new();
        let mut last_grp = String::new();
        for c in filtered {
            if c.group_label != last_grp {
                rows.push(ManagerRow::Header(c.group_label.clone()));
                last_grp.clone_from(&c.group_label);
            }
            let subtitle = if !c.cwd.is_empty() {
                format!("{} · {}", c.id, c.cwd)
            } else if !c.title.is_empty() {
                format!("{} · {}", c.id, c.title)
            } else {
                c.id.clone()
            };
            let preview_line = if c.preview_line.trim().is_empty() {
                "(empty screen)".to_owned()
            } else {
                c.preview_line.clone()
            };
            rows.push(ManagerRow::Terminal(TerminalCardRow {
                host: c.host.clone(),
                ns: c.ns.clone(),
                id: c.id.clone(),
                display_name: c.display_name.clone(),
                dims: format!("{}x{}", c.cols, c.rows),
                subtitle,
                preview_line,
            }));
        }
        if rows.is_empty() {
            rows.push(ManagerRow::Note(
                "No live g3d-termd terminals in this host filter.".to_owned(),
            ));
        }
        (rows, summary)
    }

    /// Builds a confirmation modal for cleaning up a single agent.
    #[must_use]
    pub fn build_cleanup_agent_confirm(view: &View, host: &str, name: &str) -> ManagerConfirm {
        let row = view
            .hosts
            .iter()
            .find(|h| h.host == host)
            .and_then(|h| h.agents.iter().find(|a| a.live && a.name == name));
        let mut body = String::new();
        if let Some(a) = row {
            if a.status != "ended" {
                body.push_str(&format!(
                    "WARNING: {name}@{host} is currently {}. Cleanup asks it to exit and kills its terminal session.\n\n",
                    a.status.to_uppercase()
                ));
            }
            body.push_str(&format!(
                "Removes agent record, state, files, and {} held message(s) on {host}. Transcripts and logs are kept.",
                a.held
            ));
        } else {
            body.push_str(&format!(
                "Stops and deletes agent record for {name}@{host}. Transcripts and logs are kept."
            ));
        }
        ManagerConfirm {
            title: format!("Clean up {name}@{host}?"),
            body,
            yes_label: "✓ CLEAN UP".to_owned(),
            action: ManagerAction::CleanupAgent {
                host: host.to_owned(),
                name: name.to_owned(),
            },
        }
    }

    /// Builds a confirmation modal for cleaning up multiple ended agents.
    #[must_use]
    pub fn build_cleanup_ended_confirm(targets: Vec<(String, String)>) -> Option<ManagerConfirm> {
        if targets.is_empty() {
            return None;
        }
        let n = targets.len();
        let mut list = String::new();
        for (h, name) in targets.iter().take(8) {
            list.push_str(&format!("  • {name}@{h}\n"));
        }
        if n > 8 {
            list.push_str(&format!("  … and {} more\n", n - 8));
        }
        Some(ManagerConfirm {
            title: format!("Clean up {n} ended agent{}?", if n == 1 { "" } else { "s" }),
            body: format!(
                "Deletes ended agent records and leftover sessions (transcripts and logs stay):\n\n{list}"
            ),
            yes_label: format!("✓ CLEAN {n} ENDED"),
            action: ManagerAction::CleanupEnded { targets },
        })
    }

    /// Builds a confirmation modal for untracking local sessions.
    #[must_use]
    pub fn build_untrack_local_confirm(
        keys: Vec<String>,
        force: bool,
        label: &str,
    ) -> Option<ManagerConfirm> {
        if keys.is_empty() {
            return None;
        }
        let n = keys.len();
        let mut body = format!(
            "Stops tracking {n} local session{} in the manager list. Transcripts are NOT deleted.\n",
            if n == 1 { "" } else { "s" }
        );
        if force {
            body.push_str("\nWARNING: session is currently RUNNING (--force).");
        }
        Some(ManagerConfirm {
            title: format!("Untrack {label}?"),
            body,
            yes_label: "✓ UNTRACK".to_owned(),
            action: ManagerAction::UntrackLocalSessions { keys, force },
        })
    }

    /// Builds a confirmation modal for terminating a live `g3d-termd` terminal.
    #[must_use]
    pub fn build_kill_terminal_confirm(
        host: &str,
        ns: &str,
        id: &str,
        display_name: &str,
    ) -> ManagerConfirm {
        ManagerConfirm {
            title: format!("Kill terminal {display_name}?"),
            body: format!(
                "Permanently terminates g3d-termd session {ns}/{id} on {host} and any process running inside it."
            ),
            yes_label: "✓ KILL TERM".to_owned(),
            action: ManagerAction::KillTerminal {
                host: host.to_owned(),
                ns: ns.to_owned(),
                id: id.to_owned(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use agent_manager_core::fixture;

    use super::*;

    fn sample_terminals() -> Vec<TerminalSummary> {
        vec![
            TerminalSummary {
                host: "node-a".to_owned(),
                ns: "default".to_owned(),
                id: "t1".to_owned(),
                group_label: "NODE-A · DEFAULT".to_owned(),
                display_name: "build-shell".to_owned(),
                cols: 120,
                rows: 40,
                cwd: "/tmp/work".to_owned(),
                title: String::new(),
                preview_line: "$ cargo check".to_owned(),
            },
            TerminalSummary {
                host: "node-b".to_owned(),
                ns: "agents".to_owned(),
                id: "t2".to_owned(),
                group_label: "NODE-B · AGENTS".to_owned(),
                display_name: "helper".to_owned(),
                cols: 80,
                rows: 24,
                cwd: String::new(),
                title: "zsh".to_owned(),
                preview_line: String::new(),
            },
        ]
    }

    #[test]
    fn projects_agents_and_ended_filter_from_canonical_fixture() {
        let view = fixture::view(fixture::default_now());
        let mut st = ManagerState::default();

        let counts = st.agent_counts(&view);
        assert!(counts.total > 0);
        let ended_targets = st.ended_agents_in_scope(&view);
        assert_eq!(ended_targets.len(), counts.ended);

        st.set_agent_filter(AgentFilter::Ended);
        let (rows, _) = st.project_rows(&view, Some("workstation"), &[]);
        let mut ended_rows = 0usize;
        for r in &rows {
            if let ManagerRow::Agent(a) = r {
                assert!(a.is_ended, "Ended filter must only include ended agents");
                ended_rows += 1;
            }
        }
        assert_eq!(ended_rows, counts.ended);

        st.set_agent_filter(AgentFilter::Idle);
        let (idle_rows, _) = st.project_rows(&view, Some("workstation"), &[]);
        let idle_count = idle_rows
            .iter()
            .filter(|r| matches!(r, ManagerRow::Agent(a) if !a.is_ended && !a.is_active))
            .count();
        assert_eq!(idle_count, counts.idle);

        st.set_agent_filter(AgentFilter::Active);
        let (active_rows, _) = st.project_rows(&view, Some("workstation"), &[]);
        let active_count = active_rows
            .iter()
            .filter(|r| matches!(r, ManagerRow::Agent(a) if a.is_active))
            .count();
        assert_eq!(active_count, counts.active);
    }

    #[test]
    fn projects_sessions_and_cycles_hosts_cleanly() {
        let view = fixture::view(fixture::default_now());
        let terms = sample_terminals();
        let mut st = ManagerState::default();
        st.set_tab(ManagerTab::Sessions);

        let hosts = st.available_hosts(&view, &terms);
        assert!(hosts.len() >= 2);
        assert!(st.tracked_session_count(&view) > 0);
        let (all_rows, summary) = st.project_rows(&view, Some(&hosts[0]), &terms);
        assert!(!all_rows.is_empty());
        assert!(!summary.is_empty());

        // Case-insensitive host_filter advances cleanly instead of resetting to None.
        st.host_filter = Some(hosts[0].to_ascii_uppercase());
        st.cycle_host(&view, &terms);
        assert_eq!(st.host_filter.as_deref(), Some(hosts[1].as_str()));

        st.host_filter = None;
        st.cycle_host(&view, &terms);
        assert_eq!(st.host_filter.as_deref(), Some(hosts[0].as_str()));
        for _ in 0..hosts.len() {
            st.cycle_host(&view, &terms);
        }
        assert!(st.host_filter.is_none());

        st.toggle_session_stale();
        assert!(st.session_filter.stale_only);
        st.toggle_session_untracked();
        assert!(st.session_filter.show_untracked);
        let local_idle = st.local_untrackable_idle_sessions(&view, Some(&view.hosts[0].host));
        assert!(local_idle.iter().all(|k| !k.is_empty()));
    }

    #[test]
    fn projects_terminals_with_host_filter_and_empty_preview_fallback() {
        let view = View::default();
        let terms = sample_terminals();
        let mut st = ManagerState::default();
        st.set_tab(ManagerTab::Terminals);

        let (rows, summary) = st.project_rows(&view, None, &terms);
        assert_eq!(summary, "2 live terminals");
        assert_eq!(rows.len(), 4); // 2 headers + 2 terminals
        match &rows[3] {
            ManagerRow::Terminal(t) => {
                assert_eq!(t.display_name, "helper");
                assert_eq!(t.dims, "80x24");
                assert_eq!(t.subtitle, "t2 · zsh");
                assert_eq!(t.preview_line, "(empty screen)");
            }
            other => panic!("expected terminal row, got {other:?}"),
        }

        st.host_filter = Some("node-a".to_owned());
        let (filtered, summary) = st.project_rows(&view, None, &terms);
        assert_eq!(summary, "1 live terminal");
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn confirmation_builders_cover_agents_sessions_and_terminals() {
        let view = fixture::view(fixture::default_now());
        let h = &view.hosts[0];
        let active = h
            .agents
            .iter()
            .find(|a| a.live && a.status != "ended")
            .expect("fixture has an active agent");
        let confirm = ManagerState::build_cleanup_agent_confirm(&view, &h.host, &active.name);
        assert!(confirm.body.contains("WARNING"));
        assert_eq!(
            confirm.action,
            ManagerAction::CleanupAgent {
                host: h.host.clone(),
                name: active.name.clone(),
            }
        );

        assert!(ManagerState::build_cleanup_ended_confirm(vec![]).is_none());
        let bulk = ManagerState::build_cleanup_ended_confirm(vec![
            ("node-a".into(), "a1".into()),
            ("node-b".into(), "a2".into()),
        ])
        .expect("bulk confirm");
        assert!(bulk.title.contains("2 ended agents"));

        assert!(ManagerState::build_untrack_local_confirm(vec![], false, "none").is_none());
        let untrack =
            ManagerState::build_untrack_local_confirm(vec!["claude:s1".into()], true, "s1")
                .expect("untrack confirm");
        assert!(untrack.body.contains("RUNNING"));

        let kill = ManagerState::build_kill_terminal_confirm("node-a", "default", "t1", "shell");
        assert!(kill.title.contains("shell"));
        assert_eq!(
            kill.action,
            ManagerAction::KillTerminal {
                host: "node-a".into(),
                ns: "default".into(),
                id: "t1".into(),
            }
        );
    }
}
