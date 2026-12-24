//! Driving subcommand (`wm`, `dispatch`, `spawn`, `rename`, `viewer`, `zoom`, `live`) parsing
//! tests.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use glyph_port::{ContentZoomOp, ContentZoomTarget, ControlCommand, SplitDir};
use glyph_wm::{CameraProjection, Direction, OutputId, Side, WindowId, WmAction, WorkspaceId};

use crate::args::parse_cli;
use crate::materialize::materialize_command;
use crate::stagectl_live;
use crate::tests_parse_core::{parse_ok, s};
use crate::types::{CliOutcome, ParsedAction};

#[test]
fn parses_all_new_driving_subcommands() {
    assert_eq!(
        parse_ok(&["ports"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::ListPorts),
        }
    );
    assert_eq!(
        parse_ok(&["snapshot"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::Snapshot),
        }
    );
    assert_eq!(
        parse_ok(&["save"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SaveState),
        }
    );
    assert_eq!(
        parse_ok(&["palette"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::TogglePalette { prefix: None }),
        }
    );
    assert_eq!(
        parse_ok(&["palette", "repo", "/tmp"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::TogglePalette {
                prefix: Some("repo /tmp".to_owned()),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["guide", "open", "Camera", "&", "Views"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SetGuideWindow {
                open: true,
                section: Some("Camera & Views".to_owned()),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["guide", "close"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SetGuideWindow {
                open: false,
                section: None,
            }),
        }
    );
    assert_eq!(
        parse_ok(&["viewer", "open", "docs/stage-guide.md", "--line", "42"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SetFileViewer {
                open: true,
                path: Some("docs/stage-guide.md".to_owned()),
                line: Some(42),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["viewer", "open", "--line=7", "src/main.rs"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SetFileViewer {
                open: true,
                path: Some("src/main.rs".to_owned()),
                line: Some(7),
            }),
        }
    );
    // `materialize_command` resolves relative paths against `stagectl`'s own CWD
    // (preserving `~/...` for host tilde expansion).
    let materialized = materialize_command(ParsedAction::Command(ControlCommand::SetFileViewer {
        open: true,
        path: Some("docs/stage-guide.md".to_owned()),
        line: Some(12),
    }))
    .expect("materialize relative viewer path");
    match materialized {
        ControlCommand::SetFileViewer {
            open: true,
            path: Some(p),
            line: Some(12),
        } => {
            assert!(
                Path::new(&p).is_absolute(),
                "expected absolute path, got {p}"
            );
            assert!(p.ends_with("docs/stage-guide.md"), "unexpected path {p}");
        }
        other => panic!("unexpected materialized command: {other:?}"),
    }
    let tilde_mat = materialize_command(ParsedAction::Command(ControlCommand::SetFileViewer {
        open: true,
        path: Some("~/notes.md".to_owned()),
        line: None,
    }))
    .expect("materialize tilde viewer path");
    assert_eq!(
        tilde_mat,
        ControlCommand::SetFileViewer {
            open: true,
            path: Some("~/notes.md".to_owned()),
            line: None,
        }
    );
    // `--line` is recognized as a subcommand value flag so `--json` right after it stays a global flag.
    assert_eq!(
        parse_cli(
            s(&["viewer", "open", "README.md", "--line", "9", "--json"]),
            Some(OsString::from("/tmp/stage.sock")),
        )
        .expect("viewer open --line 9 --json"),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: true,
            action: ParsedAction::Command(ControlCommand::SetFileViewer {
                open: true,
                path: Some("README.md".to_owned()),
                line: Some(9),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["viewer", "close"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SetFileViewer {
                open: false,
                path: None,
                line: None,
            }),
        }
    );
    assert_eq!(
        parse_ok(&["tour", "--step", "4"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Tour { start_step: 4 },
        }
    );

    // wm subcommands
    let wm_cases: &[(&[&str], ControlCommand)] = &[
        (
            &["wm", "focus", "right"],
            ControlCommand::Dispatch {
                action: WmAction::FocusDir(Direction::Right),
            },
        ),
        (
            &["wm", "focus", "first"],
            ControlCommand::Dispatch {
                action: WmAction::FocusFirst,
            },
        ),
        (
            &["wm", "focus", "last"],
            ControlCommand::Dispatch {
                action: WmAction::FocusLast,
            },
        ),
        (
            &["wm", "focus", "42"],
            ControlCommand::Dispatch {
                action: WmAction::FocusWindow(WindowId(42)),
            },
        ),
        (
            &["wm", "move", "left"],
            ControlCommand::Dispatch {
                action: WmAction::MoveDir(Direction::Left),
            },
        ),
        (
            &["wm", "close"],
            ControlCommand::Dispatch {
                action: WmAction::CloseFocused,
            },
        ),
        (
            &["wm", "close", "9"],
            ControlCommand::Dispatch {
                action: WmAction::CloseWindow(WindowId(9)),
            },
        ),
        (
            &["wm", "overview"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleOverview,
            },
        ),
        (
            &["wm", "fit-all"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleFitAllOverview,
            },
        ),
        (
            &["wm", "projection"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleProjection,
            },
        ),
        (
            &["wm", "projection", "perspective"],
            ControlCommand::Dispatch {
                action: WmAction::SetProjection(CameraProjection::Perspective),
            },
        ),
        (
            &["wm", "fullscreen"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleFullscreen,
            },
        ),
        (
            &["wm", "float"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleFloating,
            },
        ),
        (
            &["wm", "tabbed"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleTabbed,
            },
        ),
        (
            &["wm", "width", "prev"],
            ControlCommand::Dispatch {
                action: WmAction::CycleWidthPreset { forward: false },
            },
        ),
        (
            &["wm", "height"],
            ControlCommand::Dispatch {
                action: WmAction::CycleHeightPreset { forward: true },
            },
        ),
        (
            &["wm", "full-width"],
            ControlCommand::Dispatch {
                action: WmAction::ToggleFullWidth,
            },
        ),
        (
            &["wm", "pivot", "left"],
            ControlCommand::Dispatch {
                action: WmAction::PivotWindow { dir: Side::Left },
            },
        ),
        (
            &["wm", "pivot", "right"],
            ControlCommand::Dispatch {
                action: WmAction::PivotWindow { dir: Side::Right },
            },
        ),
        (
            &["wm", "resize", "120", "-48"],
            ControlCommand::Dispatch {
                action: WmAction::ResizeFocusedCoupled {
                    dx_px: 120.0,
                    dy_px: -48.0,
                },
            },
        ),
        (
            &["wm", "seam", "col", "0", "160"],
            ControlCommand::Dispatch {
                action: WmAction::ResizeColumnSeam {
                    left_col: 0,
                    delta_px: 160.0,
                },
            },
        ),
        (
            &["wm", "seam", "stack", "1", "0", "-64"],
            ControlCommand::Dispatch {
                action: WmAction::ResizeStackSeam {
                    col: 1,
                    top_idx: 0,
                    delta_px: -64.0,
                },
            },
        ),
        (
            &["wm", "equalize"],
            ControlCommand::Dispatch {
                action: WmAction::EqualizeSplits,
            },
        ),
        (
            &["wm", "consume", "left"],
            ControlCommand::Dispatch {
                action: WmAction::ConsumeOrExpel(Side::Left),
            },
        ),
        (
            &["wm", "expel", "right"],
            ControlCommand::Dispatch {
                action: WmAction::ConsumeOrExpel(Side::Right),
            },
        ),
        (
            &["wm", "ws", "2"],
            ControlCommand::Dispatch {
                action: WmAction::SwitchWorkspaceIndex(1),
            },
        ),
        (
            &["wm", "ws", "id", "7"],
            ControlCommand::Dispatch {
                action: WmAction::SwitchWorkspace(WorkspaceId(7)),
            },
        ),
        (
            &["wm", "ws", "new", "code", "--output", "2"],
            ControlCommand::Dispatch {
                action: WmAction::CreateWorkspace {
                    output: OutputId(2),
                    name: "code".to_owned(),
                },
            },
        ),
        (&["wm", "reset-camera"], ControlCommand::ResetCamera),
    ];
    for (argv, expected) in wm_cases {
        assert_eq!(
            parse_ok(argv),
            CliOutcome::Run {
                socket: PathBuf::from("/tmp/stage.sock"),
                raw_json: false,
                action: ParsedAction::Command(expected.clone()),
            },
            "failed for {argv:?}"
        );
    }

    // dispatch raw JSON
    assert_eq!(
        parse_ok(&["dispatch", r#"{"SetProjection":"Perspective"}"#]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::Dispatch {
                action: WmAction::SetProjection(CameraProjection::Perspective),
            }),
        }
    );

    // spawn term/repo/app/remote/stream
    assert_eq!(
        parse_ok(&[
            "spawn",
            "term",
            "--split",
            "v",
            "--cwd",
            "/tmp/work",
            "--title",
            "dev",
            "--",
            "zsh",
            "-l"
        ]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SpawnTerminal {
                title: Some("dev".to_owned()),
                command: Some(s(&["zsh", "-l"])),
                split: Some(SplitDir::Vertical),
                cwd: Some("/tmp/work".to_owned()),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["spawn", "repo", "/tmp/r", "--title=Repo"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SpawnRepoScene {
                path: "/tmp/r".to_owned(),
                title: Some("Repo".to_owned()),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["spawn", "app", "alacritty", "--help", "--json"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SpawnApp {
                argv: s(&["alacritty", "--help", "--json"]),
                title: None,
            }),
        }
    );
    assert_eq!(
        parse_ok(&["spawn", "remote", "devbox/work", "--", "htop"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SpawnRemoteTty {
                host: "devbox/work".to_owned(),
                command: Some(s(&["htop"])),
                title: None,
            }),
        }
    );
    assert_eq!(
        parse_ok(&["spawn", "stream", "127.0.0.1:9900"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::ConnectRemoteStream {
                addr: "127.0.0.1:9900".to_owned(),
                title: None,
            }),
        }
    );
}

#[test]
fn rename_parses_label_target_window_and_clear() {
    let cmd = |args: &[&str]| match parse_cli(s(args), Some(OsString::from("/tmp/s.sock"))) {
        Ok(CliOutcome::Run {
            action: ParsedAction::Command(c),
            ..
        }) => c,
        other => panic!("{args:?} -> {other:?}"),
    };
    assert_eq!(
        cmd(&["rename", "build worker"]),
        ControlCommand::RenameTerminal {
            label: "build worker".to_owned(),
            window: None,
            target: None,
        }
    );
    assert_eq!(
        cmd(&["rename", "x", "--window", "12"]),
        ControlCommand::RenameTerminal {
            label: "x".to_owned(),
            window: Some(WindowId(12)),
            target: None,
        }
    );
    // `--target` names the terminal, `--group` before the verb still names Stage's socket.
    assert_eq!(
        cmd(&[
            "--group",
            "work",
            "rename",
            "--target=dev/t3",
            "--",
            "--looks-like-a-flag"
        ]),
        ControlCommand::RenameTerminal {
            label: "--looks-like-a-flag".to_owned(),
            window: None,
            target: Some("dev/t3".to_owned()),
        }
    );
    assert_eq!(
        cmd(&["rename", "--clear", "--target", "dev/t3"]),
        ControlCommand::RenameTerminal {
            label: String::new(),
            window: None,
            target: Some("dev/t3".to_owned()),
        }
    );
}

#[test]
fn live_os_verbs_parse_through_top_level_cli_with_global_flags() {
    let enable = parse_cli(
        s(&["live", "enable", "arc_stage", "--hook", "arrange", "--json"]),
        Some(OsString::from("/tmp/s.sock")),
    )
    .expect("live enable with --hook and trailing --json");
    assert_eq!(
        enable,
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/s.sock"),
            raw_json: true,
            action: ParsedAction::Live(stagectl_live::LiveAction::Send(
                glyph_port::LiveCommand::Enable {
                    name: "arc_stage".to_owned(),
                    hook: Some("arrange".to_owned()),
                },
            )),
        }
    );

    let eval_file = parse_cli(
        s(&["live", "eval", "--file", "snippet.rs", "--json"]),
        Some(OsString::from("/tmp/s.sock")),
    )
    .expect("live eval --file with trailing --json");
    assert_eq!(
        eval_file,
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/s.sock"),
            raw_json: true,
            action: ParsedAction::Live(stagectl_live::LiveAction::Eval {
                input: stagectl_live::EvalInput::File("snippet.rs".to_owned()),
            }),
        }
    );

    let send_literal = parse_cli(
        s(&["live", "send", "os_procman", "ping", "--", "--help"]),
        Some(OsString::from("/tmp/s.sock")),
    )
    .expect("live send with -- escaped payload");
    assert_eq!(
        send_literal,
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/s.sock"),
            raw_json: false,
            action: ParsedAction::Live(stagectl_live::LiveAction::Send(
                glyph_port::LiveCommand::Send {
                    name: "os_procman".to_owned(),
                    topic: "ping".to_owned(),
                    payload: "--help".to_owned(),
                },
            )),
        }
    );
}

#[test]
fn invalid_new_subcommand_arguments_return_usage_error() {
    for bad in [
        &["wm"][..],
        &["wm", "bogus"],
        &["wm", "focus", "sideways"],
        &["wm", "ws", "0"],
        &["wm", "ws", "new"],
        &["dispatch"],
        &["dispatch", "{bad"],
        &["spawn"],
        &["spawn", "bogus"],
        &["spawn", "term", "--split", "diagonal"],
        &["spawn", "app"],
        &["spawn", "remote"],
        &["spawn", "stream"],
        &["attach"],
        &["rename"],
        &["rename", "--clear", "x"],
        &["rename", "x", "--window", "3", "--target", "g/t1"],
        &["rename", "x", "--window", "three"],
        &["rename", "x", "y"],
        &["rename", "--bogus"],
        &["guide"],
        &["guide", "bogus"],
        &["viewer"],
        &["viewer", "bogus"],
        &["viewer", "open"],
        &["viewer", "open", "README.md", "--line", "0"],
        &["viewer", "close", "extra"],
        &["tour", "--step", "0"],
        &["tour", "--step", "99"],
    ] {
        assert!(
            parse_cli(s(bad), Some(OsString::from("/tmp/s.sock"))).is_err(),
            "expected usage error for {bad:?}"
        );
    }
}

#[test]
fn zoom_subcommand_parses_all_ops_targets_and_rejects_conflicts() {
    let cmd = |args: &[&str]| match parse_cli(s(args), Some(OsString::from("/tmp/s.sock"))) {
        Ok(CliOutcome::Run {
            action: ParsedAction::Command(c),
            ..
        }) => c,
        other => panic!("{args:?} -> {other:?}"),
    };

    assert_eq!(
        cmd(&["zoom", "in"]),
        ControlCommand::ZoomContent {
            op: ContentZoomOp::In,
            target: ContentZoomTarget::Focused,
        }
    );
    assert_eq!(
        cmd(&["zoom", "out", "--window", "4"]),
        ControlCommand::ZoomContent {
            op: ContentZoomOp::Out,
            target: ContentZoomTarget::Window {
                window: WindowId(4),
            },
        }
    );
    assert_eq!(
        cmd(&["zoom", "set", "24", "--target=default/t1"]),
        ControlCommand::ZoomContent {
            op: ContentZoomOp::Set { px: 24.0 },
            target: ContentZoomTarget::Terminal {
                target: "default/t1".to_owned(),
            },
        }
    );
    assert_eq!(
        cmd(&["zoom", "--viewer", "get"]),
        ControlCommand::ZoomContent {
            op: ContentZoomOp::Get,
            target: ContentZoomTarget::Viewer,
        }
    );
    assert_eq!(
        cmd(&["zoom", "reset", "--guide"]),
        ControlCommand::ZoomContent {
            op: ContentZoomOp::Reset,
            target: ContentZoomTarget::Guide,
        }
    );
    // Global `--json` after `--window 7` stays parsed as a global flag.
    assert_eq!(
        parse_cli(
            s(&["zoom", "get", "--window", "7", "--json"]),
            Some(OsString::from("/tmp/s.sock")),
        )
        .expect("zoom get --window 7 --json"),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/s.sock"),
            raw_json: true,
            action: ParsedAction::Command(ControlCommand::ZoomContent {
                op: ContentZoomOp::Get,
                target: ContentZoomTarget::Window {
                    window: WindowId(7),
                },
            }),
        }
    );

    // Conflicting targets, missing/invalid px, and missing action are rejected.
    for bad in [
        &["zoom"][..],
        &["zoom", "set"],
        &["zoom", "set", "0"],
        &["zoom", "set", "-4"],
        &["zoom", "set", "nan"],
        &["zoom", "in", "--viewer", "--guide"],
        &["zoom", "in", "--window", "1", "--target", "default/t1"],
        &["zoom", "bogus"],
    ] {
        assert!(
            parse_cli(s(bad), Some(OsString::from("/tmp/s.sock"))).is_err(),
            "expected error for {bad:?}"
        );
    }
}
