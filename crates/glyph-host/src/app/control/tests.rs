//! ControlPort commands that change state, answered by a `StageApp` with no windows, GPU,
//! termd or bus. Commands needing those are covered where they can run: `SpawnRepoScene`
//! (builds a repo scene of the working tree), `CaptureOutput`/`ReloadShader` success (GPU),
//! `SpawnApp` success (nested Wayland) and the graceful close of a live Wayland window.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_port::{
    ControlCommand, ControlRequest, ControlResponse, DebugOverlayFlags, DebugOverlayPatch,
    ShaderSource, SplitDir, StageShaderKind, WmEvent,
};
use glyph_wm::{CameraProjection, WmAction};
use term_session::Target;

use super::StageApp;
use crate::app::tests::ScratchDir;
use crate::launcher::AppLauncher;
use crate::settings::SettingsTab;
use crate::StageOptions;

/// A private scratch directory (saves refuse group- or world-writable parents).
pub(in crate::app) fn private_dir(tag: &str) -> ScratchDir {
    let dir = ScratchDir::new(tag);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700");
    }
    dir
}

/// A `StageApp` whose config, state and app cache live in `dir`, with one output so windows
/// have a workspace. Its terminals live behind a bus socket that does not exist: a spawn there can
/// neither reach nor start a `g3d-termd`.
pub(in crate::app) fn test_app(dir: &Path) -> StageApp {
    test_app_waking(dir, Arc::new(|| {}))
}

/// [`test_app`] with `wake` called whenever its terminals have news.
pub(in crate::app) fn test_app_waking(dir: &Path, wake: Arc<dyn Fn() + Send + Sync>) -> StageApp {
    let options = term_session::HubOptions {
        client_name: crate::TERMD_CLIENT_NAME.to_owned(),
        ..term_session::HubOptions::default()
    };
    test_app_with_hub_options(dir, wake, options)
}

/// [`test_app_waking`] with explicit [`term_session::HubOptions`] (for deterministic custom
/// `CoalescePolicy` in zero-sleep live mock daemon tests).
pub(in crate::app) fn test_app_with_hub_options(
    dir: &Path,
    wake: Arc<dyn Fn() + Send + Sync>,
    options: term_session::HubOptions,
) -> StageApp {
    let opts = StageOptions {
        termd_ns: "control-test".to_owned(),
        state_path: Some(dir.join("state.json")),
        config_path: Some(dir.join("stage.json")),
        ..StageOptions::default()
    };
    let launcher = AppLauncher::with_dirs(dir.join("apps.json"), Vec::<PathBuf>::new());
    let mut app = StageApp::with_hub_options(opts, wake, launcher, options);
    app.terms.local = Target::bus_stream(dir.join("no-bus.sock"), "nowhere", "control-test");
    let (out_id, _) = app.wm.add_output("test", (1280.0, 800.0), 1.0);
    app.screens.register_test_output(out_id, (1280, 800));
    app
}

fn send(app: &mut StageApp, command: ControlCommand) -> (ControlResponse, bool) {
    app.handle_control_request(&ControlRequest { id: 7, command })
}

fn ok(resp: &ControlResponse) -> &serde_json::Value {
    assert!(resp.ok, "expected ok, got {:?}", resp.error);
    resp.result.as_ref().expect("ok reply carries a result")
}

#[test]
fn dispatch_changes_the_wm_and_marks_the_layout_dirty() {
    let dir = private_dir("ctl-dispatch");
    let mut app = test_app(&dir.0);
    // Only a booted Stage saves its layout.
    app.booted = true;
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::Dispatch {
            action: WmAction::SetProjection(CameraProjection::Perspective),
        },
    );
    assert!(resp.ok && mutated);
    assert_eq!(app.wm.projection, CameraProjection::Perspective);
    assert!(app.autosave.is_dirty());
}

#[test]
fn spawn_terminal_opens_a_window_that_waits_for_its_terminal() {
    let dir = private_dir("ctl-term");
    let mut app = test_app(&dir.0);
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::SpawnTerminal {
            title: Some("t".to_owned()),
            command: None,
            split: None,
            cwd: None,
        },
    );
    let window = ok(&resp)["window_id"].as_u64().expect("window id");
    assert!(mutated);
    assert!(app.wm.windows.keys().any(|w| w.0 == window));
    assert_eq!(app.providers.len(), 1);
    assert_eq!(app.terms.requests.len(), 1);
}

#[test]
fn remote_commands_open_a_window_or_fail_without_one() {
    let dir = private_dir("ctl-remote");
    let mut app = test_app(&dir.0);
    let (resp, _) = send(
        &mut app,
        ControlCommand::SpawnRemoteTty {
            // Refused before anything looks for the bus: a valid host would dial the live one.
            host: "-x".to_owned(),
            command: None,
            title: None,
        },
    );
    assert!(!resp.ok && app.terms.requests.is_empty());
    let (resp, _) = send(
        &mut app,
        ControlCommand::ConnectRemoteStream {
            addr: "203.0.113.5:9000".to_owned(),
            title: None,
        },
    );
    assert!(!resp.ok, "a non-loopback stream is refused before dialing");
    assert!(app.providers.is_empty());

    let sock = dir.0.join("absent.sock");
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::ConnectRemoteStream {
            addr: format!("unix:{}", sock.display()),
            title: Some("stream".to_owned()),
        },
    );
    ok(&resp);
    assert!(
        mutated,
        "the window opens at once and closes itself if the dial fails"
    );
    assert_eq!(app.providers.len(), 1);
}

#[test]
fn spawn_and_kill_app_fail_without_wayland_or_a_tracked_pid() {
    let dir = private_dir("ctl-app");
    let mut app = test_app(&dir.0);
    // On macOS, launch_wayland_app falls back to native app spawning without a nested Wayland
    // compositor; on Linux/other platforms it fails cleanly when Wayland is down.
    #[cfg(not(target_os = "macos"))]
    {
        let (resp, mutated) = send(
            &mut app,
            ControlCommand::SpawnApp {
                argv: vec!["true".to_owned()],
                title: None,
            },
        );
        assert!(!resp.ok && !mutated);
        assert!(app.diagnostics.last_error().is_some());
    }
    let (resp, mutated) = send(&mut app, ControlCommand::KillApp { pid: u32::MAX });
    assert!(!resp.ok && !mutated);
}

#[test]
fn refresh_app_cache_writes_the_cache() {
    let dir = private_dir("ctl-apps");
    let mut app = test_app(&dir.0);
    let (resp, mutated) = send(&mut app, ControlCommand::RefreshAppCache);
    assert_eq!(ok(&resp)["app_count"], 0);
    assert!(mutated);
}

#[test]
fn set_debug_overlay_replaces_the_flags() {
    let dir = private_dir("ctl-overlay");
    let mut app = test_app(&dir.0);
    let flags = DebugOverlayFlags {
        perf_hud: true,
        ..DebugOverlayFlags::default()
    };
    let (resp, mutated) = send(&mut app, ControlCommand::SetDebugOverlay { flags });
    assert_eq!(ok(&resp)["flags"]["perf_hud"], true);
    assert!(mutated);
    assert!(app.debug_overlay.perf_hud);
}

#[test]
fn reload_shader_without_a_gpu_fails_but_still_redraws() {
    let dir = private_dir("ctl-shader");
    let mut app = test_app(&dir.0);
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::ReloadShader {
            shader: StageShaderKind::Cells,
            source: ShaderSource::ResetBuiltin,
        },
    );
    assert!(!resp.ok);
    assert!(mutated, "a failed reload redraws so the error notice shows");
}

#[test]
fn patch_config_applies_live_and_persists_on_request() {
    let dir = private_dir("ctl-config");
    let mut app = test_app(&dir.0);
    let gen0 = app.config_gen;
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::PatchConfig {
            patch: serde_json::json!({ "wm": { "gap": 13.0 } }),
            persist: false,
        },
    );
    assert_eq!(ok(&resp)["persisted"], false);
    assert!(mutated);
    assert_eq!(app.live_config.wm.gap, 13.0);
    assert!(app.config_gen > gen0);
    assert!(!dir.0.join("stage.json").exists());

    let (resp, _) = send(
        &mut app,
        ControlCommand::PatchConfig {
            patch: serde_json::json!({ "wm": { "gap": 15.0 } }),
            persist: true,
        },
    );
    assert_eq!(ok(&resp)["persisted"], true);
    let saved = std::fs::read_to_string(dir.0.join("stage.json")).expect("saved config");
    assert!(saved.contains("15.0"), "{saved}");

    let (resp, mutated) = send(
        &mut app,
        ControlCommand::PatchConfig {
            patch: serde_json::json!({ "wm": { "gap": -1.0 } }),
            persist: false,
        },
    );
    assert!(!resp.ok && !mutated);
    assert_eq!(app.live_config.wm.gap, 15.0);
}

#[test]
fn plugin_reset_and_reload_with_dev_plugins_off() {
    let dir = private_dir("ctl-plugin");
    let mut app = test_app(&dir.0);
    let gen0 = app.ui_plugins.plugin_gen();
    let (resp, mutated) = send(&mut app, ControlCommand::ResetPlugin);
    assert_eq!(ok(&resp)["using_builtin_fallback"], true);
    assert!(mutated);
    assert_eq!(app.ui_plugins.plugin_gen(), gen0 + 1);
    assert!(app.plugin_watcher.is_none());

    let (resp, mutated) = send(&mut app, ControlCommand::ReloadPlugin { path: None });
    assert!(!resp.ok && !mutated, "dev plugins are off by default");
}

#[test]
fn templates_install_replace_respect_the_limit_and_remove() {
    let dir = private_dir("ctl-tpl");
    let mut app = test_app(&dir.0);
    let tpl = |id: &str| {
        serde_json::json!({
            "id": id,
            "root": { "kind": "text", "text": "hi" }
        })
    };
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::UpsertTemplate { template: tpl("a") },
    );
    assert_eq!(ok(&resp)["count"], 1);
    assert!(mutated);
    let layer = app.templates["a"].0;
    let (resp, _) = send(
        &mut app,
        ControlCommand::UpsertTemplate { template: tpl("a") },
    );
    assert_eq!(ok(&resp)["count"], 1);
    assert_eq!(app.templates["a"].0, layer, "replacing keeps the layer");

    for n in 1..super::super::templates::MAX_LIVE_TEMPLATES {
        let (resp, _) = send(
            &mut app,
            ControlCommand::UpsertTemplate {
                template: tpl(&format!("t{n}")),
            },
        );
        ok(&resp);
    }
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::UpsertTemplate {
            template: tpl("over"),
        },
    );
    assert!(!resp.ok && !mutated);

    let (resp, _) = send(
        &mut app,
        ControlCommand::UpsertTemplate {
            template: serde_json::json!({}),
        },
    );
    assert!(!resp.ok);

    app.template_pointer_captured = true;
    for id in app.templates.keys().cloned().collect::<Vec<_>>() {
        let (resp, mutated) = send(&mut app, ControlCommand::RemoveTemplate { id });
        assert_eq!(ok(&resp)["removed"], true);
        assert!(mutated);
    }
    assert!(app.templates.is_empty());
    assert!(
        !app.template_pointer_captured,
        "removing the last template drops its capture"
    );
    let (resp, _) = send(
        &mut app,
        ControlCommand::RemoveTemplate { id: "a".to_owned() },
    );
    assert_eq!(ok(&resp)["removed"], false);
}

#[test]
fn probes_install_evaluate_and_remove() {
    let dir = private_dir("ctl-probe");
    let mut app = test_app(&dir.0);
    let probe = serde_json::json!({
        "id": "windows",
        "expr": "window_count > 0",
        "label": "{{window_count}} windows",
        "severity": "warn"
    });
    let (resp, mutated) = send(&mut app, ControlCommand::UpsertProbe { probe });
    assert_eq!(ok(&resp)["active"], false);
    assert!(mutated);

    let (resp, _) = send(
        &mut app,
        ControlCommand::SpawnTerminal {
            title: None,
            command: None,
            split: None,
            cwd: None,
        },
    );
    ok(&resp);
    let (resp, mutated) = send(&mut app, ControlCommand::ListProbes);
    assert_eq!(ok(&resp)["probes"][0]["active"], true);
    assert!(
        mutated,
        "a probe that flipped redraws even though ListProbes only reads"
    );
    assert_eq!(
        app.probe_notice().map(|n| n.0),
        Some("1 windows".to_owned())
    );

    let (resp, mutated) = send(
        &mut app,
        ControlCommand::RemoveProbe {
            id: "windows".to_owned(),
        },
    );
    assert_eq!(ok(&resp)["removed"], true);
    assert!(mutated);
    assert!(app.probes.is_empty());
    let (resp, _) = send(
        &mut app,
        ControlCommand::UpsertProbe {
            probe: serde_json::json!({}),
        },
    );
    assert!(!resp.ok);
}

#[test]
fn settings_window_opens_on_a_tab_and_closes() {
    let dir = private_dir("ctl-settings");
    let mut app = test_app(&dir.0);
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::SetSettingsWindow {
            open: true,
            tab: Some("colors".to_owned()),
        },
    );
    assert_eq!(ok(&resp)["tab"], SettingsTab::Colors.id());
    assert!(mutated);
    assert!(app.settings.is_open());
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetSettingsWindow {
            open: true,
            tab: Some("nope".to_owned()),
        },
    );
    assert!(!resp.ok);
    let (resp, _) = send(
        &mut app,
        ControlCommand::SetSettingsWindow {
            open: false,
            tab: None,
        },
    );
    ok(&resp);
    assert!(!app.settings.is_open());
}

#[test]
fn read_only_commands_do_not_redraw() {
    let dir = private_dir("ctl-read");
    let mut app = test_app(&dir.0);
    for command in [
        ControlCommand::ListPorts,
        ControlCommand::Inspect,
        ControlCommand::ListApps,
        ControlCommand::SurfaceTree,
        ControlCommand::GetConfig,
        ControlCommand::PluginStatus,
        ControlCommand::ListTemplates,
        ControlCommand::ListProbes,
    ] {
        let (resp, mutated) = send(&mut app, command.clone());
        assert!(resp.ok, "{command:?}: {:?}", resp.error);
        assert!(!mutated, "{command:?}");
    }
}

/// Stopping a group is confirmed from the palette, so reopening the palette keeps a group arm;
/// any other arm (a window kill) still ends when the palette opens.
#[test]
fn opening_the_palette_keeps_a_group_stop_armed() {
    use std::time::Instant;

    use crate::kill_arm::{ArmedBy, ArmedKillTarget};

    let dir = private_dir("ctl-palette-arm");
    let mut app = test_app(&dir.0);
    let output = *app.wm.outputs.keys().next().expect("test output");
    let now = Instant::now();
    let group = ArmedKillTarget::Group {
        target: Target::namespace("g"),
        live_since: 1,
        by: ArmedBy::Ui,
    };
    let _ = app.kill_arm.trigger(group.clone(), now);
    app.open_palette_with_prefix(output, None);
    assert_eq!(app.kill_arm.armed_target(Instant::now()), Some(&group));
    assert!(app.palette.is_open());

    app.palette.close();
    let window = ArmedKillTarget::Window(glyph_wm::WindowId(9));
    let _ = app.kill_arm.trigger(window, Instant::now());
    app.open_palette_with_prefix(output, None);
    assert_eq!(app.kill_arm.armed_target(Instant::now()), None);
}

#[test]
fn resolve_control_socket_handles_default_explicit_and_none_opt_out() {
    use crate::app::boot::resolve_control_socket;

    let def = resolve_control_socket(None, "work")
        .expect("default resolves")
        .expect("default is Some");
    assert_eq!(
        def.file_name().and_then(|s| s.to_str()),
        Some("control-work.sock")
    );

    assert_eq!(
        resolve_control_socket(Some(Path::new("none")), "work").unwrap(),
        None
    );
    assert_eq!(
        resolve_control_socket(Some(Path::new("NONE")), "work").unwrap(),
        None
    );
    assert_eq!(
        resolve_control_socket(Some(Path::new("/tmp/custom.sock")), "work").unwrap(),
        Some(PathBuf::from("/tmp/custom.sock"))
    );
}

#[test]
fn bind_control_server_sets_ports_launcher_and_terminal_env_and_respects_none() {
    let dir = private_dir("ctl-bind-env");
    let sock = dir.0.join("control-stage.sock");
    let mut app = test_app(&dir.0);
    app.opts.control_socket = Some(sock.clone());
    app.bind_control_server();

    assert!(app.control_server.is_some());
    assert_eq!(app.launcher.control_socket(), Some(sock.as_path()));
    let (ports_resp, _) = send(&mut app, ControlCommand::ListPorts);
    assert_eq!(
        ok(&ports_resp)["control_socket"],
        sock.display().to_string()
    );
    let spawn_opts = app.terms.spawner.local("t1".to_owned(), None, None);
    assert_eq!(
        spawn_opts
            .env
            .as_ref()
            .and_then(|e| e.get("GLYPH_STAGE_SOCKET"))
            .and_then(|v| v.as_deref()),
        Some(sock.to_string_lossy().as_ref())
    );
    drop(app.control_server.take());
    assert!(!sock.exists(), "socket unlinked on drop");

    // Stale leftover socket file at the target path is cleanly taken over on bind.
    let stale = std::os::unix::net::UnixListener::bind(&sock).expect("create stale socket");
    drop(stale);
    assert!(sock.exists(), "uncleaned socket file remains on disk");
    let mut takeover = test_app(&dir.0);
    takeover.opts.control_socket = Some(sock.clone());
    takeover.bind_control_server();
    assert!(
        takeover.control_server.is_some(),
        "ControlServer should take over a stale dead socket cleanly"
    );
    drop(takeover.control_server.take());
    assert!(!sock.exists());

    // Opt-out via `--stage-socket none`: no server, null ListPorts, GLYPH_STAGE_SOCKET unset.
    let mut disabled = test_app(&dir.0);
    disabled.opts.control_socket = Some(PathBuf::from("none"));
    disabled.bind_control_server();
    assert!(disabled.control_server.is_none());
    assert_eq!(disabled.launcher.control_socket(), None);
    let (ports_resp, _) = send(&mut disabled, ControlCommand::ListPorts);
    assert!(ok(&ports_resp)["control_socket"].is_null());
    let spawn_opts = disabled.terms.spawner.local("t2".to_owned(), None, None);
    assert_eq!(
        spawn_opts
            .env
            .as_ref()
            .and_then(|e| e.get("GLYPH_STAGE_SOCKET")),
        Some(&None)
    );
}

#[test]
fn bind_surface_port_sets_ports_launcher_and_terminal_env_and_respects_none() {
    let dir = private_dir("surf-bind-env");
    let sock = dir.0.join("surface-stage.sock");
    let mut app = test_app(&dir.0);
    app.opts.surface_socket = Some(sock.clone());
    app.bind_surface_port();

    assert!(app.frame_ring.is_some());
    assert_eq!(app.launcher.surface_socket(), Some(sock.as_path()));
    let (ports_resp, _) = send(&mut app, ControlCommand::ListPorts);
    assert_eq!(
        ok(&ports_resp)["surface_socket"],
        sock.display().to_string()
    );
    let spawn_opts = app.terms.spawner.local("t1".to_owned(), None, None);
    assert_eq!(
        spawn_opts
            .env
            .as_ref()
            .and_then(|e| e.get("GLYPH_STAGE_SURFACE_SOCKET"))
            .and_then(|v| v.as_deref()),
        Some(sock.to_string_lossy().as_ref())
    );
    let foreign_opts = app
        .terms
        .spawner
        .foreign_local("t-foreign".to_owned(), None, None);
    assert!(
        foreign_opts.env.is_none(),
        "foreign namespaces must not inherit GLYPH_STAGE_SURFACE_SOCKET"
    );
    drop(app.frame_ring.take());
    assert!(!sock.exists(), "surface socket unlinked on drop");

    // Opt-out via `--stage-surface-socket none`: no server, null ListPorts, env unset.
    let mut disabled = test_app(&dir.0);
    disabled.opts.surface_socket = Some(PathBuf::from("none"));
    disabled.bind_surface_port();
    assert!(disabled.frame_ring.is_none());
    assert_eq!(disabled.launcher.surface_socket(), None);
    let (ports_resp, _) = send(&mut disabled, ControlCommand::ListPorts);
    assert!(ok(&ports_resp)["surface_socket"].is_null());
    let spawn_opts = disabled.terms.spawner.local("t2".to_owned(), None, None);
    assert_eq!(
        spawn_opts
            .env
            .as_ref()
            .and_then(|e| e.get("GLYPH_STAGE_SURFACE_SOCKET")),
        Some(&None)
    );
}

#[cfg(unix)]
#[test]
fn open_url_command_dispatches_to_glyph_web_with_surface_socket_and_rejects_bad_schemes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = private_dir("open-url-web");
    let sock = dir.0.join("surface-web.sock");
    let out_file = dir.0.join("captured-args.txt");
    let stub = dir.0.join("glyph-web-stub");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nprintf 'SURF=%s\\n' \"$GLYPH_STAGE_SURFACE_SOCKET\" > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\n",
            out_file.display(),
            out_file.display()
        ),
    )
    .expect("write stub");
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).unwrap();

    let mut app = test_app(&dir.0);
    app.opts.surface_socket = Some(sock.clone());
    app.bind_surface_port();

    // 1. Unsafe scheme is rejected cleanly via diagnostic notice without spawning.
    let out_id = app.wm.seat.active_output.expect("active output");
    app.dispatch_host_key_command(
        None,
        out_id,
        crate::input::HostKeyCommand::OpenUrl("javascript:alert(1)".to_owned()),
    );
    assert!(!out_file.exists());
    assert!(
        app.diagnostics
            .recent_events()
            .iter()
            .any(|e| e.category == "web" && e.message.contains("javascript:alert(1)")),
        "unsafe OpenUrl must record a web diagnostic error"
    );

    // 2. Valid https URL spawns glyph-web with --surface-socket and GLYPH_STAGE_SURFACE_SOCKET.
    app.open_url_command_with("https://github.com".to_owned(), Some(stub));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        app.reap_tracked_apps();
        if out_file.exists() && app.launcher.list_running().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let captured = std::fs::read_to_string(&out_file).expect("stub output");
    let lines: Vec<&str> = captured.lines().collect();
    assert_eq!(
        lines,
        vec![
            format!("SURF={}", sock.display()),
            "open".to_owned(),
            "--surface-socket".to_owned(),
            sock.display().to_string(),
            "https://github.com".to_owned(),
        ]
    );
    drop(app.frame_ring.take());
}

#[test]
fn spawn_terminal_supports_split_and_explicit_cwd() {
    let dir = private_dir("ctl-split-cwd");
    let mut app = test_app(&dir.0);

    // Base terminal.
    let (r1, _) = send(
        &mut app,
        ControlCommand::SpawnTerminal {
            title: Some("base".to_owned()),
            command: None,
            split: None,
            cwd: None,
        },
    );
    let base_win = glyph_wm::WindowId(ok(&r1)["window_id"].as_u64().unwrap());

    // Vertical split with explicit cwd -> new column right of base, cwd preserved in SpawnOptions.
    let (r2, mutated) = send(
        &mut app,
        ControlCommand::SpawnTerminal {
            title: Some("right".to_owned()),
            command: None,
            split: Some(SplitDir::Vertical),
            cwd: Some(dir.0.display().to_string()),
        },
    );
    assert!(mutated);
    let sid2 = glyph_wm::SurfaceId(ok(&r2)["surface_id"].as_u64().unwrap());
    let Some(crate::providers::HostProvider::Terminal(term2)) = app.providers.get(&sid2) else {
        panic!("expected terminal provider");
    };
    assert_eq!(
        term2.spawn_options().and_then(|o| o.cwd.as_deref()),
        Some(dir.0.to_string_lossy().as_ref())
    );
    let ws_id = app.wm.active_workspace().unwrap();
    let cols_after_v = app.wm.workspaces[&ws_id]
        .layout
        .save_state()
        .expect("strip layout state");
    assert_eq!(cols_after_v["columns"].as_array().unwrap().len(), 2);

    // Horizontal split -> stacked in same column.
    let (r3, _) = send(
        &mut app,
        ControlCommand::SpawnTerminal {
            title: Some("below".to_owned()),
            command: None,
            split: Some(SplitDir::Horizontal),
            cwd: None,
        },
    );
    ok(&r3);
    let cols_after_h = app.wm.workspaces[&ws_id]
        .layout
        .save_state()
        .expect("strip layout state");
    let columns = cols_after_h["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 2);
    assert_eq!(columns[1]["panes"].as_array().unwrap().len(), 2);
    assert_ne!(base_win.0, ok(&r2)["window_id"].as_u64().unwrap());
}

#[test]
fn patch_debug_overlay_preserves_unspecified_flags_and_reset_clears() {
    let dir = private_dir("ctl-debug-patch");
    let mut app = test_app(&dir.0);

    let (r1, m1) = send(
        &mut app,
        ControlCommand::PatchDebugOverlay {
            patch: DebugOverlayPatch {
                perf_hud: Some(true),
                ..DebugOverlayPatch::default()
            },
        },
    );
    assert!(m1 && ok(&r1)["flags"]["perf_hud"] == true);

    let (r2, m2) = send(
        &mut app,
        ControlCommand::PatchDebugOverlay {
            patch: DebugOverlayPatch {
                clip_boxes: Some(true),
                ..DebugOverlayPatch::default()
            },
        },
    );
    assert!(m2);
    assert_eq!(ok(&r2)["flags"]["perf_hud"], true);
    assert_eq!(ok(&r2)["flags"]["clip_boxes"], true);

    let (r3, _) = send(
        &mut app,
        ControlCommand::PatchDebugOverlay {
            patch: DebugOverlayPatch {
                reset: true,
                overdraw: Some(true),
                ..DebugOverlayPatch::default()
            },
        },
    );
    assert_eq!(ok(&r3)["flags"]["perf_hud"], false);
    assert_eq!(ok(&r3)["flags"]["clip_boxes"], false);
    assert_eq!(ok(&r3)["flags"]["overdraw"], true);
}

#[test]
fn attach_terminal_opens_hidden_focuses_open_and_rejects_unknown() {
    use term_session::{NsState, Snapshot, TermInfo};

    let dir = private_dir("ctl-attach");
    let mut app = test_app(&dir.0);
    let local = app.terms.local.clone();
    let mut snap = Snapshot::default();
    let hidden_term: TermInfo = serde_json::from_value(serde_json::json!({
        "id": "hidden-1",
        "handle": 1,
        "pid": 1234,
        "argv": ["/bin/sh"],
        "cwd": "/tmp",
        "cols": 80,
        "rows": 24,
        "title": "shell",
        "alt": false,
        "seq": 0,
        "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .expect("term info");
    snap.namespaces
        .insert(local.clone(), NsState::Live(vec![hidden_term]));
    app.terms.set_snapshot_for_test(snap);

    // Attach hidden terminal by bare id -> opens window.
    let (r1, m1) = send(
        &mut app,
        ControlCommand::AttachTerminal {
            group: None,
            host: None,
            id: "hidden-1".to_owned(),
        },
    );
    assert!(m1);
    assert_eq!(ok(&r1)["already_open"], false);
    let wid = ok(&r1)["window_id"].as_u64().unwrap();

    // Attaching again focuses the already-open window without opening a duplicate.
    let (r2, _) = send(
        &mut app,
        ControlCommand::AttachTerminal {
            group: None,
            host: None,
            id: "hidden-1".to_owned(),
        },
    );
    assert_eq!(ok(&r2)["already_open"], true);
    assert_eq!(ok(&r2)["window_id"].as_u64().unwrap(), wid);
    assert_eq!(app.wm.windows.len(), 1);

    // Unknown id returns error.
    let (r3, _) = send(
        &mut app,
        ControlCommand::AttachTerminal {
            group: None,
            host: None,
            id: "nope".to_owned(),
        },
    );
    assert!(!r3.ok);
}

#[test]
fn reset_camera_save_state_palette_and_guide_window_commands_work() {
    let dir = private_dir("ctl-host-cmds");
    let mut app = test_app(&dir.0);

    let (r_cam, m_cam) = send(&mut app, ControlCommand::ResetCamera);
    assert!(m_cam && ok(&r_cam)["reset"] == true);

    let (r_save, m_save) = send(&mut app, ControlCommand::SaveState);
    assert!(m_save && ok(&r_save)["saved"] == true);
    assert!(dir.0.join("state.json").exists());

    // Toggle palette open with prefix, then close with None.
    let (r_pal1, m_pal1) = send(
        &mut app,
        ControlCommand::TogglePalette {
            prefix: Some("repo ".to_owned()),
        },
    );
    assert!(m_pal1 && ok(&r_pal1)["open"] == true && ok(&r_pal1)["query"] == "repo ");
    let (r_pal2, _) = send(&mut app, ControlCommand::TogglePalette { prefix: None });
    assert_eq!(ok(&r_pal2)["open"], false);

    // Guide window open closes palette, updates GuideWindow + SurfaceTree, rejects unknown sections, and closes cleanly.
    let _ = send(
        &mut app,
        ControlCommand::TogglePalette {
            prefix: Some("x".to_owned()),
        },
    );
    assert!(app.palette.is_open());
    let (r_guide, m_guide) = send(
        &mut app,
        ControlCommand::SetGuideWindow {
            open: true,
            section: Some("CLI, Agents & Tour".to_owned()),
        },
    );
    assert!(m_guide);
    assert_eq!(ok(&r_guide)["open"], true);
    assert_eq!(ok(&r_guide)["section"], "cli-agents-tour");
    assert!(app.guide.is_open());
    assert_eq!(app.guide.active_section_id(), Some("cli-agents-tour"));
    assert!(!app.palette.is_open());

    let (r_tree, _) = send(&mut app, ControlCommand::SurfaceTree);
    let layers = ok(&r_tree)["outputs"][0]["hud_layers"]
        .as_array()
        .expect("hud_layers array");
    let guide_layer = layers
        .iter()
        .find(|l| l["kind"] == "guide")
        .expect("guide layer present in SurfaceTree");
    assert_eq!(guide_layer["section"], "cli-agents-tour");

    // Re-opening without a section keeps the current section and requests redraw.
    let (r_guide_no_sec, m_no_sec) = send(
        &mut app,
        ControlCommand::SetGuideWindow {
            open: true,
            section: None,
        },
    );
    assert!(m_no_sec);
    assert_eq!(ok(&r_guide_no_sec)["open"], true);
    assert_eq!(ok(&r_guide_no_sec)["section"], "cli-agents-tour");

    // Unknown section returns an error without mutating or closing the open guide.
    let (r_bad, m_bad) = send(
        &mut app,
        ControlCommand::SetGuideWindow {
            open: true,
            section: Some("does-not-exist".to_owned()),
        },
    );
    assert!(!r_bad.ok && !m_bad);
    assert!(r_bad
        .error
        .as_deref()
        .is_some_and(|e| e.contains("unknown guide section")));
    assert!(app.guide.is_open());
    assert_eq!(app.guide.active_section_id(), Some("cli-agents-tour"));

    // Closing hides the guide, requests redraw, and removes it from SurfaceTree.
    let (r_close, m_close) = send(
        &mut app,
        ControlCommand::SetGuideWindow {
            open: false,
            section: None,
        },
    );
    assert!(m_close && ok(&r_close)["open"] == false);
    assert!(!app.guide.is_open());
    let (r_tree2, _) = send(&mut app, ControlCommand::SurfaceTree);
    let layers2 = ok(&r_tree2)["outputs"][0]["hud_layers"]
        .as_array()
        .expect("hud_layers array");
    assert!(!layers2.iter().any(|l| l["kind"] == "guide"));

    // File Viewer modal opens local Markdown & source files, reports `kind: "viewer"` in SurfaceTree,
    // yields Settings focus, rejects missing/binary files cleanly, and closes cleanly.
    let md_file = dir.0.join("notes.md");
    std::fs::write(&md_file, "# Hello\n\nBody text.\n").expect("write notes.md");
    let rs_file = dir.0.join("sample.rs");
    std::fs::write(&rs_file, "fn a() {}\nfn b() {}\nfn c() {}\n").expect("write sample.rs");
    let bin_file = dir.0.join("data.bin");
    std::fs::write(&bin_file, b"hello\0world").expect("write data.bin");

    let (r_view, m_view) = send(
        &mut app,
        ControlCommand::SetFileViewer {
            open: true,
            path: Some(rs_file.display().to_string()),
            line: Some(2),
        },
    );
    assert!(m_view && r_view.ok);
    assert_eq!(ok(&r_view)["open"], true);
    assert_eq!(ok(&r_view)["mode"], "plain_text");
    assert_eq!(ok(&r_view)["line"], 2);
    assert!(app.viewer.is_open());

    let (r_tree_v, _) = send(&mut app, ControlCommand::SurfaceTree);
    let layers_v = ok(&r_tree_v)["outputs"][0]["hud_layers"]
        .as_array()
        .expect("hud_layers array");
    let viewer_layer = layers_v
        .iter()
        .find(|l| l["kind"] == "viewer")
        .expect("viewer layer present in SurfaceTree");
    assert_eq!(viewer_layer["mode"], "plain_text");
    assert_eq!(viewer_layer["line"], 2);

    // Binary file returns an error without closing the currently open file.
    let (r_bin, m_bin) = send(
        &mut app,
        ControlCommand::SetFileViewer {
            open: true,
            path: Some(bin_file.display().to_string()),
            line: None,
        },
    );
    assert!(!r_bin.ok && !m_bin);
    assert!(app.viewer.is_open());

    // Markdown file switches cleanly to markdown mode.
    let (r_md, m_md) = send(
        &mut app,
        ControlCommand::SetFileViewer {
            open: true,
            path: Some(md_file.display().to_string()),
            line: None,
        },
    );
    assert!(m_md && r_md.ok);
    assert_eq!(ok(&r_md)["mode"], "markdown");

    // Closing removes the viewer layer from SurfaceTree.
    let (r_vclose, m_vclose) = send(
        &mut app,
        ControlCommand::SetFileViewer {
            open: false,
            path: None,
            line: None,
        },
    );
    assert!(m_vclose && ok(&r_vclose)["open"] == false);
    assert!(!app.viewer.is_open());
    let (r_tree_v2, _) = send(&mut app, ControlCommand::SurfaceTree);
    let layers_v2 = ok(&r_tree_v2)["outputs"][0]["hud_layers"]
        .as_array()
        .expect("hud_layers array");
    assert!(!layers_v2.iter().any(|l| l["kind"] == "viewer"));
}

#[cfg(unix)]
#[test]
fn press_template_emits_template_clicked_for_buttons_and_removes_on_close() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use glyph_port::encode_line;

    let dir = private_dir("ctl-tpl-click");
    let sock = dir.0.join("control.sock");
    let mut app = test_app(&dir.0);
    app.opts.control_socket = Some(sock.clone());
    app.bind_control_server();

    // Subscribe to WmEvents over the real ControlServer.
    let mut stream = UnixStream::connect(&sock).expect("connect control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let sub_req = ControlRequest {
        id: 1,
        command: ControlCommand::SubscribeEvents,
    };
    stream
        .write_all(encode_line(&sub_req).unwrap().as_bytes())
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut ack = String::new();
    reader.read_line(&mut ack).unwrap();
    assert!(ack.contains("\"ok\":true"), "{ack}");

    // Install a card matching the exact `stagectl tour` Tier-3a template schema.
    let tour_card = serde_json::json!({
        "id": "stage-tour",
        "title": "Stage Interactive Tour",
        "anchor": "top_right",
        "offset": [16.0, 48.0],
        "width": { "Fixed": 424.0 },
        "root": {
            "kind": "box",
            "id": "tour_card",
            "flow": "Column",
            "width": { "Fixed": 424.0 },
            "padding": { "top": 12.0, "right": 14.0, "bottom": 12.0, "left": 14.0 },
            "gap": 8.0,
            "bg": "$theme.bg_panel",
            "border": "$theme.border_focused",
            "border_width": 1.5,
            "radius": 10.0,
            "children": [
                {
                    "kind": "bar",
                    "id": "tour_progress",
                    "value": "1",
                    "max": "6",
                    "width": 392.0,
                    "height": 4.0,
                    "fill": "$theme.accent",
                    "track": "$theme.bg_raised",
                    "radius": 2.0
                },
                {
                    "kind": "box",
                    "id": "tour_btn_next",
                    "hit_id": "tour:next",
                    "children": [
                        { "kind": "text", "text": "[Next]", "color": "$theme.text_primary", "font_px": 11.0 }
                    ]
                },
                {
                    "kind": "box",
                    "id": "tour_btn_close",
                    "hit_id": "close_template:stage-tour",
                    "children": [
                        { "kind": "text", "text": "[Close]", "color": "$theme.text_muted", "font_px": 11.0 }
                    ]
                }
            ]
        }
    });
    let (resp, _) = send(
        &mut app,
        ControlCommand::UpsertTemplate {
            template: tour_card,
        },
    );
    ok(&resp);
    let mut ev_line = String::new();
    reader.read_line(&mut ev_line).unwrap();
    let ev: WmEvent = serde_json::from_str(ev_line.trim()).unwrap();
    assert_eq!(
        ev,
        WmEvent::TemplateUpdated {
            id: "stage-tour".to_owned(),
            active: true,
        }
    );

    // Clicking a non-close button emits WmEvent::TemplateClicked and keeps the template alive.
    app.press_template("stage-tour", "tour:next");
    ev_line.clear();
    reader.read_line(&mut ev_line).unwrap();
    let ev: WmEvent = serde_json::from_str(ev_line.trim()).unwrap();
    assert_eq!(
        ev,
        WmEvent::TemplateClicked {
            id: "stage-tour".to_owned(),
            hit_id: "tour:next".to_owned(),
        }
    );
    assert!(app.templates.contains_key("stage-tour"));

    // Clicking close removes the template and emits TemplateUpdated { active: false }.
    app.press_template("stage-tour", "close_template:stage-tour");
    ev_line.clear();
    reader.read_line(&mut ev_line).unwrap();
    let ev: WmEvent = serde_json::from_str(ev_line.trim()).unwrap();
    assert_eq!(
        ev,
        WmEvent::TemplateUpdated {
            id: "stage-tour".to_owned(),
            active: false,
        }
    );
    assert!(!app.templates.contains_key("stage-tour"));
}

#[test]
fn empty_viewport_cue_shows_on_empty_grid_viewport_and_vanishes_when_populated() {
    use glyph_wm::{Direction, SurfaceId, WindowSpec};

    let dir = private_dir("empty-cue");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out);

    // Populate viewport (0, 0) -> cue must NOT appear.
    let _w1 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(901), "term-1", "term"))
        .expect("open w1");
    let built_pop = app.build_hud_for_output(out);
    assert!(
        !built_pop
            .iter()
            .any(|(lid, _, _)| *lid == app.empty_viewport_layer),
        "populated viewport must not show empty-viewport cue"
    );
    assert!(app.outputs[&out].empty_viewport_cue.is_none());

    // Step right onto the +1 empty viewport (grid 0, 1 -> displayed 1, 2).
    // With animations enabled, `step_animations` fades the boundary cue smoothly from 0.0 -> 1.0
    // and settles back to `false` (0 Hz idle).
    app.wm.dispatch(WmAction::FocusDir(Direction::Right));
    assert!(app.wm.active_viewport_is_empty());
    assert_eq!(app.wm.active_grid_pos(out), Some((0, 1)));
    app.live_config.anim.enabled = true;

    // Entry tick arms the fade at opacity 0.0 (ignoring any stale idle dt) and requests polling.
    assert!(app.step_animations(0.1));
    assert_eq!(app.outputs[&out].empty_cue_opacity, 0.0);
    let built_entry = app.build_hud_for_output(out);
    let (_, _, entry_dl) = built_entry
        .first()
        .expect("empty viewport cue layer present during fade-in");
    assert!(entry_dl.rects.is_empty() && entry_dl.texts.is_empty());
    assert!(entry_dl
        .hit_boxes
        .iter()
        .any(|h| h.id == glyph_ui::EMPTY_VIEWPORT_SPAWN_HIT_ID));

    // Mid-fade tick climbs strictly between 0.0 and 1.0.
    assert!(app.step_animations(0.05));
    let mid_op = app.outputs[&out].empty_cue_opacity;
    assert!(
        mid_op > 0.1 && mid_op < 0.9,
        "cue opacity should fade smoothly in mid-flight: {mid_op}"
    );

    // Stepping to completion settles cleanly at 1.0 and stops requesting animation frames.
    for _ in 0..80 {
        app.step_animations(0.016);
    }
    assert_eq!(app.outputs[&out].empty_cue_opacity, 1.0);
    assert!(
        !app.step_animations(0.016),
        "settled empty-viewport cue must not keep compositor polling"
    );

    let built_empty = app.build_hud_for_output(out);
    let (cue_lid, cue_rect, cue_dl) = built_empty
        .first()
        .expect("empty viewport cue pushed at lowest HUD z-order");
    assert_eq!(*cue_lid, app.empty_viewport_layer);
    assert_eq!(*cue_rect, app.wm.working_area(out));
    assert!(
        !cue_dl
            .texts
            .iter()
            .any(|t| t.text.to_ascii_lowercase().contains("empty viewport")),
        "empty-viewport cue must not display 'Empty viewport' text"
    );
    assert!(cue_dl.texts.iter().any(|t| t.text == "1, 2"));
    assert!(cue_dl.texts.iter().any(|t| t.text.contains("for terminal")));
    assert!(cue_dl.texts.iter().any(|t| t.text == "+ Terminal"));
    let pad = app.wm.pad.round();
    assert!(
        !cue_dl
            .rects
            .iter()
            .any(|r| (r.rect[1] - pad).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1),
        "2D cue must omit duplicate dashed border when the world-space empty slot draws it"
    );
    let world_slots = app.collect_world_empty_slots(out, None);
    let la = app.wm.layout_area(out);
    assert_eq!(world_slots.len(), 1);
    assert!((world_slots[0].size.0 - (la.width - 2.0 * app.wm.pad)).abs() < 0.5);
    assert!((world_slots[0].size.1 - (la.height - 2.0 * app.wm.pad)).abs() < 0.5);
    assert!(cue_dl
        .hit_boxes
        .iter()
        .any(|h| h.id == glyph_ui::EMPTY_VIEWPORT_SPAWN_HIT_ID));
    assert!(!app.is_wm_hud_hit_layer(app.empty_viewport_layer));

    // Overview suppresses the 2D cue and resets fade state, while world-space empty slots stay
    // visible in zoomed-out Overview.
    app.wm.dispatch(WmAction::ToggleOverview);
    let _ = app.step_animations(0.016);
    assert_eq!(app.outputs[&out].empty_cue_opacity, 0.0);
    let built_ov = app.build_hud_for_output(out);
    assert!(!built_ov
        .iter()
        .any(|(lid, _, _)| *lid == app.empty_viewport_layer));
    let ov_slots = app.collect_world_empty_slots(out, None);
    assert!(
        !ov_slots.is_empty() && ov_slots.iter().all(|s| s.zoomed_out),
        "Overview must still render world-space empty slots"
    );
    app.wm.dispatch(WmAction::ToggleOverview);

    // With animations disabled, cue snaps immediately to 1.0 without polling.
    app.live_config.anim.enabled = false;
    assert!(!app.step_animations(0.016));
    assert_eq!(app.outputs[&out].empty_cue_opacity, 1.0);

    // Opening a window on the empty viewport makes the cue vanish immediately.
    let _w2 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(902), "term-2", "term"))
        .expect("open w2");
    let _ = app.step_animations(0.016);
    assert_eq!(app.outputs[&out].empty_cue_opacity, 0.0);
    let built_after = app.build_hud_for_output(out);
    assert!(!built_after
        .iter()
        .any(|(lid, _, _)| *lid == app.empty_viewport_layer));
}

#[test]
fn sidebar_toggle_and_width_resize_immediately_reflow_tiled_panes_and_configure_windows() {
    use glyph_wm::{SurfaceId, WindowSpec, WmEffect};

    let dir = private_dir("sidebar-reflow");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out);

    let w1 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(911), "term-a", "term"))
        .expect("open w1");
    let w2 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(912), "term-b", "term"))
        .expect("open w2");
    let _ = app.wm.drain_effects();

    // Expanded sidebar (default 240px on left) -> w1 + w2 fill 100% of remaining working_area.
    let wa_open = app.wm.working_area(out);
    assert!(wa_open.x >= 239.0);
    let span_open =
        (app.wm.windows[&w2].local_rect.right() - app.wm.windows[&w1].local_rect.x).abs();
    assert!(
        (span_open - (wa_open.width - 2.0 * app.wm.pad)).abs() < 2.0,
        "2 panes must fill 100% beside sidebar: span={span_open} wa={wa_open:?}"
    );
    let w1_open = app.wm.windows[&w1].bounds.width;

    // Collapse sidebar (`Super+B`) -> working_area expands to full width & both panes reconfigure.
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    app.sync_dock_layers_all();
    let wa_closed = app.wm.working_area(out);
    assert!(wa_closed.x.abs() < 0.5 && wa_closed.width > wa_open.width + 200.0);
    assert!(app.wm.windows[&w1].bounds.width > w1_open + 90.0);
    let fx_closed = app.wm.drain_effects();
    let configured_ids: Vec<_> = fx_closed
        .iter()
        .filter_map(|e| match e {
            WmEffect::ConfigureWindow { window, .. } => Some(*window),
            _ => None,
        })
        .collect();
    assert!(configured_ids.contains(&w1) && configured_ids.contains(&w2));

    // Re-expand sidebar and widen dock to 340px -> working_area shrinks & both panes reflow cleanly.
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    let mut cfg = app.dock_config_for(out).clone();
    cfg.width = 340.0;
    app.dock_for_mut(out).unwrap().set_config(cfg);
    app.sync_dock_layers_all();
    let wa_wide = app.wm.working_area(out);
    assert!((wa_wide.x - 340.0).abs() < 1.0);
    let span_wide =
        (app.wm.windows[&w2].local_rect.right() - app.wm.windows[&w1].local_rect.x).abs();
    assert!(
        (span_wide - (wa_wide.width - 2.0 * app.wm.pad)).abs() < 2.0,
        "2 panes must reflow to 100% beside widened sidebar: span={span_wide} wa={wa_wide:?}"
    );
    let fx_wide = app.wm.drain_effects();
    assert!(fx_wide
        .iter()
        .any(|e| matches!(e, WmEffect::ConfigureWindow { window, .. } if *window == w1)));
    assert!(fx_wide
        .iter()
        .any(|e| matches!(e, WmEffect::ConfigureWindow { window, .. } if *window == w2)));
}

#[test]
fn sidebar_toggle_in_overview_and_3d_freezes_panes_and_minimap_then_reflows_in_2d() {
    use glyph_wm::{CameraProjection, SurfaceId, WindowSpec, WmEffect};

    let dir = private_dir("sidebar-overview-3d-freeze");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out);

    // Start with sidebar collapsed so panes fill full 1280px width.
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    app.sync_dock_layers_all();
    let w1 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(921), "term-1", "term"))
        .expect("open w1");
    let w2 = app
        .wm
        .open_window(WindowSpec::new(SurfaceId(922), "term-2", "term"))
        .expect("open w2");
    let _ = app.wm.drain_effects();

    let la_closed = app.wm.layout_area(out);
    assert_eq!(la_closed, app.wm.working_area(out));
    let w1_bounds_closed = app.wm.windows[&w1].bounds;
    let w2_bounds_closed = app.wm.windows[&w2].bounds;

    // Enter Overview (`Mod+O`) -> opening & widening the sidebar must keep panes frozen and emit
    // ZERO ConfigureWindow effects while updating live working_area (and preserving layout_area).
    app.wm.dispatch(WmAction::ToggleOverview);
    let _ = app.wm.drain_effects();
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    let mut cfg = app.dock_config_for(out).clone();
    cfg.width = 300.0;
    app.dock_for_mut(out).unwrap().set_config(cfg);
    app.sync_dock_layers_all();

    let fx_ov = app.wm.drain_effects();
    assert!(
        !fx_ov
            .iter()
            .any(|e| matches!(e, WmEffect::ConfigureWindow { .. })),
        "sidebar open in Overview must not send ConfigureWindow to tiled panes"
    );
    assert!(
        fx_ov
            .iter()
            .any(|e| matches!(e, WmEffect::WorkingAreaChanged { output, .. } if *output == out)),
        "sidebar open in Overview must emit WorkingAreaChanged for camera translation"
    );
    assert_eq!(app.wm.windows[&w1].bounds, w1_bounds_closed);
    assert_eq!(app.wm.windows[&w2].bounds, w2_bounds_closed);
    assert_eq!(app.wm.layout_area(out), la_closed);
    assert!((app.wm.working_area(out).x - 300.0).abs() < 1.0);

    // Minimap strip track uses pinned `layout_area.width`, and SurfaceTree reports both areas.
    let minimap = app.minimap_model(&app.wm.outputs[&out]);
    assert!(
        (minimap.workspaces[0].view_width - la_closed.width).abs() < 1.0,
        "minimap view_width should track pinned layout_area in Overview"
    );
    let (r_tree, _) = send(&mut app, ControlCommand::SurfaceTree);
    let out_json = &ok(&r_tree)["outputs"][0];
    assert_eq!(out_json["working_area"][0].as_f64(), Some(300.0));
    assert_eq!(out_json["layout_area"][0].as_f64(), Some(0.0));
    assert_eq!(
        out_json["layout_area"][2].as_f64(),
        Some(f64::from(la_closed.width))
    );

    // Transition Overview -> 3D Perspective without returning to 2D: layout remains pinned; closing
    // sidebar in 3D still emits ZERO ConfigureWindow effects and leaves bounds untouched.
    app.wm
        .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    app.wm.dispatch(WmAction::ToggleOverview);
    let _ = app.wm.drain_effects();
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    app.sync_dock_layers_all();
    let fx_3d = app.wm.drain_effects();
    assert!(
        !fx_3d
            .iter()
            .any(|e| matches!(e, WmEffect::ConfigureWindow { .. })),
        "sidebar close in 3D must not send ConfigureWindow"
    );
    assert_eq!(app.wm.windows[&w1].bounds, w1_bounds_closed);
    assert_eq!(app.wm.windows[&w2].bounds, w2_bounds_closed);

    // Re-open sidebar while still in 3D, then exit back to normal 2D Ortho -> immediate reflow!
    app.dock_for_mut(out).unwrap().toggle_collapsed();
    app.sync_dock_layers_all();
    let _ = app.wm.drain_effects();
    app.wm
        .dispatch(WmAction::SetProjection(CameraProjection::Ortho));
    let fx_2d = app.wm.drain_effects();
    assert!(fx_2d
        .iter()
        .any(|e| matches!(e, WmEffect::ConfigureWindow { window, .. } if *window == w1)));
    assert!(fx_2d
        .iter()
        .any(|e| matches!(e, WmEffect::ConfigureWindow { window, .. } if *window == w2)));
    assert_eq!(app.wm.layout_area(out), app.wm.working_area(out));
    assert!(
        app.wm.windows[&w1].bounds.width < w1_bounds_closed.width - 100.0,
        "exiting 3D with 300px sidebar must reflow panes cleanly to working_area"
    );
}

#[test]
fn spawn_modal_control_fleet_gating_group_plus_and_waiting_pane_dedup() {
    use crate::dock::{parse_dock_hit_action, DockAction};
    use crate::fleet_bridge::{FleetBridge, FleetHostInfo};
    use crate::fleet_spawn::{
        build_spawn_request_for_stage, AgentModelSelection, AgentSpawnRequest, RosterSnapshot,
    };
    use fleet_client::{RosterView, RosterViewEntry};
    use std::collections::BTreeMap;
    use term_session::{NsState, Snapshot, Target, TermInfo};

    let dir = private_dir("fspn-integration");
    let mut app = test_app(&dir.0);
    let out = *app.wm.outputs.keys().next().expect("output");
    app.install_output_hud_layers(out);
    app.live_config.anim.enabled = false;

    // 1. With fleet disabled (`FleetBridge::disabled`), sidebar & empty viewport gate `+Agent` off.
    let _ = app.step_animations(0.016);
    let hud_off = app.build_hud_for_output(out);
    let cue_off = hud_off
        .iter()
        .find(|(lid, _, _)| *lid == app.empty_viewport_layer)
        .expect("empty viewport cue present");
    assert!(!cue_off
        .2
        .hit_boxes
        .iter()
        .any(|hb| hb.id == glyph_ui::EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID));
    let dock_off = hud_off
        .iter()
        .find(|(lid, _, _)| *lid == app.outputs[&out].hud.dock)
        .expect("dock layer present");
    assert!(!dock_off
        .2
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "dock:spawn_agent"));

    // 2. Enable synthetic fleet with local + remote host + roster -> `+Agent` appears in dock &
    // empty viewport, and `SetSpawnModal` opens/switches Agent & Shell modes in SurfaceTree.
    app.fleet = FleetBridge::with_fixed_hosts(
        Some("workstation".into()),
        vec![
            FleetHostInfo {
                name: "workstation".into(),
                is_local: true,
                up: true,
                termd_namespaces: vec!["default".into(), "agents".into()],
            },
            FleetHostInfo {
                name: "laptop".into(),
                is_local: false,
                up: true,
                termd_namespaces: vec!["agents".into(), "work".into()],
            },
        ],
        Vec::new(),
    );
    let mut views = BTreeMap::new();
    views.insert(
        "workstation".to_owned(),
        RosterView {
            harnesses: vec!["claude".into()],
            entries: vec![RosterViewEntry {
                key: "claude/opus@high".into(),
                harness: "claude".into(),
                model: "opus".into(),
                effort: Some("high".into()),
                available: true,
                tasks: vec!["feature".into()],
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    app.fleet
        .set_roster_for_test(RosterSnapshot::from_roster_views(views));

    let hud_on = app.build_hud_for_output(out);
    let cue_on = hud_on
        .iter()
        .find(|(lid, _, _)| *lid == app.empty_viewport_layer)
        .expect("empty viewport cue");
    assert!(cue_on
        .2
        .hit_boxes
        .iter()
        .any(|hb| hb.id == glyph_ui::EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID));
    let dock_on = hud_on
        .iter()
        .find(|(lid, _, _)| *lid == app.outputs[&out].hud.dock)
        .expect("dock layer");
    assert!(dock_on
        .2
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "dock:spawn_agent"));

    // Verify dock group `+` hit ID parsing & local group spawn routing.
    assert_eq!(
        parse_dock_hit_action("dock:spawn_agent"),
        Some(DockAction::Host(
            crate::input::HostKeyCommand::OpenSpawnModal {
                mode: Some(glyph_ui::SpawnMode::Agent),
                host: None,
            }
        ))
    );
    assert_eq!(
        parse_dock_hit_action("dock:spawn_group:work@laptop"),
        Some(DockAction::Host(
            crate::input::HostKeyCommand::SpawnInGroup("work@laptop".into())
        ))
    );

    // Open Spawn Modal via ControlCommand::SetSpawnModal (Agent mode, then Shell mode on laptop).
    let (r_open, _) = send(
        &mut app,
        ControlCommand::SetSpawnModal {
            open: true,
            mode: Some("agent".into()),
            host: None,
        },
    );
    assert_eq!(ok(&r_open)["open"], true);
    assert_eq!(ok(&r_open)["mode"], "agent");
    assert_eq!(ok(&r_open)["host"], "workstation");
    assert!(app.spawn_modal.is_open());

    let (r_tree, _) = send(&mut app, ControlCommand::SurfaceTree);
    let layers = ok(&r_tree)["outputs"][0]["hud_layers"]
        .as_array()
        .expect("hud_layers");
    let modal_layer = layers
        .iter()
        .find(|l| l["kind"] == "spawn_modal")
        .expect("spawn_modal layer in SurfaceTree");
    assert_eq!(modal_layer["mode"], "agent");
    assert!(!app.is_wm_hud_hit_layer(app.spawn_modal_layer));

    // Invalid mode rejected cleanly without crashing.
    let (r_bad, _) = send(
        &mut app,
        ControlCommand::SetSpawnModal {
            open: true,
            mode: Some("bogus".into()),
            host: None,
        },
    );
    assert!(!r_bad.ok);

    // Close modal cleanly.
    let (r_close, _) = send(
        &mut app,
        ControlCommand::SetSpawnModal {
            open: false,
            mode: None,
            host: None,
        },
    );
    assert_eq!(ok(&r_close)["open"], false);
    assert!(!app.spawn_modal.is_open());

    // 3. Waiting-pane persistence & deduplication: when `agents` namespace is ALREADY `Live`
    // (without `agent-helper-1` yet), opening a waiting pane protected by `pending_agent_spawns`
    // must NOT be dropped by `terminal_plan::plan()`, and re-requesting the same agent focuses
    // the existing pane instead of opening a duplicate!
    let agents_target = Target::namespace("agents");
    let mut snap = Snapshot {
        version: 10,
        ..Snapshot::default()
    };
    let other_info: TermInfo = serde_json::from_value(serde_json::json!({
        "id": "agent-other", "handle": 1, "pid": 2, "argv": [], "cwd": "/tmp", "cols": 80, "rows": 24,
        "title": "other", "alt": false, "seq": 0, "created_at": 0,
        "subscribers": { "own": 0, "attach": 0, "watch": 0 }
    }))
    .unwrap();
    snap.namespaces
        .insert(agents_target.clone(), NsState::Live(vec![other_info]));
    app.terms.set_snapshot_for_test(snap);

    let (w_wait, sid_wait) = app
        .open_terminal_window(
            agents_target.clone(),
            "agent-helper-1".into(),
            Some("helper-1".into()),
            "Spawning helper-1 on workstation...",
            glyph_wm::SplitPlacement::Default,
            true,
        )
        .expect("open waiting agent pane");
    app.terms.pending_agent_spawns.insert(sid_wait);

    // Run `terminal_plan::plan` directly against the live `agents` snapshot -> ZERO Step::Drop!
    let views = vec![crate::terminal_plan::WindowView {
        surface: sid_wait,
        target: &agents_target,
        id: "agent-helper-1",
        live: false,
        waiting_why: Some("Spawning helper-1 on workstation..."),
        in_flight: app.terms.pending_agent_spawns.contains(&sid_wait),
        tried_at: None,
        unborn: false,
        live_since: Some(10),
    }];
    let mut boot = None;
    let steps = crate::terminal_plan::plan(
        app.terms.snapshot(),
        &app.terms.local,
        &views,
        &mut boot,
        None,
    );
    assert!(
        !steps.iter().any(
            |s| matches!(s, crate::terminal_plan::Step::Drop { surface } if *surface == sid_wait)
        ),
        "pending agent spawn pane must not be dropped while agents namespace is live: {steps:?}"
    );

    // Calling `spawn_fleet_agent_into_viewport` for the same agent deduplicates to the open pane!
    let roster = app.fleet.roster();
    let built = build_spawn_request_for_stage(
        &AgentSpawnRequest {
            name: "helper-1".into(),
            host: Some("workstation".into()),
            is_local: true,
            selection: AgentModelSelection::Pick("feature".into()),
            cwd: None,
            trust_workspace: true,
            skip_permissions: true,
        },
        &roster,
    )
    .unwrap();
    let count_before = app.wm.windows.len();
    app.spawn_fleet_agent_into_viewport(built);
    assert_eq!(app.wm.windows.len(), count_before);
    assert_eq!(app.wm.focused_window(), Some(w_wait));

    // 4. `handle_agent_spawn_reply` covers Ok(idle), Ok(waiting/sign-in), Err, and closed pane.
    let pending_for = |sid, name: &str| crate::fleet_spawn::PendingAgentSpawn {
        surface_id: Some(sid),
        target: Some(agents_target.clone()),
        term_id: format!("agent-{name}"),
        name: name.to_owned(),
        host_label: "workstation".to_owned(),
    };

    // 4a. Ok(idle) -> clears pending, attaches terminal, updates wait text to "attaching".
    app.handle_agent_spawn_reply(
        pending_for(sid_wait, "helper-1"),
        &fleet_client::Reply {
            ticket: 1,
            result: Ok(r#"{"name":"helper-1","host":"workstation","status":"idle"}"#.into()),
        },
    );
    assert!(!app.terms.pending_agent_spawns.contains(&sid_wait));
    assert!(!app.terms.failed_agent_spawns.contains(&sid_wait));
    assert!(app.terms.requests.values().any(|&s| s == sid_wait));

    // 4b. Ok(waiting) -> attaches terminal AND records prompt/sign-in warn notice.
    let (_, sid_prompt) = app
        .open_terminal_window(
            agents_target.clone(),
            "agent-helper-2".into(),
            Some("helper-2".into()),
            "Spawning helper-2...",
            glyph_wm::SplitPlacement::Default,
            false,
        )
        .expect("open prompt pane");
    app.terms.pending_agent_spawns.insert(sid_prompt);
    app.handle_agent_spawn_reply(
        pending_for(sid_prompt, "helper-2"),
        &fleet_client::Reply {
            ticket: 2,
            result: Ok(r#"{"name":"helper-2","host":"workstation","status":"waiting"}"#.into()),
        },
    );
    assert!(!app.terms.pending_agent_spawns.contains(&sid_prompt));
    assert!(app.terms.requests.values().any(|&s| s == sid_prompt));
    let (pill, _) = app.status_bar_notice().expect("prompt notice");
    assert!(pill.contains("prompt needed"), "{pill}");

    // 4c. Err -> marks failed_agent_spawns and records error notice.
    let (_, sid_err) = app
        .open_terminal_window(
            agents_target.clone(),
            "agent-helper-3".into(),
            Some("helper-3".into()),
            "Spawning helper-3...",
            glyph_wm::SplitPlacement::Default,
            false,
        )
        .expect("open err pane");
    app.terms.pending_agent_spawns.insert(sid_err);
    app.handle_agent_spawn_reply(
        pending_for(sid_err, "helper-3"),
        &fleet_client::Reply {
            ticket: 3,
            result: Err("agent already exists".into()),
        },
    );
    assert!(!app.terms.pending_agent_spawns.contains(&sid_err));
    assert!(app.terms.failed_agent_spawns.contains(&sid_err));

    // 4d. Closed pane meanwhile -> clean no-op without panic or stale attach request.
    let bogus_sid = glyph_wm::SurfaceId(999_999);
    let reqs_before = app.terms.requests.len();
    app.handle_agent_spawn_reply(
        pending_for(bogus_sid, "gone-1"),
        &fleet_client::Reply {
            ticket: 4,
            result: Ok(r#"{"name":"gone-1","host":"workstation","status":"idle"}"#.into()),
        },
    );
    assert_eq!(app.terms.requests.len(), reqs_before);
}

#[test]
fn stagectl_zoom_and_surface_tree_expose_terminal_viewer_and_guide_font_sizes() {
    use crate::app::terminals::group_key;
    use glyph_port::{ContentZoomOp, ContentZoomTarget};
    use glyph_ui::links::{LinkOrigin, LoadedViewerFile};
    use glyph_ui::DocumentMode;

    let dir = private_dir("zoom-ctrl");
    let mut app = test_app(&dir.0);
    app.booted = true;
    let (_out, _ws) = app.wm.add_output("out-1", (1280.0, 800.0), 1.0);
    app.drain_wm_effects();

    let local = app.terms.local.clone();
    let (win_a, _sid_a) = app
        .open_terminal_window(
            local.clone(),
            "t-ctrl".into(),
            Some("zsh".into()),
            "ready",
            glyph_wm::SplitPlacement::Default,
            true,
        )
        .expect("open terminal");
    app.wm.dispatch(glyph_wm::WmAction::FocusWindow(win_a));
    app.drain_wm_effects();

    // 1. Read-only `zoom get` must NOT mark control turn as mutating!
    let (resp, mutated) = app.handle_control_request(&ControlRequest {
        id: 1,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Get,
            target: ContentZoomTarget::Focused,
        },
    });
    assert!(resp.ok, "get failed: {resp:?}");
    assert!(!mutated, "read-only zoom get must not mutate");
    let res = resp.result.unwrap();
    assert_eq!(res["kind"], "terminal");
    assert_eq!(res["window_id"], win_a.0);
    assert_eq!(res["font_px"], 20.0);
    assert_eq!(res["default_font_px"], 20.0);
    assert!(res["override_font_px"].is_null());
    assert_eq!(res["cell_size"], serde_json::json!([9.0, 20.0]));

    // 2. `zoom set 26 --window <id>` mutates, updates cell_size, and persists in pane_font_sizes.
    let (resp, mutated) = app.handle_control_request(&ControlRequest {
        id: 2,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Set { px: 26.0 },
            target: ContentZoomTarget::Window { window: win_a },
        },
    });
    assert!(resp.ok && mutated);
    let res = resp.result.unwrap();
    assert_eq!(res["font_px"], 26.0);
    assert_eq!(res["override_font_px"], 26.0);

    // 3. `zoom in --target <group>/<id>` steps up to 28px.
    let (resp, mutated) = app.handle_control_request(&ControlRequest {
        id: 3,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::In,
            target: ContentZoomTarget::Terminal {
                target: format!("{}/t-ctrl", group_key(&local)),
            },
        },
    });
    assert!(resp.ok && mutated);
    assert_eq!(resp.result.unwrap()["font_px"], 28.0);

    // 4. `zoom set 22 --viewer` and `zoom set 18 --guide` work and surface in `stagectl tree`.
    app.viewer.open_loaded(
        LoadedViewerFile {
            path: std::path::PathBuf::from("/tmp/doc.md"),
            title: "doc.md".into(),
            subtitle: "/tmp/doc.md".into(),
            mode: DocumentMode::Markdown,
            text: "# Doc\n\nBody.\n".into(),
        },
        LinkOrigin::Local,
        None,
        false,
    );
    app.guide.open();
    let (v_resp, _) = app.handle_control_request(&ControlRequest {
        id: 4,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Set { px: 22.0 },
            target: ContentZoomTarget::Viewer,
        },
    });
    assert!(v_resp.ok);
    assert_eq!(v_resp.result.unwrap()["font_px"], 22.0);
    let (g_resp, _) = app.handle_control_request(&ControlRequest {
        id: 5,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Set { px: 18.0 },
            target: ContentZoomTarget::Guide,
        },
    });
    assert!(g_resp.ok);
    assert_eq!(g_resp.result.unwrap()["font_px"], 18.0);

    let (tree_resp, tree_mutated) = app.handle_control_request(&ControlRequest {
        id: 6,
        command: ControlCommand::SurfaceTree,
    });
    assert!(tree_resp.ok && !tree_mutated);
    let tree = tree_resp.result.unwrap();
    let out0 = &tree["outputs"][0];
    let term_win = out0["workspaces"][0]["windows"][0]["terminal"].clone();
    assert_eq!(term_win["font_px"], 28.0);
    assert_eq!(term_win["font_px_override"], 28.0);
    assert_eq!(term_win["cell_size"][1], 28.0);

    let huds = out0["hud_layers"].as_array().expect("hud_layers array");
    let viewer_hud = huds
        .iter()
        .find(|h| h["kind"] == "viewer")
        .expect("viewer hud entry");
    assert_eq!(viewer_hud["font_px"], 22.0);
    assert_eq!(viewer_hud["font_px_override"], 22.0);
    assert_eq!(viewer_hud["text_scale"], 1.0);

    let guide_hud = huds
        .iter()
        .find(|h| h["kind"] == "guide")
        .expect("guide hud entry");
    assert_eq!(guide_hud["font_px"], 18.0);
    assert_eq!(guide_hud["font_px_override"], 18.0);
    assert_eq!(guide_hud["text_scale"], 1.0);

    // 5. Invalid non-positive / NaN px rejected cleanly.
    let (bad_resp, _) = app.handle_control_request(&ControlRequest {
        id: 7,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Set { px: -5.0 },
            target: ContentZoomTarget::Viewer,
        },
    });
    assert!(!bad_resp.ok);

    // 6. Reset clears override back to default cleanly.
    let (reset_resp, _) = app.handle_control_request(&ControlRequest {
        id: 8,
        command: ControlCommand::ZoomContent {
            op: ContentZoomOp::Reset,
            target: ContentZoomTarget::Window { window: win_a },
        },
    });
    assert!(reset_resp.ok);
    let reset_val = reset_resp.result.unwrap();
    assert_eq!(reset_val["font_px"], 20.0);
    assert!(reset_val["override_font_px"].is_null());
}
