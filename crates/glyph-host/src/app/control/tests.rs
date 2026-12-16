//! ControlPort commands that change state, answered by a `StageApp` with no windows, GPU,
//! termd or bus. Commands needing those are covered where they can run: `SpawnRepoScene`
//! (builds a repo scene of the working tree), `CaptureOutput`/`ReloadShader` success (GPU),
//! `SpawnApp` success (nested Wayland) and the graceful close of a live Wayland window.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_port::{
    ControlCommand, ControlRequest, ControlResponse, DebugOverlayFlags, ShaderSource,
    StageShaderKind,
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
    let opts = StageOptions {
        termd_ns: "control-test".to_owned(),
        state_path: Some(dir.join("state.json")),
        config_path: Some(dir.join("stage.json")),
        ..StageOptions::default()
    };
    let launcher = AppLauncher::with_dirs(dir.join("apps.json"), Vec::<PathBuf>::new());
    let mut app = StageApp::new(opts, wake, launcher);
    app.terms.local = Target::bus_stream(dir.join("no-bus.sock"), "nowhere", "control-test");
    app.wm.add_output("test", (1280.0, 800.0), 1.0);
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
    let (resp, mutated) = send(
        &mut app,
        ControlCommand::SpawnApp {
            argv: vec!["true".to_owned()],
            title: None,
        },
    );
    assert!(!resp.ok && !mutated);
    assert!(app.diagnostics.last_error().is_some());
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
