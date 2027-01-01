//! Unit tests for cell-size/zoom reflow, durable ownership resize policy, and key/cells
//! presentation latency tracking.

use std::time::{Duration, Instant};

use glyph_port::{CompositorMessage, Modifiers, SurfaceInput, SurfaceMessage, SurfaceProvider};
use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure, WindowStateFlags};
use term_cells::Screen;
use term_session::{Role, TakeOptions, Target};

use super::tests_input::{mock_terminal, take_mock_sent};
use super::*;
use crate::live_config::TerminalConfig;

#[test]
fn live_cell_height_config_updates_constraints_and_resizes_terminal() {
    let mut term = mock_terminal(&["hello"], term_cells::Modes::default(), true);
    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(99),
        configure: WindowConfigure {
            serial: ConfigureSerial(1),
            width: 900.0,
            height: 600.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    let _ = take_mock_sent(&mut term);
    assert_eq!(term.cell_size(), (10.0, 20.0));
    assert_eq!(term.meta().constraints.step_y, Some(20.0));

    // Patching cell_height to 24px updates cell_size immediately (aspect-locked), emits
    // UpdateMeta with refreshed SizeConstraints, and reflows desired PTY cols × rows at t = 0.
    term.set_config(TerminalConfig {
        cell_height: 24.0,
        ..TerminalConfig::default()
    });
    assert_eq!(term.cell_size(), (11.0, 24.0));
    assert_eq!(term.meta().constraints.step_x, Some(11.0));
    assert_eq!(term.meta().constraints.step_y, Some(24.0));
    assert_eq!(term.sizing.desired_cells, (81, 25));
    assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(81, 25)]);
    let msgs = term.poll(0.0);
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::UpdateMeta {
                constraints: Some(c),
                ..
            } if c.step_x == Some(11.0) && c.step_y == Some(24.0)
        )),
        "cell_height change must emit UpdateMeta with updated SizeConstraints: {msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })),
        "cell_height change must emit Commit with updated pixel size"
    );
}

#[test]
fn simplified_durable_ownership_resizes_unfocused_attach_never_reverts_on_blur_and_isolates_foreign(
) {
    // 1. Policy matrix: ZERO transient leases anywhere.
    for home in [true, false] {
        for isolated in [true, false] {
            let passive = attach_take_options(
                home,
                isolated,
                AttachResizeTrigger::PassiveConfigure,
                106,
                54,
            );
            assert!(passive.if_vacant, "passive configure must be vacant-only");
            assert!(!passive.transient, "transient leases are removed");
            assert_eq!(passive.size, Some((106, 54)));

            let focus =
                attach_take_options(home, isolated, AttachResizeTrigger::ExplicitFocus, 106, 54);
            assert!(!focus.transient, "transient leases are removed");
            if isolated && !home {
                assert!(
                    focus.if_vacant && focus.size == Some((106, 54)),
                    "isolated Stage must never steal foreign terminal ownership even on focus"
                );
            } else {
                assert!(
                    !focus.if_vacant && focus.size.is_none(),
                    "home or primary Stage takes durable ownership on explicit focus"
                );
            }
        }
    }

    // 2. Unfocused foreign Role::Attach terminal (e.g. agents/* when sidebar closes) attempts
    //    vacant-only durable take+resize immediately; blur emits ZERO commands (no revert!).
    let mut term = mock_terminal(&["agent"], term_cells::Modes::default(), false);
    term.set_home_namespace(false);
    term.set_isolated(false);
    if let TerminalBackend::Mock { role, .. } = &mut term.backend {
        *role = Role::Attach;
    }
    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(99),
        configure: WindowConfigure {
            serial: ConfigureSerial(1),
            width: 1060.0,
            height: 1080.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    assert_eq!(
        take_mock_sent(&mut term),
        vec![MockSent::TakeAndResize(
            106,
            54,
            TakeOptions {
                size: Some((106, 54)),
                if_vacant: true,
                transient: false,
                ..TakeOptions::default()
            }
        )]
    );

    // Simulated refusal (`owned` by another client): poll resets last_sent_cells so a
    // subsequent configure at the same size or explicit focus retries cleanly!
    if let TerminalBackend::Mock {
        pending_refusal, ..
    } = &mut term.backend
    {
        *pending_refusal = true;
    }
    let _ = term.poll(0.016);
    term.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(99),
        focused: true,
    });
    assert_eq!(
        take_mock_sent(&mut term),
        vec![MockSent::TakeAndResize(106, 54, TakeOptions::default())]
    );

    // Once promoted to durable Role::Own, blur does NOTHING and unfocused sidebar toggle
    // resizes directly!
    if let TerminalBackend::Mock { role, .. } = &mut term.backend {
        *role = Role::Own;
    }
    term.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(99),
        focused: false,
    });
    assert!(
        take_mock_sent(&mut term).is_empty(),
        "blur must never release ownership or revert PTY size"
    );
    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(99),
        configure: WindowConfigure {
            serial: ConfigureSerial(2),
            width: 840.0,
            height: 1080.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(84, 54)]);

    // 3. Role::Watch never resizes on Configure or Focus.
    if let TerminalBackend::Mock { role, .. } = &mut term.backend {
        *role = Role::Watch;
    }
    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(99),
        configure: WindowConfigure {
            serial: ConfigureSerial(3),
            width: 1200.0,
            height: 1080.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    term.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(99),
        focused: true,
    });
    assert!(take_mock_sent(&mut term).is_empty());

    // 4. Isolated foreign terminal stays strictly vacant-only durable even on Focus(true).
    let mut iso_foreign = mock_terminal(&["def"], term_cells::Modes::default(), false);
    iso_foreign.set_home_namespace(false);
    iso_foreign.set_isolated(true);
    if let TerminalBackend::Mock { role, .. } = &mut iso_foreign.backend {
        *role = Role::Attach;
    }
    iso_foreign.sizing.desired_cells = (88, 26);
    iso_foreign.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(99),
        focused: true,
    });
    assert_eq!(
        take_mock_sent(&mut iso_foreign),
        vec![MockSent::TakeAndResize(
            88,
            26,
            TakeOptions {
                size: Some((88, 26)),
                if_vacant: true,
                transient: false,
                ..TakeOptions::default()
            }
        )]
    );

    // 5. `TerminalSpawner::foreign_local` preserves cwd/argv without leaking this Stage's
    //    `GLYPH_STAGE_SOCKET`, `GLYPH_STAGE_SURFACE_SOCKET`, or `WAYLAND_DISPLAY` into a foreign
    //    namespace, and disabling SurfacePort unsets `GLYPH_STAGE_SURFACE_SOCKET` locally.
    let mut spawner = TerminalSpawner::default();
    spawner.set_env(stage_terminal_env(
        Some("glyph-stage-123"),
        Some(std::path::Path::new("/run/user/1000")),
        Some(std::path::Path::new(
            "/run/user/1000/control-live-play.sock",
        )),
        Some(std::path::Path::new(
            "/run/user/1000/glyph-stage-live-play-surface.sock",
        )),
    ));
    let home_opts = spawner.local("t1".into(), None, Some("/tmp".into()));
    let home_env = home_opts.env.as_ref().expect("home local env");
    assert_eq!(
        home_env.get("GLYPH_STAGE_SOCKET"),
        Some(&Some("/run/user/1000/control-live-play.sock".to_owned()))
    );
    assert_eq!(
        home_env.get("GLYPH_STAGE_SURFACE_SOCKET"),
        Some(&Some(
            "/run/user/1000/glyph-stage-live-play-surface.sock".to_owned()
        ))
    );
    let foreign_opts =
        spawner.foreign_local("t2".into(), Some(vec!["sh".into()]), Some("/tmp".into()));
    assert_eq!(foreign_opts.cwd.as_deref(), Some("/tmp"));
    assert_eq!(foreign_opts.argv, Some(vec!["sh".to_owned()]));
    assert!(
        foreign_opts.env.is_none(),
        "foreign-namespace spawns must not leak this Stage's socket/Wayland env"
    );

    // When SurfacePort (or ControlPort) is disabled (`None`), local env explicitly unsets them.
    let disabled_env = stage_terminal_env(None, None, None, None);
    assert_eq!(disabled_env.get("GLYPH_STAGE_SOCKET"), Some(&None));
    assert_eq!(disabled_env.get("GLYPH_STAGE_SURFACE_SOCKET"), Some(&None));
}

#[test]
fn terminal_zoom_aspect_locked_integer_scaling_narrow_split_reflow_and_instant_repeat() {
    // 1. Exact integer-snapped (cw, ch) derivation preserving default (9, 20) at 20px.
    assert_eq!(
        derive_terminal_cell_size(20.0, DEFAULT_FONT_ASPECT),
        (9.0, 20.0)
    );
    assert_eq!(
        derive_terminal_cell_size(12.0, DEFAULT_FONT_ASPECT),
        (6.0, 12.0)
    );
    assert_eq!(
        derive_terminal_cell_size(24.0, DEFAULT_FONT_ASPECT),
        (11.0, 24.0)
    );
    assert_eq!(
        derive_terminal_cell_size(48.0, DEFAULT_FONT_ASPECT),
        (22.0, 48.0)
    );

    // 2. Fixed narrow split (200x240px): zooming updates cell_size immediately, emits updated
    //    SizeConstraints, and reflows (cols, rows) strictly inside the narrow slot at t = 0.
    let mut term = mock_terminal(&["narrow"], term_cells::Modes::default(), true);
    term.sizing.cell_size = DEFAULT_CELL_SIZE;
    term.set_font_aspect(DEFAULT_FONT_ASPECT);
    term.handle_message(CompositorMessage::Configure {
        surface: SurfaceId(99),
        configure: WindowConfigure {
            serial: ConfigureSerial(1),
            width: 200.0,
            height: 240.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    });
    assert_eq!(term.cell_size(), (9.0, 20.0));
    assert_eq!(term.desired_cells(), (22, 12));
    term.push_mock_screen_for_test(Screen::new(22, 12));
    let _ = take_mock_sent(&mut term);
    let _ = term.poll(0.0);

    // Zoom in: cell_size updates + PTY resize sent immediately!
    let (changed, px) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
    assert!(changed);
    assert_eq!(px, 22.0);
    assert_eq!(term.font_size_override(), Some(22.0));
    let expected_22 = derive_terminal_cell_size(22.0, DEFAULT_FONT_ASPECT);
    assert_eq!(term.cell_size(), expected_22);
    let (cw, ch) = term.cell_size();
    let (cols, rows) = term.desired_cells();
    assert!(f32::from(cols) * cw <= 200.0 + 1e-3);
    assert!(f32::from(rows) * ch <= 240.0 + 1e-3);
    assert_eq!(
        take_mock_sent(&mut term),
        vec![MockSent::Resize(cols, rows)]
    );
    let msgs = term.poll(0.0);
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::UpdateMeta {
                constraints: Some(c),
                ..
            } if c.step_x == Some(cw) && c.step_y == Some(ch) && c.min_width <= 180.0
        )),
        "zoom must emit updated SizeConstraints with min_width <= 180px: {msgs:?}"
    );

    // 3. Rapid repeated steps update cell_size and send PTY resize on EVERY step (zero debounce!).
    let (changed1, px1) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
    assert!(changed1 && px1 == 24.0);
    assert_eq!(term.cell_size(), (11.0, 24.0));
    let (c24, r24) = term.desired_cells();
    assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(c24, r24)]);

    let (changed2, px2) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
    assert!(changed2 && px2 == 26.0);
    assert_eq!(
        term.cell_size(),
        derive_terminal_cell_size(26.0, DEFAULT_FONT_ASPECT)
    );
    let (c26, r26) = term.desired_cells();
    assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(c26, r26)]);

    // 4. Extreme 48px zoom inside 200x240 narrow slot still fits without right-edge overflow.
    let _ = term.set_font_size_override(Some(48.0));
    assert_eq!(term.cell_size(), (22.0, 48.0));
    let (c48, r48) = term.desired_cells();
    assert_eq!((c48, r48), (9, 5));
    assert!(f32::from(c48) * 22.0 <= 200.0);
    assert!(f32::from(r48) * 48.0 <= 240.0);
    let _ = take_mock_sent(&mut term);

    // 5. Settings default change does NOT clobber an overridden terminal, but reset restores
    //    the new Settings default immediately.
    let cfg = TerminalConfig {
        cell_height: 24.0,
        ..TerminalConfig::default()
    };
    term.set_config(cfg);
    assert_eq!(
        term.effective_font_px(),
        48.0,
        "override must survive Settings default update"
    );
    let (reset_changed, reset_px) = term.reset_font_size();
    assert!(reset_changed);
    assert_eq!(reset_px, 24.0);
    assert_eq!(term.font_size_override(), None);
    assert_eq!(term.cell_size(), (11.0, 24.0));
    let (rc, rr) = term.desired_cells();
    assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(rc, rr)]);
}

#[test]
fn sticky_override_clears_on_default_and_focused_attach_font_size_uses_explicit_focus() {
    let cfg = |serial: u64, w: f32, h: f32| CompositorMessage::Configure {
        surface: SurfaceId(101),
        configure: WindowConfigure {
            serial: ConfigureSerial(serial),
            width: w,
            height: h,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
    };

    // 1. Stepping +2px then -2px back to global default (20px) clears font_size_override to
    //    None so a subsequent Settings cell_height update resizes the terminal cleanly!
    let mut term = TerminalProvider::mock_for_stage_test(
        SurfaceId(101),
        Target::namespace("test"),
        "sticky-clear".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    term.handle_message(cfg(1, 720.0, 480.0));
    let _ = take_mock_sent(&mut term);

    let (ch_up, px_up) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
    assert!(ch_up && px_up == 22.0);
    assert_eq!(term.font_size_override(), Some(22.0));

    let (ch_back, px_back) = term.step_font_size(-TERMINAL_ZOOM_STEP_PX);
    assert!(ch_back && px_back == 20.0);
    assert_eq!(
        term.font_size_override(),
        None,
        "stepping back onto global default 20px must clear font_size_override to None"
    );

    // Settings changes default to 24px -> terminal MUST follow since override is None!
    let _ = take_mock_sent(&mut term);
    term.set_config(TerminalConfig {
        cell_height: 24.0,
        ..TerminalConfig::default()
    });
    assert_eq!(term.effective_font_px(), 24.0);
    assert_eq!(term.cell_size(), (11.0, 24.0));
    assert!(!take_mock_sent(&mut term).is_empty());

    // Setting explicit override equal to current default (24px) also leaves override == None.
    let _ = term.set_font_size_override(Some(24.0));
    assert_eq!(term.font_size_override(), None);

    // 2. Focused Role::Attach terminal uses ExplicitFocus (if_vacant: false) on font-size
    //    changes (zoom AND Settings), while unfocused Role::Attach keeps PassiveConfigure!
    let mut focused_att = TerminalProvider::mock_for_stage_test(
        SurfaceId(102),
        Target::namespace("foreign"),
        "foc-attach".into(),
        Role::Attach,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    focused_att.set_home_namespace(false);
    focused_att.set_isolated(false);
    focused_att.handle_message(cfg(1, 720.0, 480.0));
    focused_att.handle_message(CompositorMessage::Focus {
        surface: SurfaceId(102),
        focused: true,
    });
    let _ = take_mock_sent(&mut focused_att);

    let _ = focused_att.step_font_size(TERMINAL_ZOOM_STEP_PX);
    let zoom_sent = take_mock_sent(&mut focused_att);
    assert!(
        matches!(
            zoom_sent.as_slice(),
            [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
        ),
        "focused Role::Attach zoom must pass ExplicitFocus (if_vacant=false), got {zoom_sent:?}"
    );

    let _ = focused_att.reset_font_size();
    let reset_sent = take_mock_sent(&mut focused_att);
    assert!(
        matches!(
            reset_sent.as_slice(),
            [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
        ),
        "focused Role::Attach reset must pass ExplicitFocus (if_vacant=false), got {reset_sent:?}"
    );

    // Settings cell_height change on focused Role::Attach also uses ExplicitFocus!
    focused_att.set_config(TerminalConfig {
        cell_height: 24.0,
        ..TerminalConfig::default()
    });
    let cfg_sent = take_mock_sent(&mut focused_att);
    assert!(
        matches!(
            cfg_sent.as_slice(),
            [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
        ),
        "focused Role::Attach Settings cell_height change must pass ExplicitFocus (if_vacant=false), got {cfg_sent:?}"
    );

    // Unfocused Role::Attach terminal updated by Settings stays PassiveConfigure (if_vacant=true)!
    let mut unfocused_att = TerminalProvider::mock_for_stage_test(
        SurfaceId(103),
        Target::namespace("foreign"),
        "unfoc-attach".into(),
        Role::Attach,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    unfocused_att.set_home_namespace(false);
    unfocused_att.set_isolated(false);
    unfocused_att.handle_message(cfg(1, 720.0, 480.0));
    let _ = take_mock_sent(&mut unfocused_att);
    unfocused_att.set_config(TerminalConfig {
        cell_height: 24.0,
        ..TerminalConfig::default()
    });
    let unfoc_sent = take_mock_sent(&mut unfocused_att);
    assert!(
        matches!(
            unfoc_sent.as_slice(),
            [MockSent::TakeAndResize(_, _, opts)] if opts.if_vacant && !opts.transient
        ),
        "unfocused Role::Attach Settings cell_height change must stay PassiveConfigure (if_vacant=true), got {unfoc_sent:?}"
    );

    // 3. Reconnecting terminal zoom updates cell_size immediately and emits Commit while kept==true.
    let mut recon = TerminalProvider::mock_for_stage_test(
        SurfaceId(104),
        Target::namespace("test"),
        "reconnecting-zoom".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    recon.handle_message(cfg(1, 720.0, 480.0));
    let _ = recon.poll(0.0);
    recon.set_mock_reconnecting_for_test(true);
    let _ = recon.step_font_size(TERMINAL_ZOOM_STEP_PX);
    assert_eq!(
        recon.cell_size(),
        derive_terminal_cell_size(22.0, DEFAULT_FONT_ASPECT)
    );
    let msgs = recon.poll(0.0);
    assert!(
        msgs.iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })),
        "Reconnecting zoom must emit Commit even while kept==true"
    );
}

#[test]
fn key_and_cells_present_latency_stamps_first_unanswered_and_drops_stale() {
    let t0 = Instant::now();
    let mut term = TerminalProvider::mock_for_stage_test(
        SurfaceId(201),
        Target::namespace("test"),
        "lat-term".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );

    let key_ev = |key: &str, code: &str, pressed: bool| SurfaceInput::Key {
        key: key.to_owned(),
        code: Some(code.to_owned()),
        text: pressed.then(|| key.to_owned()),
        pressed,
        repeat: false,
        mods: Modifiers::default(),
    };

    // Bare modifier press and key release must NOT stamp pending_key_at.
    term.handle_input_at(key_ev("Shift", "ShiftLeft", true), t0, false);
    term.handle_input_at(
        key_ev("a", "KeyA", false),
        t0 + Duration::from_millis(1),
        false,
    );
    term.note_fresh_cells_at(t0 + Duration::from_millis(5));
    let (k, c) = term.take_presented_latencies(t0 + Duration::from_millis(9));
    assert_eq!(k, None, "modifier/release must not stamp key_to_present");
    assert!((c.unwrap() - 4.0).abs() < 1e-6);

    // Key burst: press 'a' at t0+10ms, press 'b' at t0+12ms -> earliest key (t0+10ms) wins.
    let t_key1 = t0 + Duration::from_millis(10);
    let t_key2 = t0 + Duration::from_millis(12);
    term.handle_input_at(key_ev("a", "KeyA", true), t_key1, false);
    term.handle_input_at(key_ev("b", "KeyB", true), t_key2, false);

    // An unrelated present BEFORE any echo arrives must NOT emit or wipe pending_key_at.
    assert_eq!(
        term.take_presented_latencies(t0 + Duration::from_millis(13)),
        (None, None)
    );

    // First fresh CELLS commit at t0+16ms, second at t0+19ms -> first cells stamp (16ms) wins.
    term.note_fresh_cells_at(t0 + Duration::from_millis(16));
    term.note_fresh_cells_at(t0 + Duration::from_millis(19));

    // Present at t0+26ms: key_to_present = 26 - 10 = 16ms, cells_to_present = 26 - 16 = 10ms.
    let (key_ms, cells_ms) = term.take_presented_latencies(t0 + Duration::from_millis(26));
    assert!((key_ms.unwrap() - 16.0).abs() < 1e-6);
    assert!((cells_ms.unwrap() - 10.0).abs() < 1e-6);

    // Subsequent present with no new input/cells returns (None, None).
    assert_eq!(
        term.take_presented_latencies(t0 + Duration::from_millis(42)),
        (None, None)
    );

    // Swallowed key that never echoes (> 5s stale) must NOT pollute a later unrelated commit.
    let t_swallowed = t0 + Duration::from_millis(50);
    term.handle_input_at(key_ev("Escape", "Escape", true), t_swallowed, false);
    let t_later_cells = t_swallowed + Duration::from_secs(6);
    term.note_fresh_cells_at(t_later_cells);
    let (stale_key, later_cells) =
        term.take_presented_latencies(t_later_cells + Duration::from_millis(3));
    assert_eq!(stale_key, None, "stale unanswered key must expire cleanly");
    assert!((later_cells.unwrap() - 3.0).abs() < 1e-6);

    // Paste also stamps pending_key_at.
    let t_paste = t_later_cells + Duration::from_millis(10);
    term.handle_input_at(SurfaceInput::Paste("hello".into()), t_paste, false);
    term.note_fresh_cells_at(t_paste + Duration::from_millis(2));
    let (paste_key, paste_cells) =
        term.take_presented_latencies(t_paste + Duration::from_millis(7));
    assert!((paste_key.unwrap() - 7.0).abs() < 1e-6);
    assert!((paste_cells.unwrap() - 5.0).abs() < 1e-6);
}

#[test]
fn silent_key_expires_after_500ms_without_tainting_later_key_or_output_while_echoed_stall_keeps_5s_cap(
) {
    let t0 = Instant::now();
    let mut term = TerminalProvider::mock_for_stage_test(
        SurfaceId(202),
        Target::namespace("test"),
        "silent-key-term".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );

    let key_ev = |key: &str, code: &str| SurfaceInput::Key {
        key: key.to_owned(),
        code: Some(code.to_owned()),
        text: (key.len() == 1).then(|| key.to_owned()),
        pressed: true,
        repeat: false,
        mods: Modifiers::default(),
    };

    // (a) Silent key (Escape) followed by a real echoing key ('a') after 600 ms must measure
    //     from the second key (10 ms), NOT +600 ms (610 ms).
    term.handle_input_at(key_ev("Escape", "Escape"), t0, false);
    let t_real_key = t0 + Duration::from_millis(600);
    term.handle_input_at(key_ev("a", "KeyA"), t_real_key, false);
    term.note_fresh_cells_at(t_real_key + Duration::from_millis(4));
    let (key_ms, cells_ms) = term.take_presented_latencies(t_real_key + Duration::from_millis(10));
    assert!(
        (key_ms.expect("real echoing key must record") - 10.0).abs() < 1e-6,
        "silent key 600 ms earlier must not inflate key_to_present (got {key_ms:?})"
    );
    assert!((cells_ms.unwrap() - 6.0).abs() < 1e-6);

    // (b) Silent key (Backspace on empty prompt) followed by unrelated background CELLS
    //     after 600 ms must NOT attribute that output to the silent key.
    let t1 = t_real_key + Duration::from_millis(50);
    term.handle_input_at(key_ev("Backspace", "Backspace"), t1, false);
    let t_bg_cells = t1 + Duration::from_millis(600);
    term.note_fresh_cells_at(t_bg_cells);
    let (bg_key_ms, bg_cells_ms) =
        term.take_presented_latencies(t_bg_cells + Duration::from_millis(5));
    assert_eq!(
        bg_key_ms, None,
        "unrelated background output 600 ms after silent key must not record key_to_present"
    );
    assert!((bg_cells_ms.unwrap() - 5.0).abs() < 1e-6);

    // (c) Once `pending_key_echoed == true`, the 5 s cap still holds so genuine long Stage
    //     render stalls (e.g. 1200 ms, even with another CELLS/key arriving mid-stall) are
    //     accurately measured instead of expiring at 500 ms.
    let t2 = t_bg_cells + Duration::from_millis(50);
    term.handle_input_at(key_ev("x", "KeyX"), t2, false);
    term.note_fresh_cells_at(t2 + Duration::from_millis(10));
    // Second CELLS at +700 ms and second key at +800 ms during a Stage render stall must NOT
    // wipe or reset the already-echoed pending key.
    term.note_fresh_cells_at(t2 + Duration::from_millis(700));
    term.handle_input_at(key_ev("y", "KeyY"), t2 + Duration::from_millis(800), false);
    let (stall_key_ms, stall_cells_ms) =
        term.take_presented_latencies(t2 + Duration::from_millis(1200));
    assert!(
        (stall_key_ms.expect("echoed render stall must stay under 5 s cap") - 1200.0).abs() < 1e-6,
        "expected 1200 ms echoed stall, got {stall_key_ms:?}"
    );
    assert!((stall_cells_ms.unwrap() - 1190.0).abs() < 1e-6);
}
