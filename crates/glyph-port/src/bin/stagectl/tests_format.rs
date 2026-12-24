//! Command materialization, bounded JSON payload reading, and human response formatting tests.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use glyph_port::{ControlCommand, ControlResponse};

use crate::exec::run_cli;
use crate::format::{format_inspect_human, format_response_human};
use crate::materialize::{materialize_command, read_json_payload};
use crate::tests_parse_core::{action_of, s};
use crate::types::{PayloadKind, EXIT_ERR, MAX_JSON_PAYLOAD_BYTES};

#[test]
fn plugin_reload_path_is_made_absolute_for_the_host() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        materialize_command(action_of(&["plugin", "reload", "lib/ui.so"])).unwrap(),
        ControlCommand::ReloadPlugin {
            path: Some(cwd.join("lib/ui.so").to_str().unwrap().to_owned())
        }
    );
    assert_eq!(
        materialize_command(action_of(&["plugin", "reload", "/abs/ui.so"])).unwrap(),
        ControlCommand::ReloadPlugin {
            path: Some("/abs/ui.so".to_owned())
        }
    );
}

#[test]
fn json_payloads_come_from_stdin_and_are_bounded() {
    let kind = PayloadKind::Template;
    assert_eq!(
        read_json_payload(kind, "-", &br#"{"id":"t"}"#[..]).unwrap(),
        serde_json::json!({"id": "t"})
    );
    let err = read_json_payload(kind, "-", &b"{nope"[..]).unwrap_err();
    assert!(err.contains("invalid JSON in stdin template JSON"), "{err}");

    // Exactly at the limit is accepted; one byte over is refused before parsing.
    let max = usize::try_from(MAX_JSON_PAYLOAD_BYTES).unwrap();
    let at_limit = format!("\"{}\"", "a".repeat(max - 2));
    assert!(read_json_payload(kind, "-", at_limit.as_bytes()).is_ok());
    let over = format!("{at_limit} ");
    let err = read_json_payload(kind, "-", over.as_bytes()).unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
}

#[test]
fn bad_payload_files_fail_with_exit_1_before_connecting() {
    let dir = PathBuf::from(format!("/tmp/stagectl-payload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let bad = dir.join("bad.json");
    std::fs::write(&bad, "{nope").unwrap();
    let big = dir.join("big.json");
    std::fs::write(&big, vec![b' '; 961 * 1024]).unwrap();
    let missing = dir.join("missing.json");

    for noun in ["template", "probe"] {
        for (file, expected) in [
            (&missing, "failed opening"),
            (&bad, "invalid JSON"),
            (&big, "exceeds"),
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_cli(
                s(&[noun, "set", file.to_str().unwrap()]),
                Some(OsString::from(dir.join("unused.sock"))),
                &mut out,
                &mut err,
            );
            let msg = String::from_utf8(err).unwrap();
            assert_eq!(code, ExitCode::from(EXIT_ERR), "{noun} {expected}: {msg}");
            assert!(msg.contains(expected), "{noun}: {msg}");
            assert!(out.is_empty());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn human_formatting_of_plugin_template_and_probe_replies() {
    let human = |cmd: ControlCommand, result: serde_json::Value| {
        format_response_human(&cmd, &ControlResponse::ok(1, result))
    };
    let status = human(
        ControlCommand::PluginStatus,
        serde_json::json!({
            "enabled": true, "allow_dir": "/a", "loaded": true, "name": "live",
            "path": "/a/ui.so", "gen": 4, "generations_loaded": 256,
            "max_generations_warn": 256, "generation_warning": true,
            "last_reload_ms": 12.34, "last_error": "boom\n\u{1b}[31m",
            "using_builtin_fallback": false
        }),
    );
    for want in [
        "dev plugins: enabled",
        "active:      live",
        "gen:         4   loads: 256 (restart soon)",
        "path:        /a/ui.so",
        "allow dir:   /a",
        "last reload: 12.3 ms",
        "last error:  boom  [31m",
    ] {
        assert!(status.contains(want), "missing {want:?} in {status}");
    }
    assert!(!status.contains('\u{1b}'));

    assert_eq!(
        human(
            ControlCommand::ReloadPlugin { path: None },
            serde_json::json!({"gen": 2, "name": "live", "path": "/a/ui.so", "reload_ms": 3.0}),
        ),
        "plugin reloaded: live gen=2 reload=3.0ms\n  path: /a/ui.so"
    );
    assert_eq!(
        human(ControlCommand::ResetPlugin, serde_json::json!({"gen": 5})),
        "plugin reset to built-in glyph-ui (gen=5)"
    );
    assert_eq!(
        human(
            ControlCommand::UpsertTemplate {
                template: serde_json::json!({"id": "t1"})
            },
            serde_json::json!({}),
        ),
        "template 't1' installed"
    );
    assert_eq!(
        human(
            ControlCommand::RemoveProbe { id: "p".to_owned() },
            serde_json::json!({"removed": false}),
        ),
        "probe 'p' was not installed"
    );
    assert_eq!(
        human(
            ControlCommand::RemoveTemplate { id: "t".to_owned() },
            serde_json::json!({"removed": true}),
        ),
        "template 't' removed"
    );

    let templates = serde_json::json!([{"id": "t1", "active": true, "title": "Perf"}]);
    for shape in [
        templates.clone(),
        serde_json::json!({"templates": templates}),
    ] {
        assert_eq!(
            human(ControlCommand::ListTemplates, shape),
            "t1  visible  Perf"
        );
    }
    assert_eq!(
        human(ControlCommand::ListTemplates, serde_json::json!([])),
        "no templates installed"
    );
    assert_eq!(
        human(
            ControlCommand::ListProbes,
            serde_json::json!({"probes": [{
                "id": "p1", "active": true, "label": "slow", "severity": "warn",
                "trigger_count": 3, "last_error": "bad field"
            }]}),
        ),
        "ACTIVE  p1 [warn] slow  (triggered 3x)  error: bad field"
    );
    // An unrecognized shape is shown as JSON, never dropped.
    let odd = human(ControlCommand::ListProbes, serde_json::json!({"other": 7}));
    assert!(odd.contains("\"other\": 7"), "{odd}");
}

#[test]
fn inspect_summarizes_plugin_templates_and_active_probes_only_when_present() {
    let bare = format_inspect_human(&serde_json::json!({}));
    for absent in ["extensions:", "plugin err:", "probe:"] {
        assert!(!bare.contains(absent), "{bare}");
    }
    let text = format_inspect_human(&serde_json::json!({
        "plugin_gen": 2,
        "plugin_generations_loaded": 3,
        "plugin_error": "rolled back",
        "template_count": 1,
        "active_probes": [
            {"id": "p1", "active": true, "label": "slow", "severity": "error"},
            {"id": "p2", "active": false, "label": "quiet", "severity": "info"}
        ]
    }));
    assert!(
        text.contains("extensions: plugin_gen=2  plugin_loads=3  templates=1"),
        "{text}"
    );
    assert!(text.contains("plugin err: rolled back"), "{text}");
    assert!(text.contains("probe:      p1 [error] slow"), "{text}");
    assert!(!text.contains("p2"), "{text}");
}

#[test]
fn format_inspect_human_renders_optional_diagnostics_fields() {
    let val = serde_json::json!({
        "uptime_secs": 12.0,
        "total_frames": 100,
        "fps": 60.0,
        "render_ms_p50": 1.2,
        "render_ms_p95": 2.4,
        "render_ms_max": 3.1,
        "window_count": 2,
        "output_count": 1,
        "workspace_count": 1,
        "providers": { "terminal": 2, "scene3d": 0, "wayland": 0, "external_ring": 0, "remote_stream": 0 },
        "gpu_textures": 1,
        "dmabuf_enabled": true,
        "dmabuf_frames": 0,
        "shm_frames": 0,
        "tracked_apps": 0,
        "cached_apps": 10,
        "adapters": [],
        "log_path": "/tmp/state/stage-rs-stage.log",
        "last_error": "repo refused",
        "recent_events": [
            { "seq": 1, "ts_ms": 1000, "level": "error", "category": "repo", "message": "repo refused" }
        ]
    });
    let rendered = format_inspect_human(&val);
    assert!(
        rendered.contains("log path:   /tmp/state/stage-rs-stage.log"),
        "{rendered}"
    );
    assert!(rendered.contains("last error: repo refused"), "{rendered}");
    assert!(
        rendered.contains("1 buffered (latest [error/repo] repo refused)"),
        "{rendered}"
    );
    // Legacy JSON without pacing/latency fields omits pacing & queue ms lines cleanly.
    assert!(!rendered.contains("pacing:"), "{rendered}");
    assert!(!rendered.contains("queue ms:"), "{rendered}");

    // Current JSON with pacing & latency fields renders both cleanly with queue.present basis.
    let mut with_pacing = val;
    with_pacing["overpaced"] = serde_json::json!(3);
    with_pacing["acquire_blocked"] = serde_json::json!(2);
    with_pacing["gated"] = serde_json::json!(7);
    with_pacing["dt_burst"] = serde_json::json!({
        "p50_ms": 16.67, "p95_ms": 17.20, "max_ms": 18.50, "avg_ms": 16.80
    });
    with_pacing["key_to_present"] = serde_json::json!({
        "p50_ms": 4.20, "p95_ms": 8.10, "max_ms": 10.50, "sample_count": 32
    });
    with_pacing["cells_to_present"] = serde_json::json!({
        "p50_ms": 1.20, "p95_ms": 2.40, "max_ms": 3.10, "sample_count": 64
    });
    let rendered_pacing = format_inspect_human(&with_pacing);
    assert!(
        rendered_pacing.contains(
            "pacing:     overpaced=3  acquire_blocked=2  gated=7  dt_burst(p50=16.67 p95=17.20 max=18.50 ms)"
        ),
        "{rendered_pacing}"
    );
    assert!(
        rendered_pacing.contains(
            "queue ms:   key_to_present(p50=4.20 p95=8.10 max=10.50 n=32)  cells_to_present(p50=1.20 p95=2.40 max=3.10 n=64)  [to queue.present]"
        ),
        "{rendered_pacing}"
    );
}
