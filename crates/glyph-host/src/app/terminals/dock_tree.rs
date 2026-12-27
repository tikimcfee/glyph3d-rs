//! Dock Machine -> Group -> Terminal tree construction, three-way sorting (`Host`, `Active`,
//! `Name`), fold toggles, and hidden-terminal re-attachment.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use glyph_wm::{OutputId, SurfaceId};
use term_session::Target;

use super::{group_key, shorten_cwd_for_dock};
use crate::app::{DockHiddenTerminalEntry, StageApp};
use crate::dock::{DockConfig, DockGroupSort};
#[cfg(test)]
use crate::fleet_bridge::FleetBridge;
use crate::fleet_bridge::FleetView;
#[cfg(test)]
use crate::kill_arm::ArmedKillState;
use crate::providers::HostProvider;
use crate::terminal_plan::{group_rows, GroupRow, GroupState};

struct DockTerminalItem {
    id: String,
    entry: DockHiddenTerminalEntry,
    focused: bool,
    on_active_workspace: bool,
    workspace_rank: usize,
    title_lower: String,
}

struct DockGroupItem {
    target: Target,
    key: String,
    short_name: String,
    state: GroupState,
    is_folded: bool,
    reveal_hidden: bool,
    open_count: usize,
    tucked_hidden: usize,
    has_focused: bool,
    has_active_ws: bool,
    has_open: bool,
    min_workspace_rank: usize,
    terminals: Vec<DockTerminalItem>,
}

struct DockMachineItem {
    host_name: String,
    is_local: bool,
    online: bool,
    has_focused: bool,
    has_active_ws: bool,
    has_open: bool,
    min_workspace_rank: usize,
    groups: Vec<DockGroupItem>,
}

struct RawDockTerm {
    id: String,
    info: Option<termd_client::TermInfo>,
    open: bool,
}

struct RawDockGroup {
    target: Target,
    state: GroupState,
    terms: Vec<RawDockTerm>,
}

fn group_priority(short_name: &str) -> u8 {
    if short_name.eq_ignore_ascii_case("default") {
        0
    } else if short_name.eq_ignore_ascii_case("agents") {
        1
    } else {
        2
    }
}

fn short_group_name(target: &Target) -> String {
    match target {
        Target::Namespace(ns) | Target::NamespaceIn { ns, .. } | Target::BusStream { ns, .. } => {
            ns.clone()
        }
        Target::Socket(_) => group_key(target),
    }
}

fn collect_raw_dock_groups(raw_rows: Vec<GroupRow>) -> Vec<RawDockGroup> {
    let mut raw_groups: Vec<RawDockGroup> = Vec::new();
    for row in raw_rows {
        match row {
            GroupRow::Group { target, state, .. } => {
                raw_groups.push(RawDockGroup {
                    target,
                    state,
                    terms: Vec::new(),
                });
            }
            GroupRow::Terminal { id, info, open, .. } => {
                if let Some(group) = raw_groups.last_mut() {
                    group.terms.push(RawDockTerm { id, info, open });
                }
            }
        }
    }
    raw_groups
}

fn sort_dock_terminals(items: &mut [DockTerminalItem], sort: DockGroupSort) {
    match sort {
        DockGroupSort::Host => {
            items.sort_by(|a, b| {
                (!a.entry.open)
                    .cmp(&(!b.entry.open))
                    .then_with(|| (!a.on_active_workspace).cmp(&(!b.on_active_workspace)))
                    .then_with(|| a.workspace_rank.cmp(&b.workspace_rank))
                    .then_with(|| a.title_lower.cmp(&b.title_lower))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        DockGroupSort::Active => {
            items.sort_by(|a, b| {
                (!a.focused)
                    .cmp(&(!b.focused))
                    .then_with(|| (!a.on_active_workspace).cmp(&(!b.on_active_workspace)))
                    .then_with(|| (!a.entry.open).cmp(&(!b.entry.open)))
                    .then_with(|| a.workspace_rank.cmp(&b.workspace_rank))
                    .then_with(|| a.title_lower.cmp(&b.title_lower))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        DockGroupSort::Name => {
            items.sort_by(|a, b| {
                a.title_lower
                    .cmp(&b.title_lower)
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
    }
}

fn sort_dock_groups(groups: &mut [DockGroupItem], sort: DockGroupSort) {
    match sort {
        DockGroupSort::Host => {
            groups.sort_by(|a, b| {
                group_priority(&a.short_name)
                    .cmp(&group_priority(&b.short_name))
                    .then_with(|| {
                        a.short_name
                            .to_ascii_lowercase()
                            .cmp(&b.short_name.to_ascii_lowercase())
                    })
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        DockGroupSort::Active => {
            groups.sort_by(|a, b| {
                (!a.has_focused)
                    .cmp(&(!b.has_focused))
                    .then_with(|| (!a.has_active_ws).cmp(&(!b.has_active_ws)))
                    .then_with(|| (!a.has_open).cmp(&(!b.has_open)))
                    .then_with(|| a.min_workspace_rank.cmp(&b.min_workspace_rank))
                    .then_with(|| group_priority(&a.short_name).cmp(&group_priority(&b.short_name)))
                    .then_with(|| {
                        a.short_name
                            .to_ascii_lowercase()
                            .cmp(&b.short_name.to_ascii_lowercase())
                    })
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
        DockGroupSort::Name => {
            groups.sort_by(|a, b| {
                a.short_name
                    .to_ascii_lowercase()
                    .cmp(&b.short_name.to_ascii_lowercase())
                    .then_with(|| a.key.cmp(&b.key))
            });
        }
    }
}

fn sort_dock_machines(machines: &mut [DockMachineItem], sort: DockGroupSort) {
    match sort {
        DockGroupSort::Host => {
            machines.sort_by(|a, b| {
                (!a.is_local)
                    .cmp(&(!b.is_local))
                    .then_with(|| (!a.online).cmp(&(!b.online)))
                    .then_with(|| {
                        a.host_name
                            .to_ascii_lowercase()
                            .cmp(&b.host_name.to_ascii_lowercase())
                    })
                    .then_with(|| a.host_name.cmp(&b.host_name))
            });
        }
        DockGroupSort::Active => {
            machines.sort_by(|a, b| {
                (!a.has_focused)
                    .cmp(&(!b.has_focused))
                    .then_with(|| (!a.has_active_ws).cmp(&(!b.has_active_ws)))
                    .then_with(|| (!a.has_open).cmp(&(!b.has_open)))
                    .then_with(|| a.min_workspace_rank.cmp(&b.min_workspace_rank))
                    .then_with(|| (!a.is_local).cmp(&(!b.is_local)))
                    .then_with(|| (!a.online).cmp(&(!b.online)))
                    .then_with(|| {
                        a.host_name
                            .to_ascii_lowercase()
                            .cmp(&b.host_name.to_ascii_lowercase())
                    })
            });
        }
        DockGroupSort::Name => {
            machines.sort_by(|a, b| {
                a.host_name
                    .to_ascii_lowercase()
                    .cmp(&b.host_name.to_ascii_lowercase())
                    .then_with(|| a.host_name.cmp(&b.host_name))
            });
        }
    }
}

fn seed_dock_machines(
    fleet: &FleetView,
    fleet_hosts: &[crate::fleet_bridge::FleetHostInfo],
) -> (String, HashMap<String, DockMachineItem>) {
    let local_host_name = fleet_hosts
        .iter()
        .find(|h| h.is_local)
        .map(|h| h.name.clone())
        .or_else(|| {
            fleet
                .local_host()
                .filter(|h| !h.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(|| crate::links::local_machine_hostname().map(str::to_owned))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "local".to_owned());
    let local_key = local_host_name.to_ascii_lowercase();

    let mut machines: HashMap<String, DockMachineItem> = HashMap::new();
    machines.insert(
        local_key.clone(),
        DockMachineItem {
            host_name: local_host_name,
            is_local: true,
            online: true,
            has_focused: false,
            has_active_ws: false,
            has_open: false,
            min_workspace_rank: usize::MAX,
            groups: Vec::new(),
        },
    );
    // Seed every online remote fleet host so hosts with 0 terminals yet still appear as a
    // Machine section with a 1-click `+` spawn button.
    for host in fleet_hosts {
        if host.is_local || !host.up {
            continue;
        }
        let key = host.name.trim().to_ascii_lowercase();
        if key.is_empty() || key == local_key {
            continue;
        }
        machines.entry(key).or_insert_with(|| DockMachineItem {
            host_name: host.name.clone(),
            is_local: false,
            online: true,
            has_focused: false,
            has_active_ws: false,
            has_open: false,
            min_workspace_rank: usize::MAX,
            groups: Vec::new(),
        });
    }
    (local_key, machines)
}

impl StageApp {
    /// Explicit per-output fold override for `target`, if the user toggled it (falling back to
    /// `default_dock_folds` when `output_id` has no installed dock controller).
    fn group_fold_override(&self, output_id: Option<OutputId>, target: &Target) -> Option<bool> {
        let key = group_key(target);
        if let Some(dock) = output_id.and_then(|id| self.dock_for(id)) {
            dock.group_fold(&key)
        } else {
            self.default_dock_folds.get(&key).copied()
        }
    }

    /// Untouched default folded state for `target`: when the `Hidden` toggle is OFF, groups with
    /// no open panes default to folded (`▸`) if they are non-start groups or hold hidden
    /// terminals; an empty or connecting start group stays expanded (`▾`), as does any untouched
    /// group when `Hidden` is ON or when it has open panes.
    fn default_group_folded(
        &self,
        target: &Target,
        show_hidden_terminals: bool,
        has_open: bool,
        has_hidden: bool,
    ) -> bool {
        !show_hidden_terminals && !has_open && (has_hidden || *target != self.terms.local)
    }

    /// Whether group `target` currently has an ephemeral per-group peek in `output_id`'s dock.
    fn is_group_peeked_for(&self, output_id: Option<OutputId>, target: &Target) -> bool {
        let key = group_key(target);
        output_id
            .and_then(|id| self.dock_for(id))
            .is_some_and(|dock| dock.is_group_peeked(&key))
    }

    /// Whether group `target` is currently folded in `output_id`'s dock.
    pub(in crate::app) fn is_group_folded_for(
        &self,
        output_id: Option<OutputId>,
        target: &Target,
        show_hidden_terminals: bool,
        has_open: bool,
        has_hidden: bool,
    ) -> bool {
        if self.is_group_peeked_for(output_id, target) {
            return false;
        }
        match self.group_fold_override(output_id, target) {
            Some(true) => true,
            // A stale persisted `false` on a hidden-only group under `Hidden` OFF (without an
            // active in-memory peek) must not render an expanded `▾` over zero visible rows.
            Some(false) if !show_hidden_terminals && !has_open && has_hidden => true,
            Some(false) => false,
            None => self.default_group_folded(target, show_hidden_terminals, has_open, has_hidden),
        }
    }

    /// The dock's Machine -> Group -> Terminal tree, plus the truthful total count of hidden
    /// (unmounted) terminals across every machine and group (including folded ones).
    #[cfg(test)]
    pub(in crate::app) fn build_dock_group_entries(
        &self,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
        dock_cfg: &DockConfig,
    ) -> (Vec<DockHiddenTerminalEntry>, usize) {
        self.build_dock_group_entries_for(self.primary_output_id(), now, windows, dock_cfg)
    }

    /// Per-output [`Self::build_dock_group_entries`].
    pub(in crate::app) fn build_dock_group_entries_for(
        &self,
        output_id: Option<OutputId>,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
        dock_cfg: &DockConfig,
    ) -> (Vec<DockHiddenTerminalEntry>, usize) {
        let fleet_view = self.fleet.view();
        self.build_dock_group_entries_with_fleet(output_id, now, windows, dock_cfg, &fleet_view)
    }

    /// Same as [`Self::build_dock_group_entries_for`], reusing a caller-held [`crate::fleet_bridge::FleetView`]
    /// snapshot so the entire dock build acquires the fleet lock at most once.
    pub(in crate::app) fn build_dock_group_entries_with_fleet(
        &self,
        output_id: Option<OutputId>,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
        dock_cfg: &DockConfig,
        fleet: &FleetView,
    ) -> (Vec<DockHiddenTerminalEntry>, usize) {
        let show_hidden = dock_cfg.show_hidden_terminals;
        let sort = dock_cfg.group_sort;

        let mut open: HashMap<(Target, String), SurfaceId> = HashMap::new();
        for (&sid, p) in &self.providers {
            if let HostProvider::Terminal(t) = p {
                open.insert((t.target().clone(), t.id().to_owned()), sid);
            }
        }
        let window_lookup: HashMap<u64, (usize, &glyph_ui::DockSurfaceEntry)> = windows
            .iter()
            .enumerate()
            .map(|(idx, w)| (w.window_id, (idx, w)))
            .collect();
        let fleet_hosts = fleet.hosts();
        let (local_key, mut machines) = seed_dock_machines(fleet, fleet_hosts);

        let home = self.home_dir.as_deref();
        let open_keys: HashSet<(Target, String)> = open.keys().cloned().collect();
        // Enumerate every active group and every terminal (unfolded) via `terminal_plan::group_rows`
        // so group inclusion and hidden counts stay single-source-of-truth.
        let raw_groups = collect_raw_dock_groups(group_rows(
            self.terms.snapshot(),
            &self.terms.local,
            &open_keys,
            &HashSet::new(),
        ));

        let mut total_hidden_terminals = 0usize;

        for RawDockGroup {
            target,
            state,
            terms: listed_terms,
        } in raw_groups
        {
            let key = group_key(&target);
            let short_name = short_group_name(&target);
            let is_local_target = !matches!(target, Target::BusStream { .. });

            let mut terminal_items = Vec::with_capacity(listed_terms.len());
            let mut open_count = 0usize;
            let mut hidden_count = 0usize;

            for RawDockTerm {
                id,
                info,
                open: is_open,
            } in listed_terms
            {
                let sid_opt = open.get(&(target.clone(), id.clone())).copied();
                if is_open {
                    open_count += 1;
                } else {
                    hidden_count += 1;
                }
                let win_match = sid_opt
                    .and_then(|sid| self.wm.surface_window.get(&sid))
                    .and_then(|wid| window_lookup.get(&wid.0).copied());
                let (workspace_rank, window) = match win_match {
                    Some((rank, w)) => (rank, Some(w.clone())),
                    None => (usize::MAX, None),
                };
                let focused = window.as_ref().is_some_and(|w| w.focused);
                let on_active_workspace = window.as_ref().is_some_and(|w| w.on_active_workspace);

                let mut title = info
                    .as_ref()
                    .and_then(|i| {
                        let lbl = i.label.trim();
                        if !lbl.is_empty() {
                            Some(lbl)
                        } else {
                            let t = i.title.trim();
                            (!t.is_empty()).then_some(t)
                        }
                    })
                    .map_or_else(|| id.clone(), str::to_owned);
                if let Some(w) = window.as_ref().filter(|_| info.is_none()) {
                    title.clone_from(&w.title);
                }

                let (status_badge, agent) = is_local_target
                    .then(|| fleet.agent_for_terminal(Some(&id), &title))
                    .flatten()
                    .unzip();
                let subtitle = info
                    .as_ref()
                    .map(|i| shorten_cwd_for_dock(&i.cwd, home))
                    .unwrap_or_default();
                let entry = DockHiddenTerminalEntry {
                    termd_id: format!("{key}/{id}"),
                    title: title.clone(),
                    subtitle,
                    open: is_open,
                    new: sid_opt.is_some_and(|sid| self.terms.unseen.contains(&sid)),
                    indented: true,
                    status_badge,
                    agent,
                    kill_armed_progress: self.kill_arm.terminal_progress(&target, &id, now),
                    window,
                    ..DockHiddenTerminalEntry::default()
                };
                terminal_items.push(DockTerminalItem {
                    id,
                    entry,
                    focused,
                    on_active_workspace,
                    workspace_rank,
                    title_lower: title.to_ascii_lowercase(),
                });
            }

            let peeked = self.is_group_peeked_for(output_id, &target);
            let is_folded = self.is_group_folded_for(
                output_id,
                &target,
                show_hidden,
                open_count > 0,
                hidden_count > 0,
            );
            let reveal_hidden = !is_folded && (show_hidden || peeked);
            total_hidden_terminals += hidden_count;
            let tucked_hidden = if reveal_hidden { 0 } else { hidden_count };

            sort_dock_terminals(&mut terminal_items, sort);

            let has_focused = terminal_items.iter().any(|t| t.focused);
            let has_active_ws = terminal_items.iter().any(|t| t.on_active_workspace);
            let has_open = open_count > 0;
            let min_workspace_rank = terminal_items
                .iter()
                .map(|t| t.workspace_rank)
                .min()
                .unwrap_or(usize::MAX);

            let machine_key = match &target {
                Target::BusStream { host, .. } => {
                    let matched = fleet_hosts
                        .iter()
                        .find(|h| !h.is_local && h.name.eq_ignore_ascii_case(host));
                    let display_host = matched.map_or_else(|| host.clone(), |h| h.name.clone());
                    let online =
                        matched.map_or_else(|| !matches!(state, GroupState::Down(_)), |h| h.up);
                    let mkey = display_host.to_ascii_lowercase();
                    let entry = machines
                        .entry(mkey.clone())
                        .or_insert_with(|| DockMachineItem {
                            host_name: display_host,
                            is_local: false,
                            online,
                            has_focused: false,
                            has_active_ws: false,
                            has_open: false,
                            min_workspace_rank: usize::MAX,
                            groups: Vec::new(),
                        });
                    if online {
                        entry.online = true;
                    }
                    mkey
                }
                _ => local_key.clone(),
            };

            let group_item = DockGroupItem {
                target,
                key,
                short_name,
                state,
                is_folded,
                reveal_hidden,
                open_count,
                tucked_hidden,
                has_focused,
                has_active_ws,
                has_open,
                min_workspace_rank,
                terminals: terminal_items,
            };
            if let Some(machine) = machines.get_mut(&machine_key) {
                machine.groups.push(group_item);
            }
        }

        let mut machine_list: Vec<DockMachineItem> = machines.into_values().collect();
        for machine in &mut machine_list {
            sort_dock_groups(&mut machine.groups, sort);
            machine.has_focused = machine.groups.iter().any(|g| g.has_focused);
            machine.has_active_ws = machine.groups.iter().any(|g| g.has_active_ws);
            machine.has_open = machine.groups.iter().any(|g| g.has_open);
            machine.min_workspace_rank = machine
                .groups
                .iter()
                .map(|g| g.min_workspace_rank)
                .min()
                .unwrap_or(usize::MAX);
        }
        sort_dock_machines(&mut machine_list, sort);

        let entries = self.flatten_dock_machines(output_id, machine_list, show_hidden, now);
        (entries, total_hidden_terminals)
    }

    fn flatten_dock_machines(
        &self,
        output_id: Option<OutputId>,
        machine_list: Vec<DockMachineItem>,
        show_hidden: bool,
        now: Instant,
    ) -> Vec<DockHiddenTerminalEntry> {
        let mut entries = Vec::new();
        for machine in machine_list {
            let folded = self.is_machine_collapsed_for(output_id, &machine.host_name);
            entries.push(DockHiddenTerminalEntry {
                termd_id: machine.host_name.clone(),
                title: machine.host_name.clone(),
                subtitle: if machine.is_local {
                    "local".to_owned()
                } else if !machine.online {
                    "offline".to_owned()
                } else {
                    String::new()
                },
                open: machine.online,
                machine: Some(folded),
                is_local: machine.is_local,
                ..DockHiddenTerminalEntry::default()
            });
            if folded {
                continue;
            }
            for group in machine.groups {
                let subtitle = match (&group.state, &group.target) {
                    (GroupState::Live(count), _) => {
                        if group.tucked_hidden > 0 && group.open_count == 0 {
                            format!("{} hidden", group.tucked_hidden)
                        } else if group.tucked_hidden > 0 && !show_hidden {
                            format!("{}", group.open_count)
                        } else {
                            format!("{count}")
                        }
                    }
                    (GroupState::Connecting, _) => "connecting".to_owned(),
                    (GroupState::Down(_), Target::BusStream { .. }) => "not reachable".to_owned(),
                    (GroupState::Down(_), _) => "not running".to_owned(),
                };
                entries.push(DockHiddenTerminalEntry {
                    termd_id: group.key,
                    title: group.short_name,
                    subtitle,
                    open: matches!(group.state, GroupState::Live(_)),
                    group: Some(group.is_folded),
                    hidden_count: group.tucked_hidden,
                    indented: true,
                    kill_armed_progress: self.kill_arm.group_progress(&group.target, now),
                    ..DockHiddenTerminalEntry::default()
                });
                if !group.is_folded {
                    for term in group.terminals {
                        if term.entry.open || group.reveal_hidden {
                            entries.push(term.entry);
                        }
                    }
                }
            }
        }
        entries
    }

    /// The dock's group list using the primary output's live `DockConfig`.
    pub(in crate::app) fn build_hidden_terminal_entries(
        &self,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
    ) -> Vec<DockHiddenTerminalEntry> {
        self.build_hidden_terminal_entries_for(self.primary_output_id(), now, windows)
    }

    /// The dock's group list for a specific output (or primary/default fallback when `None`).
    pub(in crate::app) fn build_hidden_terminal_entries_for(
        &self,
        output_id: Option<OutputId>,
        now: Instant,
        windows: &[glyph_ui::DockSurfaceEntry],
    ) -> Vec<DockHiddenTerminalEntry> {
        let dock_cfg = output_id.map_or(&self.live_config.dock, |id| self.dock_config_for(id));
        self.build_dock_group_entries_for(output_id, now, windows, dock_cfg)
            .0
    }

    /// Folds or unfolds a group in `output_id`'s dock list without mutating sibling outputs.
    pub(in crate::app) fn toggle_group_fold(&mut self, output_id: OutputId, key: &str) {
        if let Some(target) = self.terms.group_target(key) {
            let has_open = self
                .providers
                .values()
                .any(|p| matches!(p, HostProvider::Terminal(t) if t.target() == &target));
            let has_hidden = match self.terms.snapshot().namespaces.get(&target) {
                Some(term_session::NsState::Live(terms)) => terms.iter().any(|info| {
                    !self.providers.values().any(|p| {
                        matches!(p, HostProvider::Terminal(t) if t.target() == &target && t.id() == info.id)
                    })
                }),
                _ => false,
            };
            let show_hidden = self.dock_config_for(output_id).show_hidden_terminals;
            let default_folded =
                self.default_group_folded(&target, show_hidden, has_open, has_hidden);
            let folded = self.is_group_folded_for(
                Some(output_id),
                &target,
                show_hidden,
                has_open,
                has_hidden,
            );
            let next = !folded;
            let is_primary = self.is_primary_output(output_id);
            if let Some(dock) = self.dock_for_mut(output_id) {
                if !next && !show_hidden && !has_open && has_hidden {
                    // Unfolding a hidden-only group while `Hidden` is OFF opens an ephemeral
                    // per-group peek without persisting `false` into `state.json`.
                    dock.clear_group_fold(key);
                    dock.set_group_peek(key.to_owned(), true);
                    if is_primary {
                        self.default_dock_folds.remove(key);
                    }
                } else {
                    dock.set_group_peek(key.to_owned(), false);
                    if next == default_folded {
                        dock.clear_group_fold(key);
                        if is_primary {
                            self.default_dock_folds.remove(key);
                        }
                    } else {
                        dock.set_group_fold(key.to_owned(), next);
                        if is_primary {
                            self.default_dock_folds.insert(key.to_owned(), next);
                        }
                    }
                }
            } else if next == default_folded {
                self.default_dock_folds.remove(key);
            } else {
                self.default_dock_folds.insert(key.to_owned(), next);
            }
            self.mark_state_dirty();
            self.screens.mark_redraw(output_id);
        }
    }

    /// Focuses the window of dock terminal `key` (`<group>/<id>`), or opens one for it.
    pub(in crate::app) fn attach_hidden_terminal(&mut self, key: &str) {
        let _ = self.kill_arm.cancel();
        let Some((target, termd_id)) = self.terms.terminal_key(key) else {
            return;
        };
        let open = self.terminal_surface(&target, &termd_id);
        if let Some(&win_id) = open.and_then(|sid| self.wm.surface_window.get(&sid)) {
            self.focus_and_raise(win_id);
            self.screens.mark_redraw_all();
            return;
        }
        match self.open_listed_terminal(&target, &termd_id, true) {
            Some((win_id, sid)) => {
                tracing::info!(
                    target: "glyph_host::terminal",
                    termd_id = %termd_id,
                    window_id = win_id.0,
                    surface_id = sid.0,
                    "re-attaching hidden terminal"
                );
                self.dismiss_transient_notice_on_user_action();
                self.screens.mark_redraw_all();
            }
            None => self.record_diagnostic_error(
                "terminal",
                "ATTACH ERR",
                format!("no active workspace available to attach hidden terminal '{termd_id}'"),
            ),
        }
    }
}

#[cfg(test)]
pub(in crate::app) fn group_entries(
    rows: &[GroupRow],
    fleet: &FleetBridge,
    kill_arm: &ArmedKillState,
    now: Instant,
    home: Option<&str>,
) -> Vec<DockHiddenTerminalEntry> {
    rows.iter()
        .map(|row| match row {
            GroupRow::Group {
                target,
                state,
                folded,
            } => DockHiddenTerminalEntry {
                termd_id: group_key(target),
                title: group_key(target),
                subtitle: match (state, target) {
                    (GroupState::Live(count), _) => format!("{count}"),
                    (GroupState::Connecting, _) => "connecting".to_owned(),
                    (GroupState::Down(_), Target::BusStream { .. }) => "not reachable".to_owned(),
                    (GroupState::Down(_), _) => "not running".to_owned(),
                },
                open: matches!(state, GroupState::Live(_)),
                group: Some(*folded),
                kill_armed_progress: kill_arm.group_progress(target, now),
                ..DockHiddenTerminalEntry::default()
            },
            GroupRow::Terminal {
                target,
                id,
                info,
                open,
            } => {
                let key = format!("{}/{id}", group_key(target));
                let title = info
                    .as_ref()
                    .and_then(|i| {
                        let lbl = i.label.trim();
                        if !lbl.is_empty() {
                            Some(lbl)
                        } else {
                            let t = i.title.trim();
                            (!t.is_empty()).then_some(t)
                        }
                    })
                    .map_or_else(|| id.clone(), str::to_owned);
                DockHiddenTerminalEntry {
                    // Local agents only: a remote terminal with the same id is another one.
                    status_badge: matches!(
                        target,
                        Target::Namespace(_) | Target::NamespaceIn { .. }
                    )
                    .then(|| fleet.badge_for_terminal(Some(id), &title))
                    .flatten(),
                    kill_armed_progress: kill_arm.terminal_progress(target, id, now),
                    termd_id: key,
                    title,
                    subtitle: info
                        .as_ref()
                        .map(|i| shorten_cwd_for_dock(&i.cwd, home))
                        .unwrap_or_default(),
                    open: *open,
                    ..DockHiddenTerminalEntry::default()
                }
            }
        })
        .collect()
}
