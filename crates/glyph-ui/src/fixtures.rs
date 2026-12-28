//! Deterministic view models of a busy day, for tests and the UI gallery.
//!
//! Every function returns the same model on every call: no clock, no environment, no host
//! names. The values are shaped the way `glyph-host` shapes them (a terminal's dock key is
//! `<group>/<id>`, a remote group's is `<group>@<host>`, a cwd arrives already shortened to its
//! last two folders, an agent's pill is `RUN` / `WAIT` / `IDLE` or its raw status in capitals),
//! so a painter sees what it sees in a live Stage. [`crate::gallery`] places them in scenes.
//!
//! Compiled for this crate's tests and, for other crates, behind the `test-support` feature.

use crate::chrome::TitleBarModel;
use crate::context_menu::{ContextMenuItem, ContextMenuModel};
use crate::dock::{
    DockAgent, DockAgentState, DockHiddenTerminalEntry, DockLiveAppEntry, DockLiveSummary,
    DockSidebarModel, DockSurfaceEntry, DockTab,
};
use crate::palette::{PaletteEntry, PaletteModel, PaletteScopeChip};
use crate::spawn_modal::{
    SpawnField, SpawnHarnessChoice, SpawnHostChoice, SpawnModalModel, SpawnMode, SpawnModelChoice,
};

/// The local machine's name in every fixture.
pub const LOCAL_HOST: &str = "workstation";
/// A linked machine that is online.
pub const REMOTE_HOST: &str = "buildbox";
/// A linked machine that is offline.
pub const OFFLINE_HOST: &str = "lab-mini";

/// Dock key of the terminal the context-menu fixture was opened on (`dock:attach:<key>`).
pub const CONTEXT_MENU_TERMINAL: &str = "agents/4";

/// Agent pill colours, as `glyph-host` maps a fleet status to them (`status_pill`).
const PILL_RUN: [f32; 4] = [0.22, 0.82, 0.56, 1.0];
const PILL_WAIT: [f32; 4] = [0.95, 0.68, 0.18, 1.0];
const PILL_IDLE: [f32; 4] = [0.46, 0.64, 0.88, 1.0];
const PILL_ERROR: [f32; 4] = [0.96, 0.44, 0.34, 1.0];

/// The four workspaces: `(id, name, active, urgent)`. `review` holds the urgent window.
#[must_use]
pub fn workspaces() -> Vec<(u64, String, bool, bool)> {
    vec![
        (1, "main".to_owned(), true, false),
        (2, "build".to_owned(), false, false),
        (3, "review".to_owned(), false, true),
        (4, "scratch".to_owned(), false, false),
    ]
}

/// One window of the busy day, as the dock lists it.
struct Win {
    id: u64,
    title: &'static str,
    kind: &'static str,
    workspace: u64,
    focused: bool,
    urgent: bool,
    floating: bool,
}

impl Win {
    fn entry(&self, status_badge: Option<(String, [f32; 4])>) -> DockSurfaceEntry {
        let name = workspaces()
            .into_iter()
            .find(|(id, ..)| *id == self.workspace)
            .map(|(_, name, ..)| name)
            .unwrap_or_default();
        DockSurfaceEntry {
            window_id: self.id,
            workspace_id: self.workspace,
            workspace_name: name,
            on_active_workspace: self.workspace == 1,
            title: self.title.to_owned(),
            kind_badge: self.kind.to_owned(),
            focused: self.focused,
            urgent: self.urgent,
            floating: self.floating,
            inactive_tab: false,
            status_badge,
            kill_armed_progress: 0.0,
            reveal: None,
        }
    }
}

const fn win(id: u64, title: &'static str, kind: &'static str, workspace: u64) -> Win {
    Win {
        id,
        title,
        kind,
        workspace,
        focused: false,
        urgent: false,
        floating: false,
    }
}

/// A machine's section header in `GROUPS`.
fn machine(host: &str, is_local: bool, online: bool) -> DockHiddenTerminalEntry {
    DockHiddenTerminalEntry {
        termd_id: host.to_owned(),
        title: host.to_owned(),
        subtitle: if is_local {
            "local".to_owned()
        } else if online {
            String::new()
        } else {
            "offline".to_owned()
        },
        open: online,
        machine: Some(false),
        is_local,
        ..DockHiddenTerminalEntry::default()
    }
}

/// A group's header: `key` is its dock key, `subtitle` its count or why it is down.
fn group(
    key: &str,
    name: &str,
    subtitle: &str,
    live: bool,
    hidden_count: usize,
) -> DockHiddenTerminalEntry {
    DockHiddenTerminalEntry {
        termd_id: key.to_owned(),
        title: name.to_owned(),
        subtitle: subtitle.to_owned(),
        open: live,
        group: Some(false),
        hidden_count,
        indented: true,
        ..DockHiddenTerminalEntry::default()
    }
}

/// An agent's pill as the host colours and words it, and the agent itself.
fn agent(name: &str, state: DockAgentState, harness: &str, title: &str) -> AgentRow {
    let (word, color) = match state {
        DockAgentState::Running => ("RUN", PILL_RUN),
        DockAgentState::Waiting => ("WAIT", PILL_WAIT),
        DockAgentState::Error => ("ERROR", PILL_ERROR),
        _ => ("IDLE", PILL_IDLE),
    };
    // A title that does not name the agent has the host spell it out in the pill.
    let label = if title.split_whitespace().any(|w| w == name) {
        word.to_owned()
    } else {
        format!("{name}: {word}")
    };
    AgentRow {
        badge: (label, color),
        agent: DockAgent {
            name: name.to_owned(),
            state,
            harness: harness.to_owned(),
        },
    }
}

struct AgentRow {
    badge: (String, [f32; 4]),
    agent: DockAgent,
}

/// A terminal with a window, under its group.
fn terminal(
    key: &str,
    cwd: &str,
    window: &Win,
    agent: Option<AgentRow>,
) -> DockHiddenTerminalEntry {
    let (status_badge, agent) = match agent {
        Some(row) => (Some(row.badge), Some(row.agent)),
        None => (None, None),
    };
    DockHiddenTerminalEntry {
        termd_id: key.to_owned(),
        title: window.title.to_owned(),
        subtitle: cwd.to_owned(),
        status_badge: status_badge.clone(),
        open: true,
        indented: true,
        agent,
        window: Some(window.entry(status_badge)),
        ..DockHiddenTerminalEntry::default()
    }
}

/// The dock's Workspace tab on a busy day: four workspaces, ten windows (eight terminals in
/// their groups, a floating app and a 3D repo under `OTHER WINDOWS`), three machines and seven
/// hidden terminals tucked behind the `Hidden 7` pill.
#[must_use]
pub fn dock_workspace_model() -> DockSidebarModel {
    let shell = Win {
        focused: true,
        ..win(11, "zsh: glyph-ui", "TERM", 1)
    };
    let editor = win(12, "nvim src/dock/lists.rs", "TERM", 1);
    let watch = win(13, "cargo watch -x 'nextest run -p glyph-ui'", "TERM", 2);
    let atlas = win(21, "atlas", "TERM", 1);
    let birch = Win {
        urgent: true,
        ..win(22, "birch", "TERM", 3)
    };
    let cedar = win(23, "docs sweep", "TERM", 4);
    let delta = win(24, "delta", "TERM", 1);
    let remote = win(31, "make -j32 world", "RMT", 1);
    let player = Win {
        floating: true,
        ..win(41, "mpv - demo-reel.mkv", "APP", 1)
    };
    let repo = win(42, "stage (3D repo)", "REPO", 2);

    use DockAgentState::{Error, Idle, Running, Waiting};
    let hidden_terminals = vec![
        machine(LOCAL_HOST, true, true),
        // Three open, one hidden: the header counts the open ones.
        group("default", "default", "3", true, 1),
        terminal("default/1", "…/crates/glyph-ui", &shell, None),
        terminal("default/2", "~/dev/stage", &editor, None),
        terminal("default/3", "…/stage/target", &watch, None),
        group("agents", "agents", "4", true, 2),
        terminal(
            "agents/4",
            "…/services/api-gateway",
            &atlas,
            Some(agent("atlas", Running, "claude", atlas.title)),
        ),
        terminal(
            "agents/5",
            "~/dev/stage",
            &birch,
            Some(agent("birch", Waiting, "codex", birch.title)),
        ),
        // Its title does not name the agent: the pill reads `cedar: IDLE`.
        terminal(
            "agents/6",
            "~/dev/docs-site",
            &cedar,
            Some(agent("cedar", Idle, "claude", cedar.title)),
        ),
        terminal(
            "agents/7",
            "~",
            &delta,
            Some(agent("delta", Error, "gemini", delta.title)),
        ),
        machine(REMOTE_HOST, false, true),
        group("default@buildbox", "default", "1", true, 0),
        terminal("default@buildbox/1", "…/out/release", &remote, None),
        // Nothing of it is open: its header shows what is tucked away.
        group("ci@buildbox", "ci", "4 hidden", true, 4),
        machine(OFFLINE_HOST, false, false),
        group("default@lab-mini", "default", "not reachable", false, 0),
    ];

    DockSidebarModel {
        output_name: "output-1".to_owned(),
        workspaces: workspaces(),
        focused_title: shell.title.to_owned(),
        projection_label: "Ortho 2D".to_owned(),
        minimap_visible: true,
        window_count: 10,
        surfaces: vec![player.entry(None), repo.entry(None)],
        hidden_terminals,
        live_summary: DockLiveSummary {
            live_runtime: true,
            ..DockLiveSummary::default()
        },
        fleet_enabled: true,
        hidden_terminal_count: 7,
        group_sort_label: "Host".to_owned(),
        ..DockSidebarModel::default()
    }
}

/// Dock key of the terminal the pointer is on in the hover fixture: an idle agent's, neither
/// selected nor urgent, so its row shows nothing but the hover.
pub const HOVERED_TERMINAL: &str = "agents/6";

/// [`dock_workspace_model`] with the pointer on [`HOVERED_TERMINAL`]'s row.
#[must_use]
pub fn dock_workspace_hover_model() -> DockSidebarModel {
    DockSidebarModel {
        hovered: Some(format!("dock:attach:{HOVERED_TERMINAL}")),
        ..dock_workspace_model()
    }
}

fn hooks(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

/// The dock's Apps tab: four resident programs (two running, one paused, one faulted) and one
/// that failed at boot.
#[must_use]
pub fn dock_apps_model() -> DockSidebarModel {
    let live_apps = vec![
        DockLiveAppEntry {
            name: "tiler".to_owned(),
            enabled: true,
            kept: true,
            kept_current: true,
            hooks: hooks(&["arrange", "command"]),
            arrange_owner: true,
            fuel: 18_400,
            alloc_bytes: 96 * 1024,
            ..DockLiveAppEntry::default()
        },
        DockLiveAppEntry {
            name: "orbit-world".to_owned(),
            enabled: true,
            kept: true,
            hooks: hooks(&["world", "tick"]),
            muted_hooks: hooks(&["tick"]),
            world_owner: true,
            fuel: 1_260_000,
            alloc_bytes: 2 * 1024 * 1024,
            ..DockLiveAppEntry::default()
        },
        DockLiveAppEntry {
            name: "clock-hud".to_owned(),
            hooks: hooks(&["hud", "tick"]),
            fuel: 420,
            alloc_bytes: 8 * 1024,
            ..DockLiveAppEntry::default()
        },
        DockLiveAppEntry {
            name: "fleet-notifier".to_owned(),
            enabled: true,
            faulted: true,
            hooks: hooks(&["event", "hud"]),
            last_error: Some("fuel exhausted in on_event after 2000000 steps".to_owned()),
            ..DockLiveAppEntry::default()
        },
    ];
    DockSidebarModel {
        active_tab: DockTab::Apps,
        live_summary: DockLiveSummary {
            live_runtime: true,
            running_count: 2,
            total_count: live_apps.len(),
            world_owner: Some("orbit-world".to_owned()),
            arrange_owner: Some("tiler".to_owned()),
            boot_errors: vec![(
                "sketchbook".to_owned(),
                "line 12: unknown function `stage::pin_window`".to_owned(),
            )],
        },
        live_apps,
        // The host fills the lists for the Workspace tab only.
        surfaces: Vec::new(),
        hidden_terminals: Vec::new(),
        hidden_terminal_count: 0,
        ..dock_workspace_model()
    }
}

/// One fixture section of the palette: its category and its `(glyph, label, shortcut)` items.
type PaletteSection<'a> = (&'a str, &'a [(&'a str, &'a str, &'a str)]);

/// Entries from sections; `grouped` adds each section's header, as the palette does while
/// browsing.
fn palette_entries(sections: &[PaletteSection<'_>], grouped: bool) -> Vec<PaletteEntry> {
    let mut entries = Vec::new();
    let mut index = 0;
    for (category, items) in sections {
        if grouped {
            entries.push(PaletteEntry::Header((*category).to_owned()));
        }
        for (glyph, label, shortcut) in *items {
            entries.push(PaletteEntry::Item {
                index,
                label: (*label).to_owned(),
                category: (*category).to_owned(),
                shortcut: (*shortcut).to_owned(),
                glyph: (*glyph).to_owned(),
            });
            index += 1;
        }
    }
    entries
}

/// How many commands the fixture palette holds in all.
const PALETTE_TOTAL: usize = 41;

/// What the palette's query row says before anything is typed: the prefixes it knows.
pub const PALETTE_PLACEHOLDER: &str = "Search commands, @agents, #workspaces, /repos, > run";

/// The palette's seven scopes as `glyph-host` sends them, `active` the one shown.
#[must_use]
pub fn palette_scopes(active: &str) -> Vec<PaletteScopeChip> {
    [
        ("all", "", "All"),
        ("recent", "", "Recent"),
        ("fleet", "@", "Fleet"),
        ("layout", "", "Layout"),
        ("view", "#", "View"),
        ("repos", "/", "Repos"),
        ("run", ">", "Run"),
    ]
    .into_iter()
    .map(|(id, prefix, label)| PaletteScopeChip {
        id: id.to_owned(),
        prefix: prefix.to_owned(),
        label: label.to_owned(),
        active: id == active,
    })
    .collect()
}

/// The palette as it opens: every scope, grouped sections, nothing typed, the first item
/// selected and one further down under the pointer. Longer than its card, so the list scrolls.
#[must_use]
pub fn palette_browse_model() -> PaletteModel {
    let sections: &[PaletteSection<'_>] = &[
        (
            "Recent",
            &[
                ("›", "New Terminal", "Super+T"),
                ("▦", "Toggle Overview", "Super+O"),
                ("◆", "Spawn Agent…", ""),
            ],
        ),
        (
            "Fleet & Terminals",
            &[
                ("›", "New Terminal", "Super+T"),
                ("✎", "Rename Terminal…", ""),
                ("◧", "Split Terminal Right (Vertical)", "Super+D"),
                ("⬓", "Split Terminal Down (Horizontal)", "Shift+Super+D"),
                ("◆", "Spawn Agent…", ""),
            ],
        ),
        (
            "Windows & Layout",
            &[
                ("▤", "Toggle Tabbed Column", "Super+E"),
                ("▢", "Toggle Fullscreen", "Super+Enter"),
                ("❐", "Toggle Floating", "Shift+Super+F"),
                ("▭", "Equalize Split Sizes", "Ctrl+Super+="),
                ("×", "Close Window", "Super+W"),
                ("⊗", "Kill Focused (Permanent)", "Super+X"),
            ],
        ),
        (
            "View & Workspaces",
            &[
                ("◐", "Toggle 3D Perspective", "Super+3"),
                ("⊞", "Fit-All Overview", "Super+G"),
                ("↔", "Toggle Navigation Mode (Camera Pan / Row Slide)", ""),
            ],
        ),
    ];
    PaletteModel {
        placeholder: PALETTE_PLACEHOLDER.to_owned(),
        query_cursor: Some(0),
        entries: palette_entries(sections, true),
        selected: 0,
        hovered: Some(5),
        filtered_count: PALETTE_TOTAL,
        total_count: PALETTE_TOTAL,
        scopes: palette_scopes("all"),
        ..PaletteModel::default()
    }
}

/// The palette while searching: `tog` typed in every scope, eight ranked hits with their glyphs
/// and shortcuts, the second one selected. The scope row says what a tag would, so there are
/// no tags.
#[must_use]
pub fn palette_search_model() -> PaletteModel {
    let hits: &[PaletteSection<'_>] = &[
        ("View & Workspaces", &[("▦", "Toggle Overview", "Super+O")]),
        (
            "Windows & Layout",
            &[
                ("▢", "Toggle Fullscreen", "Super+Enter"),
                ("❐", "Toggle Floating", "Shift+Super+F"),
                ("▤", "Toggle Tabbed Column", "Super+E"),
            ],
        ),
        (
            "View & Workspaces",
            &[("◐", "Toggle 3D Perspective", "Super+3")],
        ),
        (
            "Apps & Stage",
            &[
                ("▥", "Toggle Dock Sidebar", "Super+B"),
                ("◫", "Toggle Minimap", "Super+M"),
                ("◔", "Toggle Perf HUD", "Super+F1"),
            ],
        ),
    ];
    let query = "tog";
    PaletteModel {
        query: query.to_owned(),
        query_cursor: Some(query.chars().count()),
        placeholder: PALETTE_PLACEHOLDER.to_owned(),
        entries: palette_entries(hits, false),
        selected: 1,
        filtered_count: 8,
        total_count: PALETTE_TOTAL,
        show_category_tags: true,
        scopes: palette_scopes("all"),
        ..PaletteModel::default()
    }
}

/// The palette as the rename prompt of the focused terminal, a new label typed.
#[must_use]
pub fn palette_rename_model() -> PaletteModel {
    let label = "api gateway logs";
    PaletteModel {
        query: label.to_owned(),
        query_cursor: Some(label.chars().count()),
        placeholder: "New terminal label (empty clears)…".to_owned(),
        entries: vec![
            PaletteEntry::Item {
                index: 0,
                label: format!("Rename default/1 to “{label}”"),
                category: String::new(),
                shortcut: "enter".to_owned(),
                glyph: String::new(),
            },
            PaletteEntry::Item {
                index: 1,
                label: "Esc cancels · an empty name shows the program's own title".to_owned(),
                category: String::new(),
                shortcut: String::new(),
                glyph: String::new(),
            },
        ],
        selected: 0,
        filtered_count: 1,
        total_count: 1,
        footer_hint: "↵ save  ·  Esc cancel".to_owned(),
        rename_mode: true,
        ..PaletteModel::default()
    }
}

fn model_chip(model: &str, label: &str, effort: Option<&str>) -> SpawnModelChoice {
    SpawnModelChoice {
        model: model.to_owned(),
        label: label.to_owned(),
        default_effort: effort.map(str::to_owned),
        ..SpawnModelChoice::default()
    }
}

/// The spawn modal in Agent mode with a loaded roster: three hosts (the offline one has no
/// roster), three harnesses, the second harness's models, a name typed and a cwd picked.
#[must_use]
pub fn spawn_agent_model() -> SpawnModalModel {
    let name = "api-refactor";
    let cwd = "~/dev/api-gateway";
    SpawnModalModel {
        mode: SpawnMode::Agent,
        focused_field: SpawnField::Name,
        hosts: vec![
            SpawnHostChoice {
                host: LOCAL_HOST.to_owned(),
                is_local: true,
                online: true,
                roster_count: 3,
            },
            SpawnHostChoice {
                host: REMOTE_HOST.to_owned(),
                is_local: false,
                online: true,
                roster_count: 2,
            },
            SpawnHostChoice {
                host: OFFLINE_HOST.to_owned(),
                is_local: false,
                online: false,
                roster_count: 0,
            },
        ],
        selected_host: 0,
        harnesses: vec![
            SpawnHarnessChoice {
                backend: "claude".to_owned(),
                label: "Claude".to_owned(),
                model_count: 3,
                available: true,
            },
            SpawnHarnessChoice {
                backend: "codex".to_owned(),
                label: "Codex".to_owned(),
                model_count: 4,
                available: true,
            },
            SpawnHarnessChoice {
                backend: "gemini".to_owned(),
                label: "Gemini".to_owned(),
                model_count: 2,
                available: false,
            },
        ],
        selected_harness: Some(1),
        models: vec![
            model_chip("", "default", None),
            model_chip("large", "large", Some("high")),
            model_chip("medium", "medium", Some("medium")),
            SpawnModelChoice {
                is_recent: true,
                ..model_chip("large-preview", "large-preview", Some("xhigh"))
            },
            SpawnModelChoice {
                available: false,
                ..model_chip("mini", "mini", Some("low"))
            },
        ],
        selected_model: Some(1),
        model_input: "large".to_owned(),
        model_cursor: Some(5),
        model_placeholder: "harness default — or type any model id".to_owned(),
        selected_effort: Some("high".to_owned()),
        name: name.to_owned(),
        name_cursor: Some(name.chars().count()),
        name_placeholder: "agent-7".to_owned(),
        cwd: cwd.to_owned(),
        cwd_cursor: Some(cwd.chars().count()),
        cwd_chips: vec![
            "~/dev/stage".to_owned(),
            cwd.to_owned(),
            "~/dev/docs-site".to_owned(),
            "~/dev/infra/deploy-scripts".to_owned(),
        ],
        ..SpawnModalModel::default()
    }
}

/// The right-click menu of an open, unfocused agent terminal's dock row
/// ([`CONTEXT_MENU_TERMINAL`]), the pointer on `Rename…`.
#[must_use]
pub fn context_menu_model() -> ContextMenuModel {
    let row = |label: &str, separator_before: bool| ContextMenuItem {
        label: label.to_owned(),
        enabled: true,
        separator_before,
        ..ContextMenuItem::default()
    };
    ContextMenuModel {
        title: format!("atlas · {CONTEXT_MENU_TERMINAL}"),
        items: vec![
            ContextMenuItem {
                label: "Copy".to_owned(),
                enabled: false,
                ..ContextMenuItem::default()
            },
            row("Paste", false),
            row("Rename…", true),
            row("Split Right", true),
            row("Split Down", false),
            row("Focus", true),
            row("Hide Window", true),
            ContextMenuItem {
                label: "Kill Terminal".to_owned(),
                hint: "click 2×".to_owned(),
                enabled: true,
                danger: true,
                separator_before: false,
            },
        ],
        selected: Some(2),
    }
}

/// A window of the title-bar scene: its bar's model and a few lines its terminal shows.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFixture {
    pub title_bar: TitleBarModel,
    pub body: Vec<String>,
}

fn body(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|s| (*s).to_owned()).collect()
}

/// Three windows: a focused tabbed column, an urgent agent waiting for an answer in a second
/// tabbed column, and an unfocused agent with a title longer than its bar.
#[must_use]
pub fn window_fixtures() -> Vec<WindowFixture> {
    vec![
        WindowFixture {
            title_bar: TitleBarModel {
                window_id: 11,
                title: "zsh: glyph-ui".to_owned(),
                app_id: "glyph.terminal".to_owned(),
                focused: true,
                urgent: false,
                tabs: vec![
                    (11, "zsh: glyph-ui".to_owned(), true),
                    (12, "nvim src/dock/lists.rs".to_owned(), false),
                    (
                        13,
                        "cargo watch -x 'nextest run -p glyph-ui'".to_owned(),
                        false,
                    ),
                ],
                status_badge: None,
                leading_inset: 0.0,
                ..TitleBarModel::default()
            },
            body: body(&[
                "$ cargo nextest run -p glyph-ui",
                "    Starting 412 tests across 3 binaries",
                "        PASS [   0.012s] glyph-ui dock::tests::rows_keep_their_order",
                "        PASS [   0.009s] glyph-ui palette::tests::search_shows_category_tags",
                "     Summary [   1.204s] 412 tests run: 412 passed, 0 skipped",
                "$ ",
            ]),
        },
        WindowFixture {
            title_bar: TitleBarModel {
                window_id: 22,
                title: "birch".to_owned(),
                app_id: "glyph.terminal".to_owned(),
                focused: false,
                urgent: true,
                tabs: vec![
                    (22, "birch".to_owned(), true),
                    (24, "delta".to_owned(), false),
                ],
                status_badge: Some(("WAIT".to_owned(), PILL_WAIT)),
                leading_inset: 0.0,
                ..TitleBarModel::default()
            },
            body: body(&[
                "birch: the migration touches 14 files.",
                "Apply it to the staging database? [y/N]",
            ]),
        },
        WindowFixture {
            title_bar: TitleBarModel {
                window_id: 21,
                title: "atlas: refactor the api-gateway retry middleware and its tests".to_owned(),
                app_id: "glyph.terminal".to_owned(),
                focused: false,
                urgent: false,
                tabs: Vec::new(),
                status_badge: Some(("RUN".to_owned(), PILL_RUN)),
                leading_inset: 0.0,
                ..TitleBarModel::default()
            },
            body: body(&[
                "atlas: reading services/api-gateway/src/retry.rs",
                "atlas: 3 call sites still use the old backoff",
                "atlas: running the middleware tests",
            ]),
        },
    ]
}
