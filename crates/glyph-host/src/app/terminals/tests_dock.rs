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
    let jumps = collect_local_agent_palette_jumps(&wm, &providers, &[local_agent]);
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
