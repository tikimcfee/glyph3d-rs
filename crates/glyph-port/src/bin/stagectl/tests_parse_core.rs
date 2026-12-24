//! Core CLI parsing, global option resolution, usage-error exit-code, and registry-verb tests.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use glyph_port::{
    default_control_socket, ControlCommand, DebugOverlayPatch, ShaderSource, StageShaderKind,
    STAGECTL_VERBS,
};
use glyph_wm::OutputId;

use crate::args::parse_cli;
use crate::exec::run_cli;
use crate::types::{usage_text, CliOutcome, ParsedAction, PayloadKind, EXIT_OK, EXIT_USAGE};

pub(crate) fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|&x| x.to_owned()).collect()
}

pub(crate) fn parse_ok(items: &[&str]) -> CliOutcome {
    parse_cli(s(items), Some(OsString::from("/tmp/stage.sock"))).expect("parse ok")
}

pub(crate) fn action_of(items: &[&str]) -> ParsedAction {
    match parse_ok(items) {
        CliOutcome::Run { action, .. } => action,
        CliOutcome::Help => panic!("unexpected help for {items:?}"),
    }
}

#[test]
fn help_flags_succeed_even_without_socket() {
    for argv in [
        s(&["--help"]),
        s(&["-h"]),
        s(&["help"]),
        s(&["inspect", "--help"]),
    ] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli(argv, None, &mut out, &mut err);
        assert_eq!(code, ExitCode::from(EXIT_OK));
        assert!(String::from_utf8(out).unwrap().contains("usage: stagectl"));
        assert!(err.is_empty());
    }
}

#[test]
fn parses_every_subcommand_and_flag_combination() {
    // ping + --socket override + --json
    assert_eq!(
        parse_cli(
            s(&["--socket", "/tmp/custom.sock", "--json", "ping"]),
            Some(OsString::from("/tmp/ignored.sock")),
        )
        .unwrap(),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/custom.sock"),
            raw_json: true,
            action: ParsedAction::Command(ControlCommand::Ping),
        }
    );

    // inspect (--json after subcommand, --socket=...)
    assert_eq!(
        parse_cli(s(&["inspect", "--json", "--socket=/tmp/eq.sock"]), None).unwrap(),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/eq.sock"),
            raw_json: true,
            action: ParsedAction::Command(ControlCommand::Inspect),
        }
    );

    // frames [--reset] [--raw]
    assert_eq!(
        parse_ok(&["frames"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SampleFrames {
                reset: false,
                include_raw: false,
            }),
        }
    );
    assert_eq!(
        parse_ok(&["frames", "--reset", "--raw"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SampleFrames {
                reset: true,
                include_raw: true,
            }),
        }
    );

    // tree
    assert_eq!(
        parse_ok(&["tree"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::SurfaceTree),
        }
    );

    // scene [--output ID]
    assert_eq!(
        parse_ok(&["scene"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::DumpScene { output_id: None }),
        }
    );
    assert_eq!(
        parse_ok(&["scene", "--output", "3"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::DumpScene {
                output_id: Some(OutputId(3)),
            }),
        }
    );

    // shot <PATH> [--output ID], including `--` escaping leading-dash paths
    assert_eq!(
        parse_ok(&["shot", "/tmp/out.png", "--output=2"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::CaptureOutput {
                output_id: Some(OutputId(2)),
                path: "/tmp/out.png".to_owned(),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["shot", "--output", "1", "--", "-out.png"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::CaptureOutput {
                output_id: Some(OutputId(1)),
                path: "-out.png".to_owned(),
            }),
        }
    );

    // config get & config patch <JSON> [--persist]
    assert_eq!(
        parse_ok(&["config", "get"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::GetConfig),
        }
    );
    assert_eq!(
        parse_ok(&["config", "patch", r#"{"wm":{"gap":16}}"#, "--persist"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::PatchConfig {
                patch: serde_json::json!({ "wm": { "gap": 16 } }),
                persist: true,
            }),
        }
    );

    // shader reload & reset
    assert_eq!(
        parse_ok(&["shader", "reload", "shapes", "/tmp/shapes.wgsl"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::ReloadShaderFile {
                shader: StageShaderKind::Shapes,
                file: "/tmp/shapes.wgsl".to_owned(),
                inline: false,
            },
        }
    );
    assert_eq!(
        parse_ok(&["shader", "reload", "quad", "/tmp/q.wgsl", "--inline"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::ReloadShaderFile {
                shader: StageShaderKind::Quad,
                file: "/tmp/q.wgsl".to_owned(),
                inline: true,
            },
        }
    );
    assert_eq!(
        parse_ok(&["shader", "reset", "cells"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::ReloadShader {
                shader: StageShaderKind::Cells,
                source: ShaderSource::ResetBuiltin,
            }),
        }
    );

    // debug flags & --off
    assert_eq!(
        parse_ok(&[
            "debug",
            "--perf-hud",
            "on",
            "--wireframe=on",
            "--clip-boxes",
            "on",
            "--hit-boxes",
            "off",
            "--overdraw=true",
            "--gpu-timestamps",
            "1",
        ]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::PatchDebugOverlay {
                patch: DebugOverlayPatch {
                    reset: false,
                    perf_hud: Some(true),
                    wireframe_bounds: Some(true),
                    clip_boxes: Some(true),
                    hit_boxes: Some(false),
                    overdraw: Some(true),
                    gpu_timestamps: Some(true),
                },
            }),
        }
    );
    assert_eq!(
        parse_ok(&["debug", "--off"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::PatchDebugOverlay {
                patch: DebugOverlayPatch {
                    reset: true,
                    ..DebugOverlayPatch::default()
                },
            }),
        }
    );

    // apps [--refresh], kill <PID>, adapter <NAME>, watch
    assert_eq!(
        parse_ok(&["apps"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::ListApps),
        }
    );
    assert_eq!(
        parse_ok(&["apps", "--refresh"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::RefreshAppCache),
        }
    );
    assert_eq!(
        parse_ok(&["kill", "4242"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::KillApp { pid: 4242 }),
        }
    );
    assert_eq!(
        parse_ok(&["adapter", "custom-metrics"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::QueryAdapter {
                name: "custom-metrics".to_owned(),
            }),
        }
    );
    assert_eq!(
        parse_ok(&["watch"]),
        CliOutcome::Run {
            socket: PathBuf::from("/tmp/stage.sock"),
            raw_json: false,
            action: ParsedAction::Watch,
        }
    );
}

#[test]
fn invalid_cli_arguments_return_usage_exit_code_2() {
    let cases: &[(&[&str], Option<&str>)] = &[
        (&[], Some("/tmp/s.sock")),
        (&["--socket"], None),
        (&["--group"], None),
        (
            &["--socket", "/tmp/a.sock", "--group", "work", "ping"],
            None,
        ),
        (&["unknown-cmd"], Some("/tmp/s.sock")),
        (&["ping", "extra"], Some("/tmp/s.sock")),
        (&["inspect", "--bogus"], Some("/tmp/s.sock")),
        (&["frames", "--nope"], Some("/tmp/s.sock")),
        (&["scene", "--output", "abc"], Some("/tmp/s.sock")),
        (&["shot"], Some("/tmp/s.sock")),
        (&["config"], Some("/tmp/s.sock")),
        (&["config", "bogus"], Some("/tmp/s.sock")),
        (&["config", "patch"], Some("/tmp/s.sock")),
        (&["config", "patch", "{not json"], Some("/tmp/s.sock")),
        (&["config", "patch", "42"], Some("/tmp/s.sock")),
        (&["shader"], Some("/tmp/s.sock")),
        (
            &["shader", "reload", "bogus", "/tmp/a.wgsl"],
            Some("/tmp/s.sock"),
        ),
        (&["shader", "reload", "shapes"], Some("/tmp/s.sock")),
        (&["shader", "reset", "bogus"], Some("/tmp/s.sock")),
        (&["debug"], Some("/tmp/s.sock")),
        (&["debug", "--perf-hud", "maybe"], Some("/tmp/s.sock")),
        (&["debug", "--unknown", "on"], Some("/tmp/s.sock")),
        (&["apps", "--bogus"], Some("/tmp/s.sock")),
        (&["kill"], Some("/tmp/s.sock")),
        (&["kill", "0"], Some("/tmp/s.sock")),
        (&["kill", "notapid"], Some("/tmp/s.sock")),
        (&["adapter"], Some("/tmp/s.sock")),
        (&["watch", "extra"], Some("/tmp/s.sock")),
        (&["plugin"], Some("/tmp/s.sock")),
        (&["plugin", "bogus"], Some("/tmp/s.sock")),
        (&["plugin", "status", "extra"], Some("/tmp/s.sock")),
        (&["plugin", "reset", "extra"], Some("/tmp/s.sock")),
        (&["plugin", "reload", "a.so", "b.so"], Some("/tmp/s.sock")),
        (&["plugin", "reload", "--force"], Some("/tmp/s.sock")),
        (&["plugin", "reload", ""], Some("/tmp/s.sock")),
        (&["template"], Some("/tmp/s.sock")),
        (&["template", "bogus"], Some("/tmp/s.sock")),
        (&["template", "set"], Some("/tmp/s.sock")),
        (&["template", "set", ""], Some("/tmp/s.sock")),
        (&["template", "set", "a", "b"], Some("/tmp/s.sock")),
        (&["template", "set", "--id", "x"], Some("/tmp/s.sock")),
        (&["template", "remove"], Some("/tmp/s.sock")),
        (&["template", "remove", "--all"], Some("/tmp/s.sock")),
        (&["template", "list", "extra"], Some("/tmp/s.sock")),
        (&["probe"], Some("/tmp/s.sock")),
        (&["probe", "set"], Some("/tmp/s.sock")),
        (
            &["probe", "set", "--id", "p", "--label", "l"],
            Some("/tmp/s.sock"),
        ),
        (
            &["probe", "set", "--expr", "1", "--label", "l"],
            Some("/tmp/s.sock"),
        ),
        (
            &["probe", "set", "--id", "p", "--expr", "1"],
            Some("/tmp/s.sock"),
        ),
        (&["probe", "set", "--id"], Some("/tmp/s.sock")),
        (&["probe", "set", "--id="], Some("/tmp/s.sock")),
        (
            &["probe", "set", "--id", "a", "--id", "b"],
            Some("/tmp/s.sock"),
        ),
        (
            &["probe", "set", "--severity", "fatal"],
            Some("/tmp/s.sock"),
        ),
        (&["probe", "set", "--bogus", "x"], Some("/tmp/s.sock")),
        (
            &["probe", "set", "p.json", "--id", "p"],
            Some("/tmp/s.sock"),
        ),
        (&["probe", "remove"], Some("/tmp/s.sock")),
        (&["probe", "list", "extra"], Some("/tmp/s.sock")),
    ];
    for (argv, env_sock) in cases {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli(s(argv), env_sock.map(OsString::from), &mut out, &mut err);
        assert_eq!(
            code,
            ExitCode::from(EXIT_USAGE),
            "expected exit 2 for argv={argv:?} sock={env_sock:?}, stderr={:?}",
            String::from_utf8_lossy(&err)
        );
        assert!(out.is_empty());
        assert!(!err.is_empty());
    }
}

#[test]
fn parses_plugin_template_and_probe_subcommands() {
    let command = |items: &[&str]| match action_of(items) {
        ParsedAction::Command(c) => c,
        other => panic!("expected a command for {items:?}, got {other:?}"),
    };
    assert_eq!(command(&["plugin", "status"]), ControlCommand::PluginStatus);
    assert_eq!(command(&["plugin", "reset"]), ControlCommand::ResetPlugin);
    assert_eq!(
        command(&["plugin", "reload"]),
        ControlCommand::ReloadPlugin { path: None }
    );
    assert_eq!(
        command(&["plugin", "reload", "--", "-odd.so"]),
        ControlCommand::ReloadPlugin {
            path: Some("-odd.so".to_owned())
        }
    );
    assert_eq!(
        command(&["template", "remove", "t1"]),
        ControlCommand::RemoveTemplate {
            id: "t1".to_owned()
        }
    );
    assert_eq!(
        command(&["template", "list"]),
        ControlCommand::ListTemplates
    );
    assert_eq!(
        command(&["probe", "remove", "p1"]),
        ControlCommand::RemoveProbe {
            id: "p1".to_owned()
        }
    );
    assert_eq!(command(&["probe", "list"]), ControlCommand::ListProbes);
    assert_eq!(
        command(&["settings", "open"]),
        ControlCommand::SetSettingsWindow {
            open: true,
            tab: None
        }
    );
    assert_eq!(
        command(&["settings", "open", "colors"]),
        ControlCommand::SetSettingsWindow {
            open: true,
            tab: Some("colors".to_owned())
        }
    );
    assert_eq!(
        command(&["settings", "close"]),
        ControlCommand::SetSettingsWindow {
            open: false,
            tab: None
        }
    );
    assert_eq!(
        command(&["dock-tab", "apps"]),
        ControlCommand::SetDockTab {
            tab: "apps".to_owned()
        }
    );
    assert_eq!(
        command(&["dock-tab", "WORKSPACE"]),
        ControlCommand::SetDockTab {
            tab: "workspace".to_owned()
        }
    );
    for (kind, file) in [("template", "-"), ("probe", "p.json")] {
        let kind_of = match kind {
            "template" => PayloadKind::Template,
            _ => PayloadKind::Probe,
        };
        assert_eq!(
            action_of(&[kind, "set", file]),
            ParsedAction::UpsertFile {
                kind: kind_of,
                file: file.to_owned()
            }
        );
    }

    // Flag form: optional keys are absent unless given; values may start with '-'.
    assert_eq!(
        command(&[
            "probe",
            "set",
            "--id",
            "p",
            "--expr",
            "-1 < fps",
            "--label=a=b"
        ]),
        ControlCommand::UpsertProbe {
            probe: serde_json::json!({"id": "p", "expr": "-1 < fps", "label": "a=b"})
        }
    );
    assert_eq!(
        command(&[
            "probe",
            "set",
            "--id=p",
            "--expr",
            "fps < 30",
            "--label",
            "slow",
            "--severity",
            "error",
            "--color",
            "$theme.accent",
        ]),
        ControlCommand::UpsertProbe {
            probe: serde_json::json!({
                "id": "p", "expr": "fps < 30", "label": "slow",
                "severity": "error", "color": "$theme.accent"
            })
        }
    );
}

#[test]
fn subcommand_flag_values_matching_global_flags_are_not_hijacked() {
    for val in ["-h", "--help", "--json", "--socket"] {
        let outcome = parse_cli(
            vec![
                "--socket".into(),
                "/tmp/s.sock".into(),
                "probe".into(),
                "set".into(),
                "--id".into(),
                "p1".into(),
                "--expr".into(),
                "fps < 30".into(),
                "--label".into(),
                val.into(),
            ],
            None,
        )
        .expect("probe set with flag-like label value should parse");
        match outcome {
            CliOutcome::Run {
                raw_json,
                action: ParsedAction::Command(ControlCommand::UpsertProbe { probe }),
                ..
            } => {
                assert!(!raw_json);
                assert_eq!(probe["label"], serde_json::json!(val));
            }
            other => panic!("unexpected outcome for {val}: {other:?}"),
        }
    }
}

#[test]
fn socket_resolution_precedence_and_group_flag() {
    // Without --socket or GLYPH_STAGE_SOCKET -> group `default`.
    let def = parse_cli(s(&["ping"]), None).expect("default socket");
    let expected_def = default_control_socket("default").expect("default socket path");
    assert_eq!(
        def,
        CliOutcome::Run {
            socket: expected_def,
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::Ping),
        }
    );

    // --group overrides GLYPH_STAGE_SOCKET.
    let grp = parse_cli(
        s(&["--group", "work", "ping"]),
        Some(OsString::from("/tmp/env.sock")),
    )
    .expect("--group socket");
    assert_eq!(
        grp,
        CliOutcome::Run {
            socket: default_control_socket("work").expect("work socket"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::Ping),
        }
    );

    // --group=work works anywhere except after `attach` (where --group names the terminal group).
    let attach_both = parse_cli(
        s(&[
            "--group=outer",
            "attach",
            "t1",
            "--group",
            "inner",
            "--host",
            "box",
        ]),
        None,
    )
    .expect("outer stage group + attach terminal group");
    assert_eq!(
        attach_both,
        CliOutcome::Run {
            socket: default_control_socket("outer").expect("outer socket"),
            raw_json: false,
            action: ParsedAction::Command(ControlCommand::AttachTerminal {
                group: Some("inner".to_owned()),
                host: Some("box".to_owned()),
                id: "t1".to_owned(),
            }),
        }
    );
}

#[test]
fn stagectl_verbs_table_matches_usage_and_has_no_duplicates() {
    let help = usage_text();
    let mut seen = std::collections::HashSet::new();
    for spec in STAGECTL_VERBS {
        assert!(seen.insert(spec.verb), "duplicate verb {}", spec.verb);
        assert!(
            help.contains(spec.syntax),
            "usage_text missing syntax for {}",
            spec.verb
        );
    }
}
