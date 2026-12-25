//! Unit tests for per-pane content zoom focus safety, Wayland pass-through, notice formatting,
//! and persistence across hide/reattach and Stage restarts.

use std::path::PathBuf;

use glyph_port::Modifiers;
use glyph_ui::links::{LinkOrigin, LoadedViewerFile};
use glyph_ui::DocumentMode;
use glyph_wayland::{ClientId, SurfaceKey};
use glyph_wm::{SplitPlacement, WmAction};

use super::zoom::format_terminal_zoom_notice;
use super::{ZoomAction, ZoomTargetKind};
use crate::app::control::tests::{private_dir, test_app};
use crate::app::terminals::term_zoom_key;
use crate::app::{GUIDE_ZOOM_KEY, VIEWER_ZOOM_KEY};
use crate::context_menu::{MenuTarget, TargetFacts};
use crate::fleet_spawn::RosterSnapshot;
use crate::providers::{HostProvider, WaylandSurfaceProvider};

#[test]
fn content_zoom_focus_safety_wayland_passthrough_notices_and_persistence() {
    // 1. Notice formatter preserves `px (cols×rows)` suffix within 28-char pill budget.
    let (short_pill, short_full) = format_terminal_zoom_notice("zsh", 24.0, 82, 28, false);
    assert_eq!(short_pill, "Terminal zsh: 24px (82×28)");
    assert_eq!(short_full, "Terminal zsh: 24px (82×28)");
    assert!(short_pill.chars().count() <= 28);

    let (long_pill, long_full) =
        format_terminal_zoom_notice("very-long-workspace-terminal-title", 24.0, 82, 28, false);
    assert!(
        long_pill.chars().count() <= 28,
        "pill too long: {long_pill}"
    );
    assert!(
        long_pill.ends_with(": 24px (82×28)"),
        "size & grid suffix must never be clipped: {long_pill}"
    );
    assert!(long_full.contains("very-long-workspace-terminal-title"));

    let dir = private_dir("zoom-focus-persist");
    let mut app = test_app(&dir.0);
    app.booted = true;
    let (out_id, _ws) = app.wm.add_output("out-1", (1280.0, 800.0), 1.0);
    app.drain_wm_effects();

    let local_target = app.terms.local.clone();
    let (win_a, sid_a) = app
        .open_terminal_window(
            local_target.clone(),
            "term-a".into(),
            Some("zsh".into()),
            "ready",
            SplitPlacement::Default,
            true,
        )
        .expect("open term-a");
    let (_win_b, sid_b) = app
        .open_terminal_window(
            local_target.clone(),
            "term-b".into(),
            Some("bash".into()),
            "ready",
            SplitPlacement::Default,
            false,
        )
        .expect("open term-b");
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();

    // 2. Focus safety: blocking chrome modals NEVER silently zoom a background terminal.
    app.settings.open();
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.settings.close();

    app.palette.open();
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.palette.close();

    let roster = RosterSnapshot::default();
    app.spawn_modal.open(
        glyph_ui::SpawnMode::Agent,
        None,
        Vec::new(),
        &roster,
        false,
        None,
        "~".into(),
        Vec::new(),
        "default".into(),
        "agent-1".into(),
    );
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.spawn_modal.close();

    app.context_menu.open(
        out_id,
        (40.0, 40.0),
        MenuTarget::Window(win_a),
        &TargetFacts {
            title: "zsh".into(),
            window: Some(win_a),
            focused: true,
            terminal_window: true,
            terminal: true,
            ..TargetFacts::default()
        },
    );
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.close_context_menu();

    // Overview mode -> no-op, terminal stays at 20px.
    app.wm.dispatch(WmAction::ToggleOverview);
    app.drain_wm_effects();
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.wm.dispatch(WmAction::ToggleOverview);
    app.drain_wm_effects();

    // 3. Focused terminal zoom: updates override, cell_size, notice, and pane_font_sizes.
    let res = app
        .dispatch_content_zoom(ZoomAction::Set(26.0))
        .expect("zoom focused term-a");
    assert_eq!(res.kind, ZoomTargetKind::Terminal);
    assert_eq!(res.kind.as_str(), "terminal");
    assert_eq!(res.window_id, Some(win_a));
    assert_eq!(res.font_px, 26.0);
    assert_eq!(res.default_font_px, 20.0);
    assert_eq!(res.override_font_px, Some(26.0));
    assert!((res.scale - 1.3).abs() < 0.01);
    assert!(res.cell_size.is_some() && res.cols.is_some() && res.rows.is_some());
    assert!(res.changed);
    let notice = app.diagnostics.notice().expect("zoom notice emitted").0;
    assert!(
        notice.contains("26px"),
        "notice must include new size: {notice}"
    );
    let key_a = term_zoom_key(&local_target, "term-a");
    assert_eq!(app.pane_font_sizes.get(&key_a), Some(&26.0));
    assert!(app.autosave.is_dirty());

    // 4. Precedence: FileViewer > Guide > Terminal, and Viewer search focus blocks zoom.
    app.guide.open();
    let g_res = app
        .dispatch_content_zoom(ZoomAction::Set(18.0))
        .expect("zoom open guide");
    assert_eq!(g_res.kind, ZoomTargetKind::Guide);
    assert_eq!(g_res.target, GUIDE_ZOOM_KEY);
    assert_eq!(g_res.font_px, 18.0);
    assert_eq!(app.pane_font_sizes.get(GUIDE_ZOOM_KEY), Some(&18.0));

    app.viewer.open_loaded(
        LoadedViewerFile {
            path: PathBuf::from("/tmp/readme.md"),
            title: "readme.md".into(),
            subtitle: "/tmp/readme.md".into(),
            mode: DocumentMode::Markdown,
            text: "# Hello\n\nBody text.\n".into(),
        },
        LinkOrigin::Local,
        None,
        false,
    );
    // Viewer open takes precedence over Guide!
    let v_res = app
        .dispatch_content_zoom(ZoomAction::Set(20.0))
        .expect("zoom open viewer");
    assert_eq!(v_res.kind, ZoomTargetKind::Viewer);
    assert_eq!(v_res.target, VIEWER_ZOOM_KEY);
    assert_eq!(v_res.font_px, 20.0);
    assert_eq!(app.pane_font_sizes.get(VIEWER_ZOOM_KEY), Some(&20.0));
    assert_eq!(app.guide.effective_font_px(13.0), 18.0);

    // Focusing Viewer search input (`UiTextEdit`) blocks zoom!
    let _ = app.viewer.handle_key_event(
        Some(winit::keyboard::KeyCode::Slash),
        &winit::keyboard::Key::Character("/".into()),
        Some("/"),
        Modifiers::default(),
        (1280.0, 800.0),
        &app.live_config.theme,
    );
    assert!(app.viewer.is_search_focused());
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());
    app.viewer.close();
    app.guide.close();

    // 5. Wayland pass-through: focused Wayland app passes zoom chords through when clear,
    //    but NOT while Settings/Guide/Overview intercepts focus.
    let wl_sid = app.alloc_surface_id();
    let wl_provider = WaylandSurfaceProvider::new(
        wl_sid,
        SurfaceKey {
            client: ClientId(7),
            object_id: 1,
        },
        77,
        "browser".into(),
        "Browser".into(),
        std::time::Instant::now(),
    );
    let (wl_win, _) = app
        .register_provider_window(HostProvider::Wayland(Box::new(wl_provider)), None)
        .expect("open wayland window");
    app.wm.dispatch(WmAction::FocusWindow(wl_win));
    app.drain_wm_effects();
    assert!(app.should_pass_zoom_to_wayland());
    assert!(app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .is_none());

    app.settings.open();
    assert!(!app.should_pass_zoom_to_wayland());
    app.settings.close();
    app.wm.dispatch(WmAction::ToggleOverview);
    assert!(!app.should_pass_zoom_to_wayland());
    app.wm.dispatch(WmAction::ToggleOverview);

    // 6. Settings default change updates un-overridden term-b only, preserving term-a/viewer/guide.
    let mut next_cfg = app.live_config.clone();
    next_cfg.terminal.cell_height = 24.0;
    next_cfg.viewer.text_scale = 1.4;
    app.apply_live_config_inner(next_cfg, false, false)
        .expect("apply live config");
    let px_a = match app.providers.get(&sid_a) {
        Some(HostProvider::Terminal(t)) => t.effective_font_px(),
        _ => panic!("missing term-a"),
    };
    let px_b = match app.providers.get(&sid_b) {
        Some(HostProvider::Terminal(t)) => t.effective_font_px(),
        _ => panic!("missing term-b"),
    };
    assert_eq!(px_a, 26.0, "explicitly zoomed term-a must stay 26px");
    assert_eq!(
        px_b, 24.0,
        "un-overridden term-b must track new default 24px"
    );
    assert_eq!(app.viewer.effective_font_px(13.0), 20.0);
    assert_eq!(app.guide.effective_font_px(13.0), 18.0);

    // 7. Hide (CloseWindow) retains saved zoom -> reattach restores 26px immediately!
    app.wm.dispatch(WmAction::CloseWindow(win_a));
    app.drain_wm_effects();
    assert_eq!(
        app.pane_font_sizes.get(&key_a),
        Some(&26.0),
        "hiding a terminal must retain its saved font size"
    );
    let (reattached_win, reattached_sid) = app
        .open_terminal_window(
            local_target.clone(),
            "term-a".into(),
            Some("zsh".into()),
            "reattached",
            SplitPlacement::Default,
            true,
        )
        .expect("reopen term-a");
    let reattached_px = match app.providers.get(&reattached_sid) {
        Some(HostProvider::Terminal(t)) => t.effective_font_px(),
        _ => panic!("missing reattached term-a"),
    };
    assert_eq!(reattached_px, 26.0, "reattached terminal must restore 26px");

    // 8. State file persistence round-trip survives Stage restart.
    assert!(app.write_stage_state());
    let mut restarted = test_app(&dir.0);
    let (r_out, _) = restarted.wm.add_output("out-1", (1280.0, 800.0), 1.0);
    let saved = restarted
        .load_persisted_state_for_boot()
        .expect("saved state file");
    assert_eq!(saved.pane_font_sizes.get(&key_a), Some(&26.0));
    assert_eq!(saved.pane_font_sizes.get(VIEWER_ZOOM_KEY), Some(&20.0));
    assert_eq!(saved.pane_font_sizes.get(GUIDE_ZOOM_KEY), Some(&18.0));
    restarted.apply_persisted_state(r_out, saved);
    assert_eq!(restarted.viewer.effective_font_px(13.0), 20.0);
    assert_eq!(restarted.guide.effective_font_px(13.0), 18.0);
    let (_, r_sid_a) = restarted
        .open_terminal_window(
            local_target.clone(),
            "term-a".into(),
            Some("zsh".into()),
            "restarted",
            SplitPlacement::Default,
            true,
        )
        .expect("reopen term-a after restart");
    let restarted_px = match restarted.providers.get(&r_sid_a) {
        Some(HostProvider::Terminal(t)) => t.effective_font_px(),
        _ => panic!("missing restarted term-a"),
    };
    assert_eq!(restarted_px, 26.0);

    // 9. Query (`Get`) and Reset (`Super+0`) clears override back to Settings default.
    app.wm.dispatch(WmAction::FocusWindow(reattached_win));
    app.drain_wm_effects();
    let got = app
        .apply_content_zoom_to_surface(reattached_win, reattached_sid, ZoomAction::Get, false)
        .expect("get zoom");
    assert_eq!(got.font_px, 26.0);
    let reset = app
        .dispatch_content_zoom(ZoomAction::Reset)
        .expect("reset focused term-a");
    assert_eq!(reset.font_px, 24.0);
    assert_eq!(reset.override_font_px, None);
    assert!(!app.pane_font_sizes.contains_key(&key_a));
}
