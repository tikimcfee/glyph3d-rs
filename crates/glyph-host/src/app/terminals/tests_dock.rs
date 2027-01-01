//! Unit tests for dock machine/group/terminal tree building, three-way sorting, local agent
//! badges and palette jumps, split CWD resolution, and offline-host checks.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use glyph_wm::{SplitPlacement, SurfaceId, WindowSpec, WmAction, WmState};
use term_session::{NsState, Snapshot, Target};
use winit::keyboard::KeyCode;

use super::spawn::is_remote_host_known_offline;
use super::*;
use crate::app::control::tests::{private_dir, test_app};
use crate::app::tests::ScratchDir;
use crate::app::wayland::format_exited_app_detail;
use crate::fleet_bridge::{FleetBridge, FleetHostInfo};
use crate::input::HostKeyCommand;
use crate::keybinds::is_modifier_keycode;
use crate::kill_arm::{ArmedKillState, ArmedKillTarget};
use crate::launcher::ExitedApp;
use crate::providers::HostProvider;
use crate::terminal_plan::group_rows;

#[test]
fn remote_terminal_with_matching_title_receives_no_local_agent_badge_or_palette_jump() {
    use crate::fleet_bridge::{AgentStatus, FleetAgent};
    use crate::providers::terminal::TerminalProvider;
    use term_session::Target;

    let local_agent = FleetAgent {
        name: "lead".to_owned(),
        host: "node-1".to_owned(),
        status: AgentStatus::Processing,
        session: "agent-lead".to_owned(),
        backend: "claude".to_owned(),
        ..FleetAgent::default()
    };
    let fleet = FleetBridge::from_static(vec![local_agent.clone()]);

    let remote_surface = SurfaceId(900);
    let remote_term = TerminalProvider::waiting(
        remote_surface,
        Target::bus_stream("/run/bus/stream.sock", "peer-box", "agents"),
        "agent-lead".into(),
        Some("lead".into()),
        "dialing",
        (9.0, 18.0),
    );
    assert!(remote_term.is_remote());
    assert_eq!(remote_term.termd_id(), None);

    let local_surface = SurfaceId(901);
    let local_term = TerminalProvider::waiting(
        local_surface,
        Target::namespace("agents"),
        "agent-lead".into(),
        Some("lead".into()),
        "attaching",
        (9.0, 18.0),
    );

    let mut providers = HashMap::new();
    providers.insert(
        remote_surface,
        HostProvider::Terminal(Box::new(remote_term)),
    );
    providers.insert(local_surface, HostProvider::Terminal(Box::new(local_term)));

    // Remote window titled "lead" gets NO local badge; local window titled "lead" DOES.
    assert_eq!(
        local_terminal_badge(&fleet, providers.get(&remote_surface), "lead"),
        None
    );
    assert!(local_terminal_badge(&fleet, providers.get(&local_surface), "lead").is_some());

    // Palette jump must point to the local window, never the remote window (even if remote
    // appears first).
    let mut wm = WmState::new();
    let (_out, _ws) = wm.add_output("o", (1600.0, 1000.0), 1.0);
    let remote_win = wm
        .open_window(WindowSpec::new(remote_surface, "lead", "glyph.terminal"))
        .expect("open remote win");
    let local_win = wm
        .open_window(WindowSpec::new(local_surface, "lead", "glyph.terminal"))
        .expect("open local win");
    let jumps: Vec<PaletteCommand> =
        collect_open_pane_palette_jumps(&wm, &providers, &[local_agent], None, None)
            .into_iter()
            .map(|e| e.command)
            .filter(|cmd| cmd.label.starts_with("Agent:"))
            .collect();
    assert_eq!(jumps.len(), 1);
    assert_eq!(
        jumps[0].command,
        HostKeyCommand::Wm(WmAction::FocusWindow(local_win)),
        "palette jump must target local window {local_win:?}, not remote {remote_win:?}"
    );
}

#[test]
fn repo_error_notice_label_classifies_common_failures() {
    assert_eq!(
        repo_error_notice_label("refusing to open home directory '/tmp/h' as a 3D repo"),
        "REPO ERR: home dir"
    );
    assert_eq!(
        repo_error_notice_label("refusing to open filesystem root '/' as a 3D repo"),
        "REPO ERR: root dir"
    );
    assert_eq!(
        repo_error_notice_label(
            "repo '/tmp/big' exceeds Stage preflight limit (>50000 source files)"
        ),
        "REPO ERR: too large"
    );
    assert_eq!(
        repo_error_notice_label("[hyper] Refused: host blocks need 157 GiB"),
        "REPO ERR: too large"
    );
    assert_eq!(
        repo_error_notice_label("repo scene path is not a directory: /nope"),
        "REPO ERR: bad path"
    );
    assert_eq!(
        repo_error_notice_label("missing or unreadable baked atlas asset curves.bin"),
        "REPO ERR: no atlas"
    );
    assert_eq!(repo_error_notice_label("unexpected failure"), "REPO ERR");
    assert!(is_modifier_keycode(KeyCode::SuperLeft));
    assert!(!is_modifier_keycode(KeyCode::KeyB));

    let exited = ExitedApp {
        pid: 9999,
        name: "vscodium".to_owned(),
        argv: vec!["vscodium-electron".to_owned()],
        exit_code: Some(1),
        signal: None,
        elapsed_ms: 420,
        terminated_by_host: false,
        stderr_tail: Some("line 1\nMissing X server or $DISPLAY\n".to_owned()),
        log_path: Some(PathBuf::from("/tmp/apps/vscodium.log")),
    };
    assert!(exited.is_unexpected_failure());
    let detail = format_exited_app_detail(&exited);
    assert!(detail.contains("pid=9999"), "{detail}");
    assert!(detail.contains("elapsed=420ms"), "{detail}");
    assert!(detail.contains("log=/tmp/apps/vscodium.log"), "{detail}");
    assert!(detail.contains("Missing X server or $DISPLAY"), "{detail}");
}

#[test]
fn group_entries_mark_open_terminals_and_carry_kill_arm() {
    assert_eq!(
        shorten_cwd_for_dock("/var/example-user", Some("/var/example-user")),
        "~"
    );
    assert_eq!(
        shorten_cwd_for_dock("/var/example-user/dev/glyph", Some("/var/example-user/")),
        "~/dev/glyph"
    );
    assert_eq!(
        shorten_cwd_for_dock("/var/example-user2/x", Some("/var/example-user")),
        "…/example-user2/x"
    );
    assert_eq!(
        shorten_cwd_for_dock(
            "/var/example-user/dev/glyph/crates/ui",
            Some("/var/example-user")
        ),
        "…/crates/ui"
    );
    assert_eq!(shorten_cwd_for_dock("/srv/a/b/c", None), "…/b/c");
    assert_eq!(shorten_cwd_for_dock("  ", Some("/var/example-user")), "");

    let mk_info = |id: &str, title: &str, cwd: &str| TermInfo {
        id: id.to_owned(),
        handle: 0,
        pid: 123,
        argv: vec!["zsh".to_owned()],
        cwd: cwd.to_owned(),
        cols: 80,
        rows: 24,
        title: title.to_owned(),
        label: String::new(),
        alt: false,
        seq: 0,
        created_at: 0,
        subscribers: Default::default(),
        owner: None,
    };
    let mut labeled = mk_info("t-hid-a", "worker", "/var/example-user");
    labeled.label = "build-worker".to_owned();
    let cached = vec![
        mk_info("t-open", "editor", "/var/example-user/dev"),
        mk_info("t-hid-b", "", "/var/example-user/dev/repo"),
        labeled,
    ];
    let ns = Target::namespace("g");
    let snapshot = Snapshot {
        version: 1,
        namespaces: [(ns.clone(), NsState::Live(cached))].into_iter().collect(),
    };
    let open = HashSet::from([(ns.clone(), "t-open".to_owned())]);
    let rows = group_rows(&snapshot, &ns, &open, &HashSet::new());
    let fleet = FleetBridge::disabled();
    let mut arm = ArmedKillState::new();
    let t0 = Instant::now();
    arm.trigger(
        ArmedKillTarget::Terminal(ns.clone(), "t-hid-b".to_owned()),
        t0,
    );

    let rows = group_entries(
        &rows,
        &fleet,
        &arm,
        t0 + Duration::from_millis(750),
        Some("/var/example-user"),
    );
    assert_eq!(rows.len(), 4);
    assert_eq!((rows[0].title.as_str(), rows[0].group), ("g", Some(false)));
    assert_eq!(rows[0].subtitle, "3");
    assert_eq!(rows[1].termd_id, "g/t-hid-a");
    assert_eq!(rows[1].title, "build-worker");
    assert_eq!(rows[1].subtitle, "~");
    assert_eq!(rows[1].kill_armed_progress, 0.0);

    assert_eq!(rows[2].termd_id, "g/t-hid-b");
    assert_eq!(rows[2].title, "t-hid-b");
    assert_eq!(rows[2].subtitle, "~/dev/repo");
    assert!(!rows[2].open);
    assert!((rows[2].kill_armed_progress - 0.75).abs() < 1e-3);
    assert!(rows[3].open);
}

#[test]
fn a_group_not_answered_yet_says_connecting() {
    let start = Target::namespace("g");
    let remote = Target::bus_stream("/run/bus/stream.sock", "box", "agents");
    let snapshot = Snapshot {
        version: 1,
        namespaces: [(remote, NsState::Connecting)].into_iter().collect(),
    };
    let rows = group_rows(&snapshot, &start, &HashSet::new(), &HashSet::new());
    let arm = ArmedKillState::new();
    let fleet = FleetBridge::disabled();
    let entries = group_entries(&rows, &fleet, &arm, Instant::now(), None);
    let said: Vec<(&str, &str, bool)> = entries
        .iter()
        .map(|e| (e.title.as_str(), e.subtitle.as_str(), e.open))
        .collect();
    assert_eq!(
        said,
        vec![
            ("g", "connecting", false),
            ("agents@box", "connecting", false)
        ]
    );
}

#[test]
fn resolve_split_cwd_prefers_live_pwd_then_cached_then_repo_and_rejects_missing() {
    let dir_live = ScratchDir::new("split-cwd-live");
    let dir_cached = ScratchDir::new("split-cwd-cached");
    let dir_repo = ScratchDir::new("split-cwd-repo");
    let missing = dir_live.0.join("does-not-exist");

    // 1. Live OSC-7 pwd wins over cached TermInfo::cwd.
    let got = resolve_split_cwd_from_candidates(
        Some(dir_live.0.to_str().unwrap()),
        Some(dir_cached.0.to_str().unwrap()),
        Some(&dir_repo.0),
    );
    assert_eq!(got.as_deref(), dir_live.0.to_str());

    // 2. Missing/blank live pwd falls back cleanly to cached cwd.
    let got = resolve_split_cwd_from_candidates(
        Some(missing.to_str().unwrap()),
        Some(dir_cached.0.to_str().unwrap()),
        Some(&dir_repo.0),
    );
    assert_eq!(got.as_deref(), dir_cached.0.to_str());

    // 3. Repo directory works when focused surface is a 3D Repo.
    let got = resolve_split_cwd_from_candidates(Some("   "), None, Some(&dir_repo.0));
    assert_eq!(got.as_deref(), dir_repo.0.to_str());

    // 4. All missing -> None (g3d-termd uses default login shell CWD).
    let got = resolve_split_cwd_from_candidates(
        Some(missing.to_str().unwrap()),
        Some(missing.to_str().unwrap()),
        Some(&missing),
    );
    assert_eq!(got, None);
}

#[test]
fn remote_host_offline_check_is_case_insensitive() {
    let hosts = vec![
        FleetHostInfo {
            name: "Local-Box".to_owned(),
            is_local: true,
            up: false,
            termd_namespaces: vec!["default".to_owned()],
        },
        FleetHostInfo {
            name: "Peer-Host".to_owned(),
            is_local: false,
            up: false,
            termd_namespaces: vec!["default".to_owned()],
        },
        FleetHostInfo {
            name: "Online-Host".to_owned(),
            is_local: false,
            up: true,
            termd_namespaces: vec!["default".to_owned()],
        },
    ];
    // Lowercased dest host from `parse_remote_tty_target` matches mixed-case fleet entry.
    assert!(is_remote_host_known_offline(&hosts, "peer-host"));
    assert!(is_remote_host_known_offline(&hosts, "PEER-HOST"));
    // Online remote host and local host are never reported as offline remotes.
    assert!(!is_remote_host_known_offline(&hosts, "online-host"));
    assert!(!is_remote_host_known_offline(&hosts, "local-box"));
    assert!(!is_remote_host_known_offline(&hosts, "unknown-host"));
}

fn test_term_info(id: &str, title: &str, cwd: &str) -> termd_client::TermInfo {
    termd_client::TermInfo {
        id: id.to_owned(),
        handle: 0,
        pid: 123,
        argv: vec!["sh".to_owned()],
        cwd: cwd.to_owned(),
        cols: 80,
        rows: 24,
        title: title.to_owned(),
        label: String::new(),
        alt: false,
        seq: 0,
        created_at: 0,
        subscribers: Default::default(),
        owner: None,
    }
}

#[test]
fn dock_groups_machine_tree_hidden_filter_and_truthful_badge_count() {
    let dir = private_dir("dock-machine-hidden");
    let mut app = test_app(&dir.0);
    let sock = dir.0.join("bus.sock");
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".to_owned()),
        vec![
            FleetHostInfo {
                name: "workstation".to_owned(),
                is_local: true,
                up: true,
                termd_namespaces: vec!["default".into(), "agents".into(), "rmux-bus".into()],
            },
            FleetHostInfo {
                name: "Laptop-M2".to_owned(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["default".into()],
            },
            FleetHostInfo {
                name: "idle-box".to_owned(),
                is_local: false,
                up: true,
                termd_namespaces: vec![],
            },
            FleetHostInfo {
                name: "offline-phone".to_owned(),
                is_local: false,
                up: false,
                termd_namespaces: vec![],
            },
        ],
        vec![],
    );

    let local_default = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "default".into(),
    };
    app.terms.local = local_default.clone();
    let local_agents = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "agents".into(),
    };
    let local_bus = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "rmux-bus".into(),
    };
    let remote_default = Target::bus_stream(&sock, "laptop-m2", "default");

    let _ = app
        .open_terminal_window(
            local_default.clone(),
            "t-open".into(),
            Some("shell".into()),
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("open local terminal");

    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [
            (
                local_default,
                NsState::Live(vec![
                    test_term_info("t-open", "shell", "/srv/app"),
                    test_term_info("t-hid", "bg-worker", "/srv/app"),
                ]),
            ),
            (local_agents, NsState::Live(vec![])),
            (
                local_bus,
                NsState::Live(vec![test_term_info("bus-1", "bus", "/srv/bus")]),
            ),
            (
                remote_default,
                NsState::Live(vec![test_term_info("r-hid", "remote-bg", "/srv/work")]),
            ),
        ]
        .into_iter()
        .collect(),
    });

    let out = app.wm.seat.active_output.expect("active output");
    let windows = crate::dock::collect_dock_surfaces(&app.wm, out, |_| ("TERM".to_owned(), None));

    // 1. Default (`show_hidden_terminals == false`): every group header stays visible, hidden
    // child rows are omitted, online host with 0 terminals (`idle-box`) renders a machine row,
    // offline empty host (`offline-phone`) is omitted, and `hidden_count` totals all 3 hidden.
    let mut cfg = crate::dock::DockConfig::default();
    let (rows, total_hidden) = app.build_dock_group_entries(Instant::now(), &windows, &cfg);
    assert_eq!(total_hidden, 3);

    let machines: Vec<(&str, bool, bool)> = rows
        .iter()
        .filter(|r| r.machine.is_some())
        .map(|r| (r.termd_id.as_str(), r.is_local, r.open))
        .collect();
    assert_eq!(
        machines,
        vec![
            ("workstation", true, true),
            ("idle-box", false, true),
            ("Laptop-M2", false, true),
        ],
        "local first, then online remote machines A-Z including 0-terminal online host"
    );

    let bus_hdr = rows
        .iter()
        .find(|r| r.termd_id == "rmux-bus")
        .expect("rmux-bus header stays visible");
    assert_eq!(bus_hdr.group, Some(true));
    assert_eq!(bus_hdr.hidden_count, 1);
    assert_eq!(bus_hdr.subtitle, "1 hidden");
    assert!(bus_hdr.indented);

    // Remote group header uses crisp short title `"default"`, canonical key `"default@laptop-m2"`.
    let remote_hdr = rows
        .iter()
        .find(|r| r.termd_id == "default@laptop-m2")
        .expect("remote group header");
    assert_eq!(remote_hdr.title, "default");
    assert_eq!(remote_hdr.hidden_count, 1);
    assert_eq!(remote_hdr.subtitle, "1 hidden");
    assert!(remote_hdr.indented);

    // Only open terminal row is emitted when `Hidden` is OFF.
    let child_ids: Vec<&str> = rows
        .iter()
        .filter(|r| r.machine.is_none() && r.group.is_none())
        .map(|r| r.termd_id.as_str())
        .collect();
    assert_eq!(
        child_ids,
        vec![format!("{}/t-open", group_key(&app.terms.local))]
    );

    // 2. Toggle `show_hidden_terminals == true`: untouched groups open up and reveal all 3 hidden rows.
    cfg.show_hidden_terminals = true;
    let (rows_shown, total_hidden_shown) =
        app.build_dock_group_entries(Instant::now(), &windows, &cfg);
    assert_eq!(total_hidden_shown, 3);
    let revealed: Vec<&str> = rows_shown
        .iter()
        .filter(|r| r.machine.is_none() && r.group.is_none())
        .map(|r| r.termd_id.as_str())
        .collect();
    assert!(
        revealed.iter().any(|id| id.ends_with("/t-hid")),
        "{revealed:?}"
    );
    assert!(revealed.contains(&"rmux-bus/bus-1"), "{revealed:?}");
    assert!(
        revealed.contains(&"default@laptop-m2/r-hid"),
        "{revealed:?}"
    );

    // 3. Folding `Laptop-M2` hides its groups/terminals but keeps `total_hidden == 3` truthful.
    app.install_output_hud_layers(out);
    assert!(app
        .dock_for_mut(out)
        .unwrap()
        .toggle_machine_collapsed("laptop-m2"));
    let (rows_folded, total_hidden_folded) =
        app.build_dock_group_entries(Instant::now(), &windows, &cfg);
    assert_eq!(total_hidden_folded, 3);
    assert!(rows_folded
        .iter()
        .any(|r| r.termd_id == "Laptop-M2" && r.machine == Some(true)));
    assert!(!rows_folded
        .iter()
        .any(|r| r.termd_id == "default@laptop-m2"));
}

#[test]
fn dock_groups_three_way_sort_host_active_and_name() {
    use crate::dock::{DockConfig, DockGroupSort};

    let dir = private_dir("dock-three-way-sort");
    let mut app = test_app(&dir.0);
    let sock = dir.0.join("bus.sock");
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("zeta-box".to_owned()),
        vec![
            FleetHostInfo {
                name: "zeta-box".to_owned(),
                is_local: true,
                up: true,
                termd_namespaces: vec!["default".into(), "agents".into(), "zz-custom".into()],
            },
            FleetHostInfo {
                name: "alpha-mac".to_owned(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["default".into(), "work".into()],
            },
            FleetHostInfo {
                name: "beta-old".to_owned(),
                is_local: false,
                up: false,
                termd_namespaces: vec!["ops".into()],
            },
        ],
        vec![],
    );

    let local_default = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "default".into(),
    };
    app.terms.local = local_default.clone();
    let local_agents = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "agents".into(),
    };
    let local_custom = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "zz-custom".into(),
    };
    let alpha_default = Target::bus_stream(&sock, "alpha-mac", "default");
    let alpha_work = Target::bus_stream(&sock, "alpha-mac", "work");
    let beta_ops = Target::bus_stream(&sock, "beta-old", "ops");

    // Open unfocused local terminal, then focused remote terminal in `work@alpha-mac`.
    let _ = app
        .open_terminal_window(
            local_default.clone(),
            "z-local".into(),
            Some("z-local".into()),
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("open local");
    let _ = app
        .open_terminal_window(
            alpha_work.clone(),
            "a-open".into(),
            Some("z-focused".into()),
            "waiting",
            SplitPlacement::Default,
            true,
        )
        .expect("open focused remote");

    app.terms.set_snapshot_for_test(Snapshot {
        version: 1,
        namespaces: [
            (
                local_default,
                NsState::Live(vec![test_term_info("z-local", "z-local", "/srv")]),
            ),
            (local_agents, NsState::Live(vec![])),
            (local_custom, NsState::Live(vec![])),
            (alpha_default, NsState::Live(vec![])),
            (
                alpha_work,
                NsState::Live(vec![
                    test_term_info("a-open", "z-focused", "/srv"),
                    test_term_info("b-hid", "a-hidden", "/srv"),
                ]),
            ),
            (beta_ops, NsState::Connecting),
        ]
        .into_iter()
        .collect(),
    });

    let out = app.wm.seat.active_output.expect("active output");
    let windows = crate::dock::collect_dock_surfaces(&app.wm, out, |w| {
        let kind = match app.providers.get(&w.surface) {
            Some(HostProvider::Terminal(t)) if t.is_remote() => "RMT",
            _ => "TERM",
        };
        (kind.to_owned(), None)
    });

    let machine_order = |sort: DockGroupSort| -> Vec<String> {
        let cfg = DockConfig {
            show_hidden_terminals: true,
            group_sort: sort,
            ..DockConfig::default()
        };
        app.build_dock_group_entries(Instant::now(), &windows, &cfg)
            .0
            .into_iter()
            .filter(|r| r.machine.is_some())
            .map(|r| r.termd_id)
            .collect()
    };

    // 1. Host: local `zeta-box`, then online `alpha-mac`, then offline `beta-old`.
    assert_eq!(
        machine_order(DockGroupSort::Host),
        vec!["zeta-box", "alpha-mac", "beta-old"]
    );

    // 2. Active: `alpha-mac` (has focused pane) bubbles above local `zeta-box`.
    assert_eq!(
        machine_order(DockGroupSort::Active),
        vec!["alpha-mac", "zeta-box", "beta-old"]
    );
    let active_rows = app
        .build_dock_group_entries(
            Instant::now(),
            &windows,
            &DockConfig {
                show_hidden_terminals: true,
                group_sort: DockGroupSort::Active,
                ..DockConfig::default()
            },
        )
        .0;
    let alpha_groups: Vec<&str> = active_rows
        .iter()
        .skip_while(|r| r.termd_id != "alpha-mac")
        .skip(1)
        .take_while(|r| r.machine.is_none())
        .filter(|r| r.group.is_some())
        .map(|r| r.title.as_str())
        .collect();
    assert_eq!(alpha_groups, vec!["work", "default"]);

    // 3. Name: machines A-Z (`alpha-mac`, `beta-old`, `zeta-box`), groups A-Z, terminals A-Z.
    assert_eq!(
        machine_order(DockGroupSort::Name),
        vec!["alpha-mac", "beta-old", "zeta-box"]
    );
    let name_rows = app
        .build_dock_group_entries(
            Instant::now(),
            &windows,
            &DockConfig {
                show_hidden_terminals: true,
                group_sort: DockGroupSort::Name,
                ..DockConfig::default()
            },
        )
        .0;
    let alpha_work_terms: Vec<&str> = name_rows
        .iter()
        .skip_while(|r| r.termd_id != "work@alpha-mac")
        .skip(1)
        .take_while(|r| r.machine.is_none() && r.group.is_none())
        .map(|r| r.title.as_str())
        .collect();
    assert_eq!(
        alpha_work_terms,
        vec!["a-hidden", "z-focused"],
        "Name sort orders terminals strictly A-Z by display title"
    );
}

#[test]
fn spawn_mode_for_host_picks_agent_for_local_or_rostered_host_and_shell_otherwise() {
    let dir = private_dir("dock-spawn-host-mode");
    let mut app = test_app(&dir.0);
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".to_owned()),
        vec![
            FleetHostInfo {
                name: "workstation".to_owned(),
                is_local: true,
                up: true,
                termd_namespaces: vec!["default".into()],
            },
            FleetHostInfo {
                name: "shell-only-peer".to_owned(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["default".into()],
            },
        ],
        vec![],
    );
    assert_eq!(
        app.spawn_mode_for_host("workstation"),
        glyph_ui::SpawnMode::Agent
    );
    assert_eq!(
        app.spawn_mode_for_host("shell-only-peer"),
        glyph_ui::SpawnMode::Shell
    );
}

#[test]
fn omnibar_live_collectors_cover_open_panes_zstack_tabs_floats_hidden_terms_and_workspaces() {
    use crate::fleet_bridge::{AgentStatus, FleetAgent};
    use crate::providers::terminal::TerminalProvider;

    let mut wm = WmState::new();
    let (out, ws1) = wm.add_output("DP-1", (1600.0, 1000.0), 1.0);
    let mut providers: HashMap<SurfaceId, HostProvider> = HashMap::new();

    // Local agent terminal + plain local terminal + remote terminal on ws1 (with tabbed column +
    // Z-stack back-layer chat!).
    let local_agent_surf = SurfaceId(10);
    let local_shell_surf = SurfaceId(11);
    let dup_shell_surf = SurfaceId(12);
    let remote_surf = SurfaceId(13);
    let chat_surf = SurfaceId(14);
    let pane_surf = SurfaceId(15);

    let local_agent_term = TerminalProvider::waiting(
        local_agent_surf,
        Target::namespace("agents"),
        "agent-lead".into(),
        Some("lead".into()),
        "attaching",
        (9.0, 18.0),
    );
    let local_shell_a = TerminalProvider::waiting(
        local_shell_surf,
        Target::namespace("default"),
        "term-a".into(),
        Some("zsh".into()),
        "attaching",
        (9.0, 18.0),
    );
    let local_shell_b = TerminalProvider::waiting(
        dup_shell_surf,
        Target::namespace("default"),
        "term-b".into(),
        Some("zsh".into()),
        "attaching",
        (9.0, 18.0),
    );
    let remote_term = TerminalProvider::waiting(
        remote_surf,
        Target::bus_stream("/run/bus/stream.sock", "m2", "agents"),
        "agent-lead".into(),
        Some("lead".into()),
        "dialing",
        (9.0, 18.0),
    );
    providers.insert(
        local_agent_surf,
        HostProvider::Terminal(Box::new(local_agent_term)),
    );
    providers.insert(
        local_shell_surf,
        HostProvider::Terminal(Box::new(local_shell_a)),
    );
    providers.insert(
        dup_shell_surf,
        HostProvider::Terminal(Box::new(local_shell_b)),
    );
    providers.insert(remote_surf, HostProvider::Terminal(Box::new(remote_term)));
    providers.insert(
        chat_surf,
        HostProvider::AgentChat(Box::new(crate::providers::AgentChatProvider::new(
            chat_surf,
            crate::providers::agent_chat::AgentChatBinding {
                agent_name: "lead".into(),
                host: None,
                harness: "agy".into(),
                session_id: "sess-1".into(),
            },
            None,
            None,
            std::sync::Arc::new(|| {}),
        ))),
    );

    let w_agent = wm
        .open_window(WindowSpec::new(local_agent_surf, "lead", "glyph.terminal"))
        .unwrap();
    // Attach Chat as a Z-stack back layer behind `w_agent`.
    let w_chat = wm
        .open_window_in_z_stack(
            w_agent,
            WindowSpec::new(chat_surf, "Chat: lead", "glyph.agent_chat"),
            false,
        )
        .unwrap();
    let w_shell_a = wm
        .open_window(WindowSpec::new(local_shell_surf, "zsh", "glyph.terminal"))
        .unwrap();
    let w_shell_b = wm
        .open_window(WindowSpec::new(dup_shell_surf, "zsh", "glyph.terminal"))
        .unwrap();
    // Stack w_shell_b into w_shell_a's column and enable tabbed mode so one is an inactive tab.
    wm.dispatch(WmAction::ConsumeOrExpel(glyph_wm::Side::Left));
    wm.dispatch(WmAction::ToggleTabbed);
    let w_remote = wm
        .open_window(WindowSpec::new(remote_surf, "lead", "glyph.terminal"))
        .unwrap();

    // Second workspace with a floating content pane.
    wm.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "tools".into(),
    });
    let ws2 = wm.active_workspace().unwrap();
    assert_ne!(ws1, ws2);
    let w_pane = wm
        .open_window(WindowSpec::new(pane_surf, "machine-fleet", "machine.fleet"))
        .unwrap();
    wm.dispatch(WmAction::ToggleFloating);
    wm.dispatch(WmAction::ToggleFloatPin(w_pane));
    // Switch back to ws1 so ws2's pinned floating pane stays on a non-active workspace.
    wm.dispatch(WmAction::SwitchWorkspace(ws1));

    let local_agent = FleetAgent {
        name: "lead".to_owned(),
        host: "workstation".to_owned(),
        status: AgentStatus::Processing,
        session: "agent-lead".to_owned(),
        ..FleetAgent::default()
    };

    let open_jumps = collect_open_pane_palette_jumps(
        &wm,
        &providers,
        std::slice::from_ref(&local_agent),
        Some(out),
        None,
    );
    let find_entry = |win_id: glyph_wm::WindowId| {
        open_jumps
            .iter()
            .find(|e| e.command.command == HostKeyCommand::Wm(WmAction::FocusWindow(win_id)))
            .cloned()
    };

    // Local agent terminal matches as Agent (front-of-stack), while remote "lead" stays remote.
    let agent_entry = find_entry(w_agent).expect("local agent jump");
    assert!(
        agent_entry.command.label.starts_with("Agent: lead [RUN]"),
        "{}",
        agent_entry.command.label
    );
    assert_eq!(agent_entry.live_kind, LiveTargetKind::OpenFront);
    assert!(agent_entry.search_blob.unwrap().contains("agent-lead"));

    let remote_entry = find_entry(w_remote).expect("remote terminal jump");
    assert!(
        remote_entry
            .command
            .label
            .starts_with("Terminal: lead (agents@m2)"),
        "{}",
        remote_entry.command.label
    );
    assert_eq!(remote_entry.command.shortcut, "remote");

    // Duplicate local "zsh" terminals (one an inactive tab) are both listed and disambiguated,
    // and inactive tab gets OpenBack + `"tab"` without `"zstack"` or `"hidden"`.
    let sh_a = find_entry(w_shell_a).expect("shell a jump");
    let sh_b = find_entry(w_shell_b).expect("shell b jump");
    assert_ne!(
        sh_a.command.label, sh_b.command.label,
        "duplicate titles must be disambiguated"
    );
    assert!(
        sh_a.command.label.contains("#term-a"),
        "{}",
        sh_a.command.label
    );
    assert!(
        sh_b.command.label.contains("#term-b"),
        "{}",
        sh_b.command.label
    );
    let (active_tab, inactive_tab) = if wm.is_inactive_tab(w_shell_a) {
        (&sh_b, &sh_a)
    } else {
        (&sh_a, &sh_b)
    };
    assert_eq!(active_tab.live_kind, LiveTargetKind::OpenFront);
    assert_eq!(inactive_tab.live_kind, LiveTargetKind::OpenBack);
    let inactive_blob = inactive_tab.search_blob.as_deref().unwrap();
    assert!(inactive_blob.contains("tab"), "{inactive_blob}");
    assert!(!inactive_blob.contains("zstack"), "{inactive_blob}");
    assert!(!inactive_blob.contains("hidden"), "{inactive_blob}");

    // Z-stack back-layer AgentChat gets OpenBack + `"zstack"` without `"tab"`.
    let chat_entry = find_entry(w_chat).expect("z-stack chat jump");
    let chat_blob = chat_entry.search_blob.as_deref().unwrap();
    assert_eq!(chat_entry.command.label, "Chat: lead");
    assert_eq!(chat_entry.live_kind, LiveTargetKind::OpenBack);
    assert!(chat_blob.contains("zstack"), "{chat_blob}");
    assert!(!chat_blob.contains("tab"), "{chat_blob}");

    // Floating pane on non-active workspace "tools" carries workspace suffix + float search tag
    // and stays OpenFront (not misclassified as an inactive tab).
    let pane_entry = find_entry(w_pane).expect("non-active float pane jump");
    assert_eq!(pane_entry.command.label, "Pane: machine-fleet · tools");
    assert_eq!(pane_entry.live_kind, LiveTargetKind::OpenFront);
    assert!(pane_entry.search_blob.unwrap().contains("float"));

    // Hidden live g3d-termd terminals exclude mounted ones and emit AttachHiddenTerminal.
    let mut open_info = test_term_info("term-a", "zsh", "/home/user/dev/a");
    open_info.label = "open-shell".into();
    let mut hidden_info = test_term_info("term-hidden", "zsh", "/home/user/dev/machine");
    hidden_info.label = "scratch".into();
    let mut snap = Snapshot::default();
    snap.namespaces.insert(
        Target::namespace("default"),
        NsState::Live(vec![open_info, hidden_info]),
    );
    let hidden = collect_hidden_terminal_palette_jumps(
        &snap,
        |_target, id| id == "term-a",
        &[local_agent],
        Some("/home/user"),
    );
    assert_eq!(hidden.len(), 1);
    assert_eq!(
        hidden[0].command.label,
        "Terminal: scratch · ~/dev/machine (hidden)"
    );
    assert_eq!(
        hidden[0].command.command,
        HostKeyCommand::AttachHiddenTerminal("default/term-hidden".to_owned())
    );
    assert_eq!(hidden[0].live_kind, LiveTargetKind::HiddenAttach);

    // Workspaces collector emits both workspaces with pane counts and active shortcut tag.
    let ws_jumps = collect_workspace_palette_jumps(&wm, Some(out));
    assert_eq!(ws_jumps.len(), 2);
    assert_eq!(
        ws_jumps[0].command.command,
        HostKeyCommand::Wm(WmAction::SwitchWorkspace(ws1))
    );
    assert_eq!(ws_jumps[0].command.shortcut, "active");
    assert_eq!(ws_jumps[1].command.label, "Workspace: tools (1 pane)");
    assert_eq!(ws_jumps[1].command.shortcut, "ws");
}

#[test]
fn omnibar_executing_live_jump_focuses_pane_across_workspace_and_promotes_zstack_chat() {
    use crate::providers::terminal::TerminalProvider;
    use glyph_port::{Modifiers, SurfaceInput};

    let key = |k: &str, txt: Option<&str>| SurfaceInput::Key {
        key: k.to_owned(),
        code: None,
        text: txt.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };

    let dir = private_dir("omnibar-live-jump-e2e");
    let mut app = test_app(&dir.0);
    app.fleet = FleetBridge::disabled();
    let out = app.wm.outputs.keys().next().copied().expect("output");
    let ws1 = app.wm.active_workspace().expect("ws1");

    let local_ns = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "default".into(),
    };
    app.terms.local = local_ns.clone();
    // Open a terminal on ws1 and attach an AgentChat behind it in the Z-stack.
    let term_surf = app.alloc_surface_id();
    let term = TerminalProvider::waiting(
        term_surf,
        local_ns,
        "t1".into(),
        Some("build-shell".into()),
        "attaching",
        (9.0, 18.0),
    );
    app.providers
        .insert(term_surf, HostProvider::Terminal(Box::new(term)));
    let w_term = app
        .wm
        .open_window(WindowSpec::new(term_surf, "build-shell", "glyph.terminal"))
        .unwrap();

    let chat_surf = app.alloc_surface_id();
    app.providers.insert(
        chat_surf,
        HostProvider::AgentChat(Box::new(crate::providers::AgentChatProvider::new(
            chat_surf,
            crate::providers::agent_chat::AgentChatBinding {
                agent_name: "helper".into(),
                host: None,
                harness: "agy".into(),
                session_id: "s-chat".into(),
            },
            None,
            None,
            std::sync::Arc::new(|| {}),
        ))),
    );
    let w_chat = app
        .wm
        .open_window_in_z_stack(
            w_term,
            WindowSpec::new(chat_surf, "Chat: helper", "glyph.agent_chat"),
            false,
        )
        .unwrap();

    // Move to workspace 2 and open a floating pane there.
    app.wm.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "notes".into(),
    });
    let ws2 = app.wm.active_workspace().unwrap();
    let note_surf = app.alloc_surface_id();
    let w_note = app
        .wm
        .open_window(WindowSpec::new(note_surf, "quicknotes", "test.app"))
        .unwrap();
    app.wm.dispatch(WmAction::ToggleFloating);
    // Pin the floating pane so it stays on ws2 instead of following as a Visitor to ws1.
    app.wm.dispatch(WmAction::ToggleFloatPin(w_note));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w_note));
    assert_eq!(app.wm.active_workspace(), Some(ws2));

    // Open omnibar on ws2, type "helper", press Enter -> switches to ws1 AND promotes Z-stack chat!
    app.open_palette_with_prefix(out, None);
    for ch in "helper".chars() {
        let s = ch.to_string();
        let outcome = app.palette.handle_key(&key(&s, Some(&s)));
        app.apply_palette_outcome(None, out, outcome);
    }
    let outcome = app.palette.handle_key(&key("Enter", None));
    app.apply_palette_outcome(None, out, outcome);

    assert!(!app.palette.is_open());
    assert_eq!(app.wm.active_workspace(), Some(ws1));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w_chat));
    assert_eq!(
        app.wm.z_stack_siblings(w_chat).first().copied(),
        Some(w_chat),
        "jumping to a Z-stack back-layer pane must promote it to the front"
    );

    // Open omnibar again, type "quicknotes", press Enter -> jumps back to ws2 floating pane!
    app.open_palette_with_prefix(out, None);
    for ch in "quicknotes".chars() {
        let s = ch.to_string();
        let outcome = app.palette.handle_key(&key(&s, Some(&s)));
        app.apply_palette_outcome(None, out, outcome);
    }
    let outcome = app.palette.handle_key(&key("Enter", None));
    app.apply_palette_outcome(None, out, outcome);

    assert_eq!(app.wm.active_workspace(), Some(ws2));
    assert_eq!(app.wm.seat.keyboard_focus, Some(w_note));
}

#[test]
fn omnibar_disambiguates_hidden_terminals_dedupes_agents_sanitizes_titles_and_tags_multi_output() {
    use crate::fleet_bridge::{AgentStatus, FleetAgent};
    use crate::palette::{CommandPalette, PaletteOutcome};
    use crate::providers::terminal::TerminalProvider;
    use glyph_port::{Modifiers, SurfaceInput};

    let local_agent = FleetAgent {
        name: "lead".to_owned(),
        host: "workstation".to_owned(),
        status: AgentStatus::Processing,
        session: "agent-lead".to_owned(),
        ..FleetAgent::default()
    };

    // 1. Two hidden detached shells with identical title+cwd get disambiguated labels, so Recent
    //    re-runs the exact second terminal (`default/t2`), never `default/t1` (D2).
    // 2. A remote hidden terminal whose id matches a local agent stays a remote Terminal (never
    //    shadows the local agent), and two local hidden terminals matching the same agent dedupe
    //    so only one claims `Agent: lead [RUN] (hidden)`.
    let mut snap = Snapshot::default();
    snap.namespaces.insert(
        Target::namespace("default"),
        NsState::Live(vec![
            test_term_info("t1", "zsh", "/home/user"),
            test_term_info("t2", "zsh", "/home/user"),
            test_term_info("same-id", "dup", "/home/user"),
            test_term_info("agent-lead", "lead", "/home/user"),
        ]),
    );
    snap.namespaces.insert(
        Target::namespace("agents"),
        NsState::Live(vec![
            test_term_info("same-id", "dup", "/home/user"),
            test_term_info("agent-lead", "lead", "/home/user"),
        ]),
    );
    snap.namespaces.insert(
        Target::bus_stream("/run/bus/stream.sock", "m2", "agents"),
        NsState::Live(vec![test_term_info("agent-lead", "lead", "/home/user")]),
    );

    let hidden = collect_hidden_terminal_palette_jumps(
        &snap,
        |_target, _id| false,
        std::slice::from_ref(&local_agent),
        Some("/home/user"),
    );

    // Exactly ONE local hidden entry may claim the `Agent: lead [RUN] (hidden)` badge.
    let agent_hidden: Vec<_> = hidden
        .iter()
        .filter(|e| e.command.label.starts_with("Agent:"))
        .collect();
    assert_eq!(
        agent_hidden.len(),
        1,
        "local agent must be deduped across hidden namespaces and never claimed by remote: {hidden:?}"
    );
    assert_ne!(
        agent_hidden[0].command.command,
        HostKeyCommand::AttachHiddenTerminal("agents@m2/agent-lead".to_owned()),
        "remote hidden terminal must never shadow a local agent"
    );
    assert!(
        hidden.iter().any(|e| {
            e.command.command
                == HostKeyCommand::AttachHiddenTerminal("agents@m2/agent-lead".to_owned())
                && e.command
                    .label
                    .starts_with("Terminal: lead (agents@m2, hidden)")
        }),
        "remote hidden terminal should be listed as a remote terminal: {hidden:?}"
    );

    // Both detached `zsh` rows have distinct disambiguated labels, and Recent executes `t2`.
    let t1_row = hidden
        .iter()
        .find(|e| {
            e.command.command == HostKeyCommand::AttachHiddenTerminal("default/t1".to_owned())
        })
        .expect("t1 hidden row");
    let t2_row = hidden
        .iter()
        .find(|e| {
            e.command.command == HostKeyCommand::AttachHiddenTerminal("default/t2".to_owned())
        })
        .expect("t2 hidden row");
    assert_ne!(t1_row.command.label, t2_row.command.label);
    assert!(
        t1_row.command.label.contains("#t1"),
        "{}",
        t1_row.command.label
    );
    assert!(
        t2_row.command.label.contains("#t2"),
        "{}",
        t2_row.command.label
    );

    // Cross-namespace hidden terminals sharing the same title+cwd AND same id fall back to the
    // full `<group>/<id>` unique disambiguator so their labels never collide either.
    let dup_def = hidden
        .iter()
        .find(|e| {
            e.command.command == HostKeyCommand::AttachHiddenTerminal("default/same-id".to_owned())
        })
        .expect("default/same-id hidden row");
    let dup_ag = hidden
        .iter()
        .find(|e| {
            e.command.command == HostKeyCommand::AttachHiddenTerminal("agents/same-id".to_owned())
        })
        .expect("agents/same-id hidden row");
    assert_ne!(dup_def.command.label, dup_ag.command.label);
    assert!(
        dup_def.command.label.contains("#default/same-id"),
        "{}",
        dup_def.command.label
    );
    assert!(
        dup_ag.command.label.contains("#agents/same-id"),
        "{}",
        dup_ag.command.label
    );

    let mut p = CommandPalette::new(crate::StageModKey::Super);
    p.set_dynamic_entries(hidden);
    p.open();
    let key = |k: &str, txt: Option<&str>| SurfaceInput::Key {
        key: k.to_owned(),
        code: None,
        text: txt.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };
    for ch in "t2".chars() {
        let s = ch.to_string();
        let _ = p.handle_key(&key(&s, Some(&s)));
    }
    assert_eq!(
        p.handle_key(&key("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::AttachHiddenTerminal(
            "default/t2".to_owned()
        ))
    );
    // Reopen and execute the Recent entry at row 0 -> must still target `default/t2`!
    p.open();
    assert_eq!(
        p.handle_key(&key("Enter", None)),
        PaletteOutcome::Execute(HostKeyCommand::AttachHiddenTerminal(
            "default/t2".to_owned()
        ))
    );

    // 3. Open collector: dedupes duplicate local agent terminals (`seen_local_agents`), labels
    //    other-output panes with `<output>/<ws>`, and sanitizes control/bidi chars in titles.
    let mut wm = WmState::new();
    let (out1, _ws1) = wm.add_output("DP-1", (1600.0, 1000.0), 1.0);
    let (out2, ws2) = wm.add_output("DP-2", (1600.0, 1000.0), 1.0);
    let mut providers: HashMap<SurfaceId, HostProvider> = HashMap::new();
    let s1 = SurfaceId(1);
    let s2 = SurfaceId(2);
    let s3 = SurfaceId(3);
    providers.insert(
        s1,
        HostProvider::Terminal(Box::new(TerminalProvider::waiting(
            s1,
            Target::namespace("agents"),
            "agent-lead".into(),
            Some("lead".into()),
            "attaching",
            (9.0, 18.0),
        ))),
    );
    providers.insert(
        s2,
        HostProvider::Terminal(Box::new(TerminalProvider::waiting(
            s2,
            Target::namespace("default"),
            "agent-lead".into(),
            Some("lead".into()),
            "attaching",
            (9.0, 18.0),
        ))),
    );
    providers.insert(
        s3,
        HostProvider::Terminal(Box::new(TerminalProvider::waiting(
            s3,
            Target::namespace("default"),
            "dirty-title".into(),
            Some("a\nb\u{202e}evil\u{7}".into()),
            "attaching",
            (9.0, 18.0),
        ))),
    );
    let _w1 = wm
        .open_window(WindowSpec::new(s1, "lead", "glyph.terminal"))
        .unwrap();
    let _w2 = wm
        .open_window(WindowSpec::new(s2, "lead", "glyph.terminal"))
        .unwrap();
    let mut dirty_spec = WindowSpec::new(s3, "a\nb\u{202e}evil\u{7}", "glyph.terminal");
    dirty_spec.workspace = Some(ws2);
    let w3 = wm.open_window(dirty_spec).unwrap();
    let _ = out2;

    let open = collect_open_pane_palette_jumps(
        &wm,
        &providers,
        std::slice::from_ref(&local_agent),
        Some(out1),
        None,
    );
    assert_eq!(
        open.iter()
            .filter(|e| e.command.label.starts_with("Agent:"))
            .count(),
        1,
        "only one open local terminal may claim Agent: lead: {open:?}"
    );
    let w3_entry = open
        .iter()
        .find(|e| e.command.command == HostKeyCommand::Wm(WmAction::FocusWindow(w3)))
        .expect("w3 on DP-2");
    assert!(
        w3_entry.command.label.contains("DP-2/1"),
        "other-output pane should name its output and workspace: {}",
        w3_entry.command.label
    );
    assert!(
        !w3_entry.command.label.contains('\n')
            && !w3_entry.command.label.contains('\u{202e}')
            && !w3_entry.command.label.contains('\u{7}'),
        "control and bidi characters must be stripped from palette labels: {:?}",
        w3_entry.command.label
    );
}

#[test]
fn omnibar_app_wiring_hydrates_workspaces_filters_open_hidden_attaches_and_live_refreshes() {
    use crate::providers::terminal::TerminalProvider;
    use glyph_port::{Modifiers, SurfaceInput};

    let key = |k: &str, txt: Option<&str>| SurfaceInput::Key {
        key: k.to_owned(),
        code: None,
        text: txt.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };

    let dir = private_dir("omnibar-app-wiring");
    let mut app = test_app(&dir.0);
    app.fleet = FleetBridge::disabled();
    let out = app.wm.outputs.keys().next().copied().expect("output");
    let local_ns = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "default".into(),
    };
    app.terms.local = local_ns.clone();

    // Open terminal `t-open` (mock-attached so `sync_terminals_with_attached` does not dial a
    // daemon) and keep `t-hidden` detached in the directory snapshot.
    let open_surf = app.alloc_surface_id();
    let open_term = TerminalProvider::mock_for_stage_test(
        open_surf,
        local_ns.clone(),
        "t-open".into(),
        term_session::Role::Own,
        80,
        24,
        (9.0, 18.0),
    );
    let (w_open, _) = app
        .register_provider_window(HostProvider::Terminal(Box::new(open_term)), None)
        .expect("open t-open");
    if let Some(win) = app.wm.windows.get_mut(&w_open) {
        win.title = "open-shell".to_owned();
    }
    // Keep `sync_terminals_with_attached` from attempting a real daemon attach for the mock open
    // terminal during headless `tick_frame` calls.
    app.terms.pending_agent_spawns.insert(open_surf);

    let open_info = test_term_info("t-open", "open-shell", "/tmp");
    let mut hidden_info = test_term_info("t-hidden", "detached-build", "/tmp");
    hidden_info.label = "detached-build".into();
    app.terms.set_snapshot_for_test(Snapshot {
        version: app.terms.dir.snapshot_version(),
        namespaces: [(
            local_ns.clone(),
            NsState::Live(vec![open_info, hidden_info]),
        )]
        .into_iter()
        .collect(),
    });

    // Add a second named workspace so `#workspaces` wiring is pinned.
    app.wm.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "deploy".into(),
    });
    let ws1 = app.wm.outputs[&out].workspaces[0];
    app.wm.dispatch(WmAction::SwitchWorkspace(ws1));

    // Open the omnibar and verify:
    // (a) workspace collector is wired into `hydrate_palette_dynamic`,
    // (b) `t-open` is excluded from hidden terminals (`is_open` closure wired),
    // (c) `t-hidden` IS surfaced as an attach entry.
    app.open_palette_with_prefix(out, None);
    let model = app.palette.model();
    let all_labels: Vec<&str> = model
        .entries
        .iter()
        .filter_map(|e| match e {
            glyph_ui::PaletteEntry::Item { label, .. } => Some(label.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        all_labels
            .iter()
            .any(|l| l.starts_with("Workspace: deploy")),
        "hydrate_palette_dynamic must include workspaces: {all_labels:?}"
    );
    assert!(
        !all_labels
            .iter()
            .any(|l| l.contains("open-shell") && l.contains("(hidden)")),
        "already-open terminal must not also appear as hidden: {all_labels:?}"
    );
    assert!(
        all_labels
            .iter()
            .any(|l| l.contains("detached-build") && l.contains("(hidden)")),
        "detached terminal must appear as hidden attach entry: {all_labels:?}"
    );

    // While palette is STILL OPEN:
    // 1. Register a new background pane (`AgentChat`, non-terminal -> exercises `palette_live_dirty`)
    //    and verify `tick_frame` live-refreshes it without reopening.
    let bg_surf = app.alloc_surface_id();
    let bg_chat = crate::providers::AgentChatProvider::new(
        bg_surf,
        crate::providers::agent_chat::AgentChatBinding {
            agent_name: "late-arrival".into(),
            host: None,
            harness: "agy".into(),
            session_id: "sess-late".into(),
        },
        None,
        None,
        std::sync::Arc::new(|| {}),
    );
    let _ = app.register_provider_window(HostProvider::AgentChat(Box::new(bg_chat)), None);
    let _ = app.tick_frame(Instant::now());
    let refreshed_labels: Vec<String> = app
        .palette
        .model()
        .entries
        .into_iter()
        .filter_map(|e| match e {
            glyph_ui::PaletteEntry::Item { label, .. } => Some(label),
            _ => None,
        })
        .collect();
    assert!(
        refreshed_labels.iter().any(|l| l.contains("late-arrival")),
        "open palette must live-refresh on tick when a background window opens: {refreshed_labels:?}"
    );

    // 2. Now with `palette_live_dirty == false`, push a live title `UpdateMeta` change on
    //    `open_surf` and verify a second `tick_frame` refreshes the open palette's title too.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&open_surf) {
        t.push_meta_update_for_test(Some("open-shell-renamed".into()), None);
    }
    let _ = app.tick_frame(Instant::now());
    let retitled_labels: Vec<String> = app
        .palette
        .model()
        .entries
        .into_iter()
        .filter_map(|e| match e {
            glyph_ui::PaletteEntry::Item { label, .. } => Some(label),
            _ => None,
        })
        .collect();
    assert!(
        retitled_labels
            .iter()
            .any(|l| l.contains("open-shell-renamed")),
        "open palette must live-refresh on tick when a window title changes: {retitled_labels:?}"
    );
    assert!(
        retitled_labels.iter().any(|l| l.contains("detached-build")),
        "detached-build must still be present after live refresh: {retitled_labels:?}"
    );

    // 3. Unregistering a background surface while the palette is open marks `palette_live_dirty`
    //    and removes its row on the next `tick_frame`.
    app.unregister_provider_surface(bg_surf);
    let _ = app.tick_frame(Instant::now());
    let after_close_labels: Vec<String> = app
        .palette
        .model()
        .entries
        .into_iter()
        .filter_map(|e| match e {
            glyph_ui::PaletteEntry::Item { label, .. } => Some(label),
            _ => None,
        })
        .collect();
    assert!(
        !after_close_labels
            .iter()
            .any(|l| l.contains("late-arrival")),
        "open palette must drop closed background window on tick: {after_close_labels:?}"
    );

    // Type "detached-build" and press Enter -> exercises the `AttachHiddenTerminal` dispatch arm
    // end-to-end and mounts a new Stage window for `t-hidden`!
    let prev_win_count = app.wm.windows.len();
    for ch in "detached-build".chars() {
        let s = ch.to_string();
        let outcome = app.palette.handle_key(&key(&s, Some(&s)));
        app.apply_palette_outcome(None, out, outcome);
    }
    let outcome = app.palette.handle_key(&key("Enter", None));
    assert_eq!(
        outcome,
        crate::palette::PaletteOutcome::Execute(HostKeyCommand::AttachHiddenTerminal(
            "default/t-hidden".to_owned()
        )),
        "palette query={:?} entries={:?}",
        app.palette.query_text(),
        app.palette.model().entries
    );
    app.apply_palette_outcome(None, out, outcome);
    assert!(!app.palette.is_open());
    assert_eq!(
        app.wm.windows.len(),
        prev_win_count + 1,
        "executing AttachHiddenTerminal from omnibar must mount the hidden terminal window"
    );
    assert!(
        app.terminal_surface(&local_ns, "t-hidden").is_some(),
        "t-hidden must now be mounted as an active terminal surface"
    );
}

#[test]
fn omnibar_long_agent_fuzzy_and_zstack_front_and_active_tab_preference_end_to_end() {
    use crate::fleet_bridge::{AgentStatus, FleetAgent};
    use crate::providers::terminal::TerminalProvider;
    use glyph_port::{Modifiers, SurfaceInput};

    let key = |k: &str, txt: Option<&str>| SurfaceInput::Key {
        key: k.to_owned(),
        code: None,
        text: txt.map(str::to_owned),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };
    let type_and_enter = |app: &mut StageApp, out: OutputId, query: &str| {
        app.open_palette_with_prefix(out, None);
        for ch in query.chars() {
            let s = ch.to_string();
            let outcome = app.palette.handle_key(&key(&s, Some(&s)));
            app.apply_palette_outcome(None, out, outcome);
        }
        let outcome = app.palette.handle_key(&key("Enter", None));
        app.apply_palette_outcome(None, out, outcome);
    };

    let dir = private_dir("omnibar-stack-and-long-name");
    let mut app = test_app(&dir.0);
    let out = app.wm.outputs.keys().next().copied().expect("output");
    let ws1 = app.wm.active_workspace().expect("ws1");
    let local_ns = Target::NamespaceIn {
        dir: dir.0.clone(),
        ns: "agents".into(),
    };
    app.terms.local = local_ns.clone();

    let long_name = "windowing-shenanigans-plan-long";
    assert!(long_name.len() > 24, "must exceed titlebar 24-char cap");

    // Also verify the hidden-terminal collector preserves full >24-char agent names (no 24-char
    // titlebar truncation).
    let long_agent = FleetAgent {
        name: long_name.to_owned(),
        host: "workstation".to_owned(),
        status: AgentStatus::Processing,
        session: format!("agent-{long_name}"),
        ..FleetAgent::default()
    };
    let mut hidden_snap = Snapshot::default();
    hidden_snap.namespaces.insert(
        local_ns.clone(),
        NsState::Live(vec![test_term_info(
            &format!("agent-{long_name}"),
            long_name,
            "/home/user",
        )]),
    );
    let hidden_long = collect_hidden_terminal_palette_jumps(
        &hidden_snap,
        |_, _| false,
        std::slice::from_ref(&long_agent),
        Some("/home/user"),
    );
    assert_eq!(
        hidden_long[0].command.label,
        format!("Agent: {long_name} [RUN] (hidden)"),
        "hidden agent jump label must not be truncated at 24 chars"
    );
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".to_owned()),
        vec![FleetHostInfo {
            name: "workstation".to_owned(),
            is_local: true,
            up: true,
            termd_namespaces: vec!["agents".into()],
        }],
        vec![
            FleetAgent {
                name: long_name.to_owned(),
                host: "workstation".to_owned(),
                status: AgentStatus::Processing,
                session: format!("agent-{long_name}"),
                ..FleetAgent::default()
            },
            FleetAgent {
                name: "worker-agy1".to_owned(),
                host: "workstation".to_owned(),
                status: AgentStatus::Idle,
                session: "agent-worker-agy1".to_owned(),
                ..FleetAgent::default()
            },
            FleetAgent {
                name: "worker-agy2".to_owned(),
                host: "workstation".to_owned(),
                status: AgentStatus::Processing,
                session: "agent-worker-agy2".to_owned(),
                ..FleetAgent::default()
            },
        ],
    );

    // 1. Long-named local agent terminal on ws1 with an AgentChat tucked behind it in a Z-stack.
    let agent_surf = app.alloc_surface_id();
    let agent_term = TerminalProvider::waiting(
        agent_surf,
        local_ns.clone(),
        format!("agent-{long_name}"),
        Some(long_name.to_owned()),
        "attaching",
        (9.0, 18.0),
    );
    app.providers
        .insert(agent_surf, HostProvider::Terminal(Box::new(agent_term)));
    let w_agent = app
        .wm
        .open_window(WindowSpec::new(agent_surf, long_name, "glyph.terminal"))
        .unwrap();

    let chat_surf = app.alloc_surface_id();
    app.providers.insert(
        chat_surf,
        HostProvider::AgentChat(Box::new(crate::providers::AgentChatProvider::new(
            chat_surf,
            crate::providers::agent_chat::AgentChatBinding {
                agent_name: long_name.to_owned(),
                host: None,
                harness: "agy".into(),
                session_id: "sess-shen".into(),
            },
            None,
            None,
            std::sync::Arc::new(|| {}),
        ))),
    );
    let w_chat = app
        .wm
        .open_window_in_z_stack(
            w_agent,
            WindowSpec::new(chat_surf, format!("Chat: {long_name}"), "glyph.agent_chat"),
            false,
        )
        .unwrap();

    // 2. Tabbed column `[worker-agy1 (inactive), worker-agy2 (active)]` on ws1.
    let t1_surf = app.alloc_surface_id();
    app.providers.insert(
        t1_surf,
        HostProvider::Terminal(Box::new(TerminalProvider::waiting(
            t1_surf,
            local_ns.clone(),
            "agent-worker-agy1".into(),
            Some("worker-agy1".into()),
            "attaching",
            (9.0, 18.0),
        ))),
    );
    let w_t1 = app
        .wm
        .open_window(WindowSpec::new(t1_surf, "worker-agy1", "glyph.terminal"))
        .unwrap();
    let t2_surf = app.alloc_surface_id();
    app.providers.insert(
        t2_surf,
        HostProvider::Terminal(Box::new(TerminalProvider::waiting(
            t2_surf,
            local_ns.clone(),
            "agent-worker-agy2".into(),
            Some("worker-agy2".into()),
            "attaching",
            (9.0, 18.0),
        ))),
    );
    let w_t2 = app
        .wm
        .open_window(WindowSpec::new(t2_surf, "worker-agy2", "glyph.terminal"))
        .unwrap();
    app.wm
        .dispatch(WmAction::ConsumeOrExpel(glyph_wm::Side::Left));
    app.wm.dispatch(WmAction::ToggleTabbed);
    app.wm.dispatch(WmAction::FocusWindow(w_t2));
    assert!(app.wm.is_inactive_tab(w_t1));
    assert!(!app.wm.is_inactive_tab(w_t2));

    // Switch to ws2 so every jump also crosses workspaces.
    app.wm.dispatch(WmAction::CreateWorkspace {
        output: out,
        name: "other".into(),
    });
    let ws2 = app.wm.active_workspace().unwrap();
    assert_ne!(ws1, ws2);

    // Verify full untruncated label appears in omnibar and `"shenplan"` jumps to front Agent (no flip).
    type_and_enter(&mut app, out, "shenplan");
    assert_eq!(app.wm.active_workspace(), Some(ws1));
    assert_eq!(
        app.wm.seat.keyboard_focus,
        Some(w_agent),
        "fuzzy 'shenplan' must match untruncated long agent name and keep front-of-stack Agent"
    );

    // Explicit `"chat shenplan"` flips to back-layer Chat.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    type_and_enter(&mut app, out, "chat shenplan");
    assert_eq!(app.wm.seat.keyboard_focus, Some(w_chat));
    assert_eq!(app.wm.z_stack_front_of(w_chat), Some(w_chat));

    // Now that Chat IS the front layer of that stack, `"shenplan"` keeps Chat in front (no flip back).
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    type_and_enter(&mut app, out, "shenplan");
    assert_eq!(
        app.wm.seat.keyboard_focus,
        Some(w_chat),
        "when Chat is already front-of-stack, 'shenplan' must keep Chat in front"
    );

    // From ws2, `"worker-agy"` jumps to the active tab (`w_t2`), while `"wka1"` switches to `w_t1`!
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    type_and_enter(&mut app, out, "worker-agy");
    assert_eq!(
        app.wm.seat.keyboard_focus,
        Some(w_t2),
        "shared prefix must jump to the active tab without flipping"
    );
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    app.open_palette_with_prefix(out, None);
    for ch in "wka1".chars() {
        let s = ch.to_string();
        let outcome = app.palette.handle_key(&key(&s, Some(&s)));
        app.apply_palette_outcome(None, out, outcome);
    }
    let wka1_items: Vec<_> = app.palette.model().entries.clone();
    let outcome = app.palette.handle_key(&key("Enter", None));
    app.apply_palette_outcome(None, out, outcome);
    assert_eq!(
        app.wm.seat.keyboard_focus,
        Some(w_t1),
        "specific fuzzy query 'wka1' must switch to inactive tab worker-agy1; entries={wka1_items:?}"
    );
}
