//! End-to-end Unix control-socket roundtrip, socket-permission check, and interactive tour tests.

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::ExitCode;

#[cfg(unix)]
use glyph_port::{decode_response, encode_line, ControlCommand, ControlResponse, ShaderSource};
#[cfg(unix)]
use glyph_wm::OutputId;

#[cfg(unix)]
use crate::exec::run_cli;
#[cfg(unix)]
use crate::stagectl_tour;
#[cfg(unix)]
use crate::tests_parse_core::s;
#[cfg(unix)]
use crate::types::{EXIT_ERR, EXIT_OK};

#[cfg(unix)]
#[test]
fn live_unix_socket_roundtrip_for_ping_inspect_config_shader_debug_watch_and_errors() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use glyph_port::{decode_request, WmEvent, CONTROL_VERSION};
    use glyph_wm::{CameraProjection, WindowId};

    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/stagectl-rt-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let sock = dir.join("stage.sock");
    let wgsl_file = dir.join("custom_shapes.wgsl");
    std::fs::write(&wgsl_file, "// test wgsl\n@vertex fn vs() {}\n").expect("write wgsl");

    let listener = UnixListener::bind(&sock).expect("bind fake stage socket");

    // Serve 10 sequential client connections covering every key command and error path.
    let server = thread::spawn(move || {
        for _ in 0..10 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read req");
            let req = decode_request(&line).expect("decode req");
            match req.command {
                ControlCommand::Ping => {
                    let resp = ControlResponse::ok(
                        req.id,
                        serde_json::json!({"pong": true, "version": CONTROL_VERSION}),
                    );
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                ControlCommand::Inspect => {
                    let resp = ControlResponse::ok(
                        req.id,
                        serde_json::json!({
                            "uptime_secs": 42.5,
                            "total_frames": 2550,
                            "fps": 60.0,
                            "render_ms_p50": 1.1,
                            "render_ms_p95": 2.4,
                            "render_ms_max": 4.0,
                            "render_ms_avg": 1.3,
                            "rss_kib": 131072,
                            "jank20_count": 2,
                            "wake_hz": 12.5,
                            "process_cpu_ms": 48.2,
                            "vram_usage_bytes": 67108864,
                            "vram_budget_bytes": 1073741824,
                            "gpu_passes_ms": {"stage_world": 0.42, "stage_hud": 0.11},
                            "config_gen": 3,
                            "shader_gen": 1,
                            "output_count": 1,
                            "workspace_count": 2,
                            "window_count": 3,
                            "providers": {
                                "terminal": 2,
                                "scene3d": 1,
                                "wayland": 0,
                                "external_ring": 0,
                                "remote_stream": 0
                            },
                            "gpu_textures": 5,
                            "dmabuf_enabled": true,
                            "dmabuf_frames": 10,
                            "shm_frames": 2,
                            "tracked_apps": 1,
                            "cached_apps": 25,
                            "adapters": ["fleet"]
                        }),
                    );
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                ControlCommand::PatchConfig { patch, persist } => {
                    assert_eq!(patch, serde_json::json!({"wm": {"gap": 24}}));
                    assert!(persist);
                    let resp = ControlResponse::ok(
                        req.id,
                        serde_json::json!({"gen": 2, "persisted": true}),
                    );
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                ControlCommand::ReloadShader { shader, source } => {
                    let info = match source {
                        ShaderSource::Inline(src) => {
                            assert!(src.contains("@vertex fn vs()"));
                            serde_json::json!({"shader": shader, "mode": "inline", "len": src.len()})
                        }
                        ShaderSource::Path(p) => {
                            serde_json::json!({"shader": shader, "mode": "path", "path": p})
                        }
                        ShaderSource::ResetBuiltin => {
                            serde_json::json!({"shader": shader, "mode": "reset"})
                        }
                    };
                    let resp = ControlResponse::ok(req.id, info);
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                ControlCommand::PatchDebugOverlay { patch } => {
                    assert_eq!(patch.perf_hud, Some(true));
                    assert_eq!(patch.clip_boxes, Some(true));
                    assert_eq!(patch.overdraw, None);
                    assert!(!patch.reset);
                    let applied = patch.apply_to(glyph_port::DebugOverlayFlags::default());
                    let resp = ControlResponse::ok(req.id, serde_json::to_value(applied).unwrap());
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                ControlCommand::SubscribeEvents => {
                    let ack = ControlResponse::ok(
                        req.id,
                        serde_json::json!({"subscribed": true, "version": CONTROL_VERSION}),
                    );
                    stream
                        .write_all(encode_line(&ack).unwrap().as_bytes())
                        .unwrap();
                    let e1 = WmEvent::WindowOpened {
                        window: WindowId(7),
                        title: "term".to_owned(),
                    };
                    let e2 = WmEvent::ProjectionChanged {
                        output: OutputId(1),
                        projection: CameraProjection::Perspective,
                    };
                    stream
                        .write_all(encode_line(&e1).unwrap().as_bytes())
                        .unwrap();
                    stream
                        .write_all(encode_line(&e2).unwrap().as_bytes())
                        .unwrap();
                    stream.flush().unwrap();
                }
                ControlCommand::QueryAdapter { name } => {
                    let resp = ControlResponse::err(req.id, format!("unknown adapter '{name}'"));
                    stream
                        .write_all(encode_line(&resp).unwrap().as_bytes())
                        .unwrap();
                }
                other => panic!("unexpected command in test server: {other:?}"),
            }
        }
    });

    let sock_env = Some(OsString::from(&sock));

    // 1. ping (human)
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(s(&["ping"]), sock_env.clone(), &mut out, &mut err);
    assert_eq!(code, ExitCode::from(EXIT_OK));
    assert_eq!(String::from_utf8(out).unwrap().trim(), "pong (v1)");
    assert!(err.is_empty());

    // 2. inspect (pretty human summary)
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(s(&["inspect"]), sock_env.clone(), &mut out, &mut err);
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Stage Inspect"), "{text}");
    assert!(text.contains("fps: 60.0"), "{text}");
    assert!(text.contains("jank20: 2"), "{text}");
    assert!(text.contains("wake_hz: 12.5"), "{text}");
    assert!(text.contains("rss=128.0 MiB"), "{text}");
    assert!(text.contains("cpu=48.2 ms"), "{text}");
    assert!(text.contains("vram=64.0/1024.0 MiB"), "{text}");
    assert!(text.contains("stage_world=0.42ms"), "{text}");
    assert!(text.contains("config_gen=3  shader_gen=1"), "{text}");
    assert!(text.contains("adapters:   fleet"), "{text}");

    // 3. inspect --json (raw JSON)
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&["--json", "inspect"]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let raw_resp = decode_response(&String::from_utf8(out).unwrap()).expect("valid json");
    assert!(raw_resp.ok);
    assert_eq!(raw_resp.result.unwrap()["window_count"], 3);

    // 4. config patch --persist
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&[
            "config",
            "patch",
            r#"{"wm":{"gap":24}}"#,
            "--persist",
            "--json",
        ]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let patch_resp = decode_response(&String::from_utf8(out).unwrap()).expect("patch json");
    assert!(patch_resp.ok);
    assert_eq!(patch_resp.result.unwrap()["persisted"], true);

    // 5a. shader reload (path mode)
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&[
            "shader",
            "reload",
            "shapes",
            wgsl_file.to_str().unwrap(),
            "--json",
        ]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let sh_path_resp = decode_response(&String::from_utf8(out).unwrap()).expect("shader path");
    assert!(sh_path_resp.ok);
    assert_eq!(sh_path_resp.result.as_ref().unwrap()["mode"], "path");
    assert_eq!(
        sh_path_resp.result.unwrap()["path"],
        wgsl_file.to_str().unwrap()
    );

    // 5b. shader reload --inline
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&[
            "shader",
            "reload",
            "shapes",
            wgsl_file.to_str().unwrap(),
            "--inline",
            "--json",
        ]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let sh_resp = decode_response(&String::from_utf8(out).unwrap()).expect("shader json");
    assert!(sh_resp.ok);
    assert_eq!(sh_resp.result.unwrap()["mode"], "inline");

    // 5c. shader reset
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&["shader", "reset", "cells", "--json"]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let sh_reset = decode_response(&String::from_utf8(out).unwrap()).expect("shader reset");
    assert!(sh_reset.ok);
    assert_eq!(sh_reset.result.unwrap()["mode"], "reset");

    // 6. debug
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&["debug", "--perf-hud", "on", "--clip-boxes", "on", "--json"]),
        sock_env.clone(),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_OK));
    let dbg_resp = decode_response(&String::from_utf8(out).unwrap()).expect("debug json");
    assert!(dbg_resp.ok);
    assert_eq!(dbg_resp.result.unwrap()["perf_hud"], true);

    // 7. watch (streams NDJSON WmEvents until EOF)
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(s(&["watch"]), sock_env.clone(), &mut out, &mut err);
    assert_eq!(code, ExitCode::from(EXIT_OK));
    assert!(err.is_empty());
    let streamed = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = streamed.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 WmEvent lines, got {streamed:?}");
    let ev1: WmEvent = serde_json::from_str(lines[0]).expect("ev1");
    let ev2: WmEvent = serde_json::from_str(lines[1]).expect("ev2");
    assert!(matches!(
        ev1,
        WmEvent::WindowOpened {
            window: WindowId(7),
            ..
        }
    ));
    assert!(matches!(
        ev2,
        WmEvent::ProjectionChanged {
            output: OutputId(1),
            projection: CameraProjection::Perspective
        }
    ));

    // 8. Server ok: false -> exit code 1 with clean error message.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(s(&["adapter", "missing"]), sock_env, &mut out, &mut err);
    assert_eq!(code, ExitCode::from(EXIT_ERR));
    assert!(out.is_empty());
    assert!(String::from_utf8(err).unwrap().contains("unknown adapter"));

    server.join().expect("server thread join");

    // Unreachable socket -> exit code 1.
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&["--socket", dir.join("nope.sock").to_str().unwrap(), "ping"]),
        None,
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_ERR));
    assert!(!err.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn refuses_socket_in_permissive_parent_directory() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let dir = PathBuf::from(format!("/tmp/stagectl-perm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).expect("chmod 0750");
    let sock = dir.join("stage.sock");
    let _listener = UnixListener::bind(&sock).expect("bind");

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_cli(
        s(&["ping"]),
        Some(OsString::from(&sock)),
        &mut out,
        &mut err,
    );
    assert_eq!(code, ExitCode::from(EXIT_ERR));
    assert!(out.is_empty());
    let msg = String::from_utf8(err).unwrap();
    assert!(
        msg.contains("unsafe mode") || msg.contains("refusing control socket"),
        "unexpected stderr: {msg:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn live_unix_socket_roundtrip_for_plugin_template_probe_and_their_events() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use glyph_port::{decode_request, WmEvent};

    let dir = PathBuf::from(format!("/tmp/stagectl-m6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let sock = dir.join("stage.sock");
    let template_file = dir.join("t.json");
    std::fs::write(&template_file, r#"{"id":"t1"}"#).unwrap();
    let probe_file = dir.join("p.json");
    std::fs::write(&probe_file, r#"{"id":"p1"}"#).unwrap();
    let template_path = template_file.to_str().unwrap();
    let probe_path = probe_file.to_str().unwrap();

    let events = vec![
        WmEvent::PluginReloaded {
            gen: 2,
            ok: false,
            name: None,
            error: Some("bad abi".to_owned()),
        },
        WmEvent::TemplateUpdated {
            id: "t1".to_owned(),
            active: true,
        },
        WmEvent::ProbeTriggered {
            id: "p1".to_owned(),
            active: true,
            label: "slow".to_owned(),
            severity: "warn".to_owned(),
        },
    ];

    let t1 = serde_json::json!({"id": "t1"});
    let p1 = serde_json::json!({"id": "p1"});
    let cases: Vec<(Vec<&str>, ControlCommand)> = vec![
        (vec!["plugin", "status"], ControlCommand::PluginStatus),
        (
            vec!["plugin", "reload", "/abs/ui.so"],
            ControlCommand::ReloadPlugin {
                path: Some("/abs/ui.so".to_owned()),
            },
        ),
        (vec!["plugin", "reset"], ControlCommand::ResetPlugin),
        (
            vec!["template", "set", template_path],
            ControlCommand::UpsertTemplate { template: t1 },
        ),
        (
            vec!["template", "remove", "t1"],
            ControlCommand::RemoveTemplate {
                id: "t1".to_owned(),
            },
        ),
        (vec!["template", "list"], ControlCommand::ListTemplates),
        (
            vec!["probe", "set", probe_path],
            ControlCommand::UpsertProbe { probe: p1 },
        ),
        (
            vec!["probe", "remove", "p1"],
            ControlCommand::RemoveProbe {
                id: "p1".to_owned(),
            },
        ),
        (vec!["probe", "list"], ControlCommand::ListProbes),
    ];

    let listener = UnixListener::bind(&sock).expect("bind fake stage socket");
    let expected: Vec<ControlCommand> = cases.iter().map(|(_, c)| c.clone()).collect();
    let server_events = events.clone();
    // One connection per case answered with `{"gen": 7}`, then one rejected, then `watch`.
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..expected.len() + 2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).expect("read req");
            let req = decode_request(&line).expect("decode req");
            let rejected = turn == expected.len();
            let resp = if rejected {
                ControlResponse::err(req.id, "dev plugins disabled")
            } else {
                ControlResponse::ok(req.id, serde_json::json!({"gen": 7}))
            };
            stream
                .write_all(encode_line(&resp).unwrap().as_bytes())
                .unwrap();
            if req.command == ControlCommand::SubscribeEvents {
                for event in &server_events {
                    stream
                        .write_all(encode_line(event).unwrap().as_bytes())
                        .unwrap();
                }
            }
            seen.push(req.command);
        }
        seen
    });

    let run = |argv: &[&str]| {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_cli(s(argv), Some(OsString::from(&sock)), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    for (argv, _) in &cases {
        let mut argv = argv.clone();
        argv.push("--json");
        let (code, out, err) = run(&argv);
        assert_eq!(code, ExitCode::from(EXIT_OK), "{argv:?}: {err}");
        assert_eq!(
            decode_response(&out).expect("raw reply").result,
            Some(serde_json::json!({"gen": 7}))
        );
    }
    let (code, out, err) = run(&["plugin", "reload"]);
    assert_eq!(code, ExitCode::from(EXIT_ERR));
    assert!(out.is_empty());
    assert!(err.contains("dev plugins disabled"), "{err}");

    let (code, out, err) = run(&["watch"]);
    assert_eq!(code, ExitCode::from(EXIT_OK), "{err}");
    let streamed: Vec<WmEvent> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("event line"))
        .collect();
    assert_eq!(streamed, events);

    let seen = server.join().expect("server thread join");
    let sent: Vec<ControlCommand> = cases.into_iter().map(|(_, c)| c).collect();
    assert_eq!(&seen[..sent.len()], &sent[..]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn tour_end_to_end_installs_handles_clicks_and_removes_card() {
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use glyph_port::{decode_request, WmEvent, CONTROL_VERSION};

    let dir = PathBuf::from("/tmp").join(format!(
        "g3d-tour-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let sock = dir.join("control.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let received = Arc::new(Mutex::new(Vec::<ControlCommand>::new()));
    let recv_bg = Arc::clone(&received);

    let server = thread::spawn(move || {
        // 1. First connection: SubscribeEvents stream.
        let (mut sub_stream, _) = listener.accept().unwrap();
        let mut sub_reader = std::io::BufReader::new(sub_stream.try_clone().unwrap());
        let mut line = String::new();
        std::io::BufRead::read_line(&mut sub_reader, &mut line).unwrap();
        let req = decode_request(&line).unwrap();
        assert_eq!(req.command, ControlCommand::SubscribeEvents);
        let ack = ControlResponse::ok(
            req.id,
            serde_json::json!({"subscribed": true, "version": CONTROL_VERSION}),
        );
        sub_stream
            .write_all(encode_line(&ack).unwrap().as_bytes())
            .unwrap();

        // Helper to answer one synchronous ControlRequest connection.
        let accept_one = |listener: &UnixListener, recv: &Arc<Mutex<Vec<ControlCommand>>>| {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut l = String::new();
            std::io::BufRead::read_line(&mut r, &mut l).unwrap();
            let req = decode_request(&l).unwrap();
            recv.lock().unwrap().push(req.command);
            let resp = ControlResponse::ok(req.id, serde_json::json!({ "ok": true }));
            s.write_all(encode_line(&resp).unwrap().as_bytes()).unwrap();
        };

        // 2. Initial UpsertTemplate (step 1).
        accept_one(&listener, &recv_bg);

        // 3. Emit Try It click -> expect PatchConfig (expand dock) + refreshed UpsertTemplate.
        let click_try = WmEvent::TemplateClicked {
            id: stagectl_tour::TOUR_TEMPLATE_ID.to_owned(),
            hit_id: stagectl_tour::HIT_TRY.to_owned(),
        };
        sub_stream
            .write_all(encode_line(&click_try).unwrap().as_bytes())
            .unwrap();
        accept_one(&listener, &recv_bg);
        accept_one(&listener, &recv_bg);

        // 4. Emit Next click -> expect step 2 UpsertTemplate.
        let click_next = WmEvent::TemplateClicked {
            id: stagectl_tour::TOUR_TEMPLATE_ID.to_owned(),
            hit_id: stagectl_tour::HIT_NEXT.to_owned(),
        };
        sub_stream
            .write_all(encode_line(&click_next).unwrap().as_bytes())
            .unwrap();
        accept_one(&listener, &recv_bg);

        // 5. Emit Close click -> expect RemoveTemplate and exit.
        let click_close = WmEvent::TemplateClicked {
            id: stagectl_tour::TOUR_TEMPLATE_ID.to_owned(),
            hit_id: stagectl_tour::HIT_CLOSE.to_owned(),
        };
        sub_stream
            .write_all(encode_line(&click_close).unwrap().as_bytes())
            .unwrap();
        accept_one(&listener, &recv_bg);
    });

    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli(
        vec!["--socket".into(), sock.display().to_string(), "tour".into()],
        None,
        &mut out,
        &mut err,
    );
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(
        code,
        ExitCode::from(EXIT_OK),
        "stderr={}",
        String::from_utf8_lossy(&err)
    );
    let cmds = received.lock().unwrap();
    assert!(matches!(cmds[0], ControlCommand::UpsertTemplate { .. }));
    assert!(matches!(cmds[1], ControlCommand::PatchConfig { .. }));
    assert!(matches!(cmds[2], ControlCommand::UpsertTemplate { .. }));
    assert!(matches!(cmds[3], ControlCommand::UpsertTemplate { .. }));
    assert_eq!(
        cmds[4],
        ControlCommand::RemoveTemplate {
            id: stagectl_tour::TOUR_TEMPLATE_ID.to_owned(),
        }
    );
}
