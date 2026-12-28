use glyph_ui::{validate_draw_list, Color, DockSide, SettingsPropertyValue};
use glyph_wm::NavigationMode;

use crate::StageModKey;

use super::*;

fn scroll_to_hit(
    win: &mut SettingsWindow,
    hit_id: &str,
    viewport: (f32, f32),
    cfg: &StageLiveConfig,
    reg: &KeybindRegistry,
    theme: &ThemeTokens,
) {
    let now = std::time::Instant::now();
    for delta in [80.0_f32, -80.0_f32] {
        for _ in 0..32 {
            let (rect, dl) = win.build_draw_list(viewport, cfg, reg, theme, None);
            if dl
                .hit_boxes
                .iter()
                .any(|h| h.id == hit_id && h.rect[3] >= 8.0)
            {
                return;
            }
            let _ = win.handle_scroll(
                Vec2::new(rect.x + rect.width * 0.65, rect.y + rect.height * 0.5),
                viewport,
                VerticalWheel::Pixels(delta),
                now,
                cfg,
                reg,
                theme,
            );
        }
    }
}

fn click_hit(
    win: &mut SettingsWindow,
    hit_id: &str,
    viewport: (f32, f32),
    cfg: &StageLiveConfig,
    reg: &KeybindRegistry,
    theme: &ThemeTokens,
) -> (bool, SettingsOutcome) {
    let (rect, dl) = win.build_draw_list(viewport, cfg, reg, theme, None);
    let hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == hit_id)
        .unwrap_or_else(|| panic!("missing hit box '{hit_id}'"));
    let pt = Vec2::new(
        rect.x + hb.rect[0] + hb.rect[2] * 0.5,
        rect.y + hb.rect[1] + hb.rect[3] * 0.5,
    );
    win.handle_mouse_press(
        pt,
        viewport,
        MouseButton::Left,
        Modifiers::default(),
        cfg,
        reg,
        theme,
        None,
    )
}

#[test]
fn settings_window_header_drag_moves_clamped_and_close_works() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open();

    let (initial, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&dl).expect("valid initial draw list");

    // Grab header near its left-middle (clear of close button) and drag.
    let grab_pt = Vec2::new(initial.x + 80.0, initial.y + 18.0);
    let (consumed, outcome) = win.handle_mouse_press(
        grab_pt,
        viewport,
        MouseButton::Left,
        Modifiers::default(),
        &cfg,
        &reg,
        &theme,
        None,
    );
    assert!(consumed);
    assert_eq!(outcome, SettingsOutcome::Redraw);
    assert!(win.is_dragging());

    // Drag far beyond bottom-right: position clamps strictly inside viewport.
    let (c_move, cursor, redraw) = win.handle_mouse_move(Vec2::new(5000.0, 5000.0), viewport);
    assert!(c_move && redraw);
    assert_eq!(cursor, CursorIcon::Grabbing);
    let moved = win.rect(viewport);
    assert!(moved.x + moved.width <= viewport.0 + 0.01);
    assert!(moved.y + moved.height <= viewport.1 + 0.01);
    assert!(win.handle_mouse_release(MouseButton::Left));
    assert!(!win.is_dragging());

    // Close button dismisses Settings and keeps pointer release captured so no orphan up leaks.
    let (c_close, close_out) = click_hit(&mut win, "settings:close", viewport, &cfg, &reg, &theme);
    assert!(c_close);
    assert_eq!(close_out, SettingsOutcome::Closed);
    assert!(!win.is_open());
    assert!(
        win.handle_mouse_release(MouseButton::Left),
        "matching release after clicking close must be consumed"
    );
    assert!(!win.handle_mouse_release(MouseButton::Left));
}

#[test]
fn keybindings_recording_shows_live_keys_commits_and_resets_and_blur_cancels() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let mut reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Keybindings);

    // Start recording FocusLeft (row 0, always visible without scrolling).
    let (consumed, out) = click_hit(
        &mut win,
        "settings:kb:rec:focus_left",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(consumed);
    assert_eq!(out, SettingsOutcome::Redraw);
    assert!(win.is_recording());

    // Hold Ctrl+Alt+Super -> ModifiersChanged triggers live redraw and lights up pills.
    let mods = Modifiers {
        ctrl: true,
        alt: true,
        shift: false,
        super_key: true,
    };
    assert!(win.handle_modifiers(mods));
    let model = win.model(&cfg, &reg, None);
    let SettingsPaneContent::Keybindings {
        recorder: Some(rec_m),
        ..
    } = model.pane
    else {
        panic!("expected active recorder");
    };
    let sup = KeyChord::super_label_for_macos(cfg!(target_os = "macos"));
    assert!(rec_m.ctrl_held && rec_m.alt_held && rec_m.super_held && !rec_m.shift_held);
    assert_eq!(rec_m.live_preview, format!("Ctrl + Alt + {sup} + ..."));

    // Press H -> live preview includes H, draw list validates cleanly.
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::KeyH),
            &Key::Character("h".into()),
            Some("h"),
            true,
            mods,
            &cfg,
            &reg
        ),
        SettingsOutcome::Redraw
    );
    let (_, rec_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&rec_dl).expect("recording draw list validates");

    // Release H -> commits Ctrl+Alt+Super+H to StageLiveConfig.
    let commit = win.handle_key_event(
        Some(KeyCode::KeyH),
        &Key::Character("h".into()),
        None,
        false,
        mods,
        &cfg,
        &reg,
    );
    let SettingsOutcome::ApplyConfig { next, persist, .. } = commit else {
        panic!("expected ApplyConfig, got {commit:?}");
    };
    assert!(!persist);
    cfg = *next;
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.keybinds.clone());
    assert!(!win.is_recording());
    assert_eq!(
        reg.display_for(KeybindAction::FocusLeft),
        format!("Ctrl+Alt+{sup}+H")
    );

    // Reset FocusLeft restores default.
    let (_, rst) = click_hit(
        &mut win,
        "settings:kb:reset:focus_left",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = rst else {
        panic!("expected ApplyConfig on reset");
    };
    cfg = *next;
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.keybinds.clone());
    assert!(!reg.is_customized(KeybindAction::FocusLeft));

    // Blur cancels active recording cleanly.
    let _ = click_hit(
        &mut win,
        "settings:kb:rec:focus_left",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_recording());
    assert!(win.on_blur());
    assert!(!win.is_recording());
}

#[test]
fn properties_edit_color_float_enum_bool_save_and_reset_work() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Colors);

    // 1. Enum cycle: ThemePreset dark -> high_contrast.
    let (_, out) = click_hit(
        &mut win,
        "settings:prop:next:theme_preset",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = out else {
        panic!("expected ApplyConfig for preset");
    };
    cfg = *next;
    assert_eq!(cfg.theme_preset.as_deref(), Some("high_contrast"));
    assert_eq!(cfg.theme, ThemeTokens::high_contrast());

    // 2. Color inline hex edit (invalid rejected cleanly, valid applies live).
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:theme.accent",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    // Clear buffer with Ctrl+U and type bad hex.
    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("#123");
    let bad = win.handle_key_event(
        Some(KeyCode::Enter),
        &Key::Named(NamedKey::Enter),
        None,
        true,
        Modifiers::default(),
        &cfg,
        &reg,
    );
    assert_eq!(bad, SettingsOutcome::Redraw);
    assert!(win.is_editing_text(), "invalid color keeps editor open");
    assert_eq!(win.status_tone, SettingsStatusTone::Error);

    // Replace with valid hex (without leading '#' to test flexible parsing).
    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("ff8800");
    let good = win.handle_key_event(
        Some(KeyCode::Enter),
        &Key::Named(NamedKey::Enter),
        None,
        true,
        Modifiers::default(),
        &cfg,
        &reg,
    );
    let SettingsOutcome::ApplyConfig { next, persist, .. } = good else {
        panic!("expected ApplyConfig on valid color");
    };
    assert!(!persist);
    cfg = *next;
    assert_eq!(cfg.theme.accent, Color::parse_hex("#ff8800").unwrap());

    // 3. Geometry tab: float stepper increments wm.gap.
    win.open_tab(SettingsTab::Geometry);
    let (_, inc) = click_hit(
        &mut win,
        "settings:prop:inc:wm.gap",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = inc else {
        panic!("expected ApplyConfig on wm.gap inc");
    };
    cfg = *next;
    assert!((cfg.wm.gap - 10.0).abs() < 1e-3);

    // 4. Behavior tab: enum toggles flip dock.group_sort & wm.navigation_mode, scroll reveals
    // anim.enabled bool toggle.
    win.open_tab(SettingsTab::Behavior);
    let (_, sort_next) = click_hit(
        &mut win,
        "settings:prop:next:dock.group_sort",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = sort_next else {
        panic!("expected ApplyConfig on dock.group_sort next");
    };
    cfg = *next;
    assert_eq!(cfg.dock.group_sort, crate::dock::DockGroupSort::Active);
    let (_, hid_tog) = click_hit(
        &mut win,
        "settings:prop:toggle:dock.show_hidden_terminals",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = hid_tog else {
        panic!("expected ApplyConfig on dock.show_hidden_terminals toggle");
    };
    cfg = *next;
    assert!(cfg.dock.show_hidden_terminals);

    scroll_to_hit(
        &mut win,
        "settings:prop:next:wm.navigation_mode",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let (_, nav_next) = click_hit(
        &mut win,
        "settings:prop:next:wm.navigation_mode",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = nav_next else {
        panic!("expected ApplyConfig on wm.navigation_mode next");
    };
    cfg = *next;
    assert_eq!(cfg.wm.navigation_mode, NavigationMode::RowSlide);
    scroll_to_hit(
        &mut win,
        "settings:prop:toggle:anim.enabled",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let (_, tog) = click_hit(
        &mut win,
        "settings:prop:toggle:anim.enabled",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = tog else {
        panic!("expected ApplyConfig on anim.enabled toggle");
    };
    cfg = *next;
    assert!(!cfg.anim.enabled);

    // 5. Save emits persist: true; on_save_result clears dirty flag.
    let (_, save) = click_hit(&mut win, "settings:save", viewport, &cfg, &reg, &theme);
    assert!(matches!(
        save,
        SettingsOutcome::ApplyConfig { persist: true, .. }
    ));
    win.on_save_result(Ok(1), Some(Path::new("/cfg/stage.json")));
    assert!(!win.is_dirty());
    assert_eq!(win.status_tone, SettingsStatusTone::Success);

    // 6. Reset All restores defaults cleanly.
    let (_, reset_all) = click_hit(&mut win, "settings:reset_all", viewport, &cfg, &reg, &theme);
    let SettingsOutcome::ApplyConfig { next, persist, .. } = reset_all else {
        panic!("expected ApplyConfig on reset_all");
    };
    assert!(!persist);
    assert_eq!(*next, StageLiveConfig::default());
}

#[test]
fn all_tabs_validate_draw_list_cleanly() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    for tab in SettingsTab::ALL {
        win.open_tab(tab);
        let (_, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("tab {tab:?} invalid: {e}"));
    }
}

#[test]
fn dock_properties_edit_validate_and_reset_through_settings() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Behavior);

    // 1. Enum cycle dock.side Left -> Right.
    let (_, out) = click_hit(
        &mut win,
        "settings:prop:next:dock.side",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = out else {
        panic!("expected ApplyConfig for dock.side");
    };
    cfg = *next;
    assert_eq!(cfg.dock.side, DockSide::Right);

    // 2. Float stepper increments dock.width (240 -> 250).
    let (_, inc) = click_hit(
        &mut win,
        "settings:prop:inc:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = inc else {
        panic!("expected ApplyConfig for dock.width inc");
    };
    cfg = *next;
    assert!((cfg.dock.width - 250.0).abs() < 1e-3);

    // 3. Inline text edit on dock.width rejects out-of-range values and applies valid width.
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("999");
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(
        win.is_editing_text(),
        "out-of-range dock.width stays in edit"
    );
    assert_eq!(win.status_tone, SettingsStatusTone::Error);

    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("320");
    let SettingsOutcome::ApplyConfig { next, .. } = win.handle_key_event(
        Some(KeyCode::Enter),
        &Key::Named(NamedKey::Enter),
        None,
        true,
        Modifiers::default(),
        &cfg,
        &reg,
    ) else {
        panic!("expected ApplyConfig for valid dock.width");
    };
    cfg = *next;
    assert!((cfg.dock.width - 320.0).abs() < 1e-3);

    // 4. Bool toggles flip dock.collapsed and dock.minimap_visible.
    let (_, tog_col) = click_hit(
        &mut win,
        "settings:prop:toggle:dock.collapsed",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = tog_col else {
        panic!("expected ApplyConfig for dock.collapsed");
    };
    cfg = *next;
    assert!(cfg.dock.collapsed);

    let (_, tog_mm) = click_hit(
        &mut win,
        "settings:prop:toggle:dock.minimap_visible",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = tog_mm else {
        panic!("expected ApplyConfig for dock.minimap_visible");
    };
    cfg = *next;
    assert!(!cfg.dock.minimap_visible);

    // 5. Enum cycle dock.row_style (`Cards -> TwoLine -> Cards`).
    assert_eq!(cfg.dock.row_style, glyph_ui::DockRowStyle::Cards);
    let (_, row_next) = click_hit(
        &mut win,
        "settings:prop:next:dock.row_style",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = row_next else {
        panic!("expected ApplyConfig for dock.row_style next");
    };
    cfg = *next;
    assert_eq!(cfg.dock.row_style, glyph_ui::DockRowStyle::TwoLine);
    let (_, row_prev) = click_hit(
        &mut win,
        "settings:prop:prev:dock.row_style",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = row_prev else {
        panic!("expected ApplyConfig for dock.row_style prev");
    };
    cfg = *next;
    assert_eq!(cfg.dock.row_style, glyph_ui::DockRowStyle::Cards);
    let (_, row_next2) = click_hit(
        &mut win,
        "settings:prop:next:dock.row_style",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = row_next2 else {
        panic!("expected ApplyConfig for dock.row_style next");
    };
    cfg = *next;
    assert_eq!(cfg.dock.row_style, glyph_ui::DockRowStyle::TwoLine);

    // DockController accepts the edited DockConfig verbatim.
    let mut dock = crate::dock::DockController::new(crate::dock::DockConfig::default());
    dock.set_config(cfg.dock.clone());
    assert_eq!(dock.config(), &cfg.dock);

    // Reset Tab restores all DockConfig properties to defaults (including `Cards`).
    let (_, reset_tab) = click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
    let SettingsOutcome::ApplyConfig { next, .. } = reset_tab else {
        panic!("expected ApplyConfig on Behavior reset_tab");
    };
    assert_eq!(next.dock, crate::dock::DockConfig::default());
}

#[test]
fn colors_tab_reset_preserves_geometry_theme_dimensions() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();

    // Customize colors AND Geometry tab theme dimensions.
    cfg.theme_preset = Some("warm".to_owned());
    cfg.theme = ThemeTokens::warm();
    cfg.theme.accent = Color::parse_hex("#ff00aa").unwrap();
    cfg.theme.font_px = 18.0;
    cfg.theme.titlebar_height = 34.0;
    cfg.theme.spacing = 12.0;
    cfg.theme.radius_sm = 6.0;
    cfg.theme.radius_md = 14.0;
    cfg.theme.border_width = 3.5;
    cfg.theme.focus_border_width = 4.5;
    cfg.theme.focus_glow_width = 6.0;
    cfg.theme.focus_glow_alpha = 0.45;

    win.open_tab(SettingsTab::Colors);
    let (_, reset_tab) = click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
    let SettingsOutcome::ApplyConfig { next, .. } = reset_tab else {
        panic!("expected ApplyConfig on Colors reset_tab");
    };
    assert_eq!(next.theme_preset, StageLiveConfig::default().theme_preset);
    assert_eq!(next.theme.accent, ThemeTokens::dark().accent);
    assert_eq!(next.theme.bg_panel, ThemeTokens::dark().bg_panel);
    assert!((next.theme.font_px - 18.0).abs() < 1e-3);
    assert!((next.theme.titlebar_height - 34.0).abs() < 1e-3);
    assert!((next.theme.spacing - 12.0).abs() < 1e-3);
    assert!((next.theme.radius_sm - 6.0).abs() < 1e-3);
    assert!((next.theme.radius_md - 14.0).abs() < 1e-3);
    assert!((next.theme.border_width - 3.5).abs() < 1e-3);
    assert!((next.theme.focus_border_width - 4.5).abs() < 1e-3);
    assert!((next.theme.focus_glow_width - 6.0).abs() < 1e-3);
    assert!((next.theme.focus_glow_alpha - 0.45).abs() < 1e-3);
}

#[test]
fn non_left_mouse_press_captures_and_consumes_matching_release() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open();
    let (rect, _) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    let inside = Vec2::new(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5);

    for btn in [MouseButton::Right, MouseButton::Middle] {
        let (consumed, outcome) = win.handle_mouse_press(
            inside,
            viewport,
            btn,
            Modifiers::default(),
            &cfg,
            &reg,
            &theme,
            None,
        );
        assert!(consumed);
        assert_eq!(outcome, SettingsOutcome::Ignored);
        assert!(win.has_pointer_capture());
        assert!(win.handle_mouse_release(btn));
        assert!(!win.has_pointer_capture());
        assert!(!win.handle_mouse_release(btn));
    }
}

#[test]
fn recording_stale_mods_after_shift_release_still_cancels_on_escape() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Keybindings);

    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    let (rect, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    let hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "settings:kb:rec:focus_left")
        .expect("rec hit box");
    let pt = Vec2::new(
        rect.x + hb.rect[0] + hb.rect[2] * 0.5,
        rect.y + hb.rect[1] + hb.rect[3] * 0.5,
    );
    let (consumed, _) = win.handle_mouse_press(
        pt,
        viewport,
        MouseButton::Left,
        shift,
        &cfg,
        &reg,
        &theme,
        None,
    );
    assert!(consumed);
    assert!(win.is_recording());

    // Release ShiftLeft BEFORE ModifiersChanged arrives (host still passes stale `shift`).
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            None,
            false,
            shift,
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    // Press Escape while host still has stale `shift`: must cancel, NOT bind Shift+Escape.
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
            shift,
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(!win.is_recording());
}

#[test]
fn settings_and_dock_roundtrip_stage_config_keybinds_and_palette_shortcuts() {
    let mut cfg = StageLiveConfig {
        dock: crate::dock::DockConfig {
            side: DockSide::Right,
            width: 310.0,
            collapsed: true,
            minimap_visible: false,
            show_hidden_terminals: true,
            group_sort: crate::dock::DockGroupSort::Active,
            row_style: glyph_ui::DockRowStyle::TwoLine,
        },
        ..StageLiveConfig::default()
    };
    let dock_chord = KeyChord::parse("Ctrl+Alt+D").unwrap();
    let minimap_chord = KeyChord::parse("Ctrl+Shift+M").unwrap();
    let settings_chord = KeyChord::parse("Ctrl+Alt+S").unwrap();
    cfg.keybinds
        .set_for(KeybindAction::ToggleDock, dock_chord, StageModKey::Super);
    cfg.keybinds.set_for(
        KeybindAction::ToggleMinimap,
        minimap_chord,
        StageModKey::Super,
    );
    cfg.keybinds.set_for(
        KeybindAction::ToggleSettings,
        settings_chord,
        StageModKey::Super,
    );

    let dir = std::env::temp_dir().join(format!("glyph3d-stui-integration-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp config dir");
    let tmp = dir.join("stage.json");
    crate::live_config::save_live_config(&tmp, &cfg).expect("save combined stage.json");
    let loaded =
        crate::live_config::StageLiveConfig::from_json_bytes(&std::fs::read(&tmp).unwrap())
            .map(|(c, _)| c)
            .expect("load combined stage.json");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(loaded, cfg);

    let reg = KeybindRegistry::new(StageModKey::Super, loaded.keybinds.clone());
    assert_eq!(
        reg.lookup_command(dock_chord.code, dock_chord.modifiers()),
        Some(crate::input::HostKeyCommand::ToggleDock)
    );
    assert_eq!(
        reg.lookup_command(minimap_chord.code, minimap_chord.modifiers()),
        Some(crate::input::HostKeyCommand::ToggleMinimap)
    );
    assert_eq!(
        reg.lookup_command(settings_chord.code, settings_chord.modifiers()),
        Some(crate::input::HostKeyCommand::ToggleSettings)
    );
    let super_only = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    assert_eq!(reg.lookup_command(KeyCode::KeyB, super_only), None);
    assert_eq!(reg.lookup_command(KeyCode::Backslash, super_only), None);
    assert_eq!(reg.lookup_command(KeyCode::KeyM, super_only), None);
    assert_eq!(reg.lookup_command(KeyCode::Comma, super_only), None);

    let mut palette = crate::palette::CommandPalette::new(StageModKey::Super);
    palette.refresh_shortcuts(&reg);
    let entries = palette.model().entries;
    let find_shortcut = |title: &str| {
        entries.iter().find_map(|e| match e {
            glyph_ui::PaletteEntry::Item {
                label, shortcut, ..
            } if label == title => Some(shortcut.clone()),
            _ => None,
        })
    };
    assert_eq!(
        find_shortcut("Open Settings").as_deref(),
        Some("Ctrl+Alt+S")
    );
    assert_eq!(
        find_shortcut("Toggle Dock Sidebar").as_deref(),
        Some("Ctrl+Alt+D")
    );
    assert_eq!(
        find_shortcut("Toggle Minimap").as_deref(),
        Some("Ctrl+Shift+M")
    );

    // Verify DockSidebarModel reflects SettingsWindow::is_open() cleanly.
    let mut win = SettingsWindow::new();
    let theme = ThemeTokens::dark();
    for open in [false, true] {
        if open {
            win.open();
        } else {
            win.close();
        }
        let dock_model = glyph_ui::DockSidebarModel {
            side: loaded.dock.side,
            output_name: "stage-0".to_owned(),
            workspaces: vec![(1, "1".to_owned(), true, false)],
            focused_title: "shell".to_owned(),
            projection_label: "2D".to_owned(),
            overview: false,
            fit_all_overview: false,
            minimap_visible: loaded.dock.minimap_visible,
            settings_open: win.is_open(),
            window_count: 1,
            notice: None,
            surfaces: Vec::new(),
            surface_scroll_px: 0.0,
            hidden_terminals: Vec::new(),
            hidden_scroll_px: 0.0,
            moving: false,
            resizing: false,
            ..glyph_ui::DockSidebarModel::default()
        };
        let dl = glyph_ui::build_dock_sidebar(&dock_model, (loaded.dock.width, 900.0), &theme);
        validate_draw_list(&dl).expect("dock sidebar draw list valid");
    }
}

#[test]
fn primary_modifier_switches_live_persists_and_resets_in_settings() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let mut reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Behavior);

    // 1. Cycle Primary Modifier Super -> Ctrl+Alt live via Settings Behavior & Dock tab.
    scroll_to_hit(
        &mut win,
        "settings:prop:next:keybinds.wm_mod",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let (_, out) = click_hit(
        &mut win,
        "settings:prop:next:keybinds.wm_mod",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        next,
        persist,
        clear_cli_wm_mod,
    } = out
    else {
        panic!("expected ApplyConfig for keybinds.wm_mod");
    };
    assert!(!persist);
    assert!(clear_cli_wm_mod);
    cfg = *next;
    assert_eq!(cfg.keybinds.wm_mod, Some(StageModKey::CtrlAlt));
    reg.set_wm_mod_and_config(StageModKey::CtrlAlt, cfg.keybinds.clone());

    // Palette shortcuts and Keybindings tab reflect Ctrl+Alt immediately.
    let mut palette = crate::palette::CommandPalette::new(StageModKey::Super);
    palette.refresh_shortcuts(&reg);
    let entries = palette.model().entries;
    let find_shortcut = |title: &str| {
        entries.iter().find_map(|e| match e {
            glyph_ui::PaletteEntry::Item {
                label, shortcut, ..
            } if label == title => Some(shortcut.clone()),
            _ => None,
        })
    };
    assert_eq!(find_shortcut("New Terminal").as_deref(), Some("Ctrl+Alt+T"));
    assert_eq!(
        find_shortcut("Toggle Dock Sidebar").as_deref(),
        Some("Ctrl+Alt+B")
    );
    assert_eq!(
        find_shortcut("Open 3D Repo").as_deref(),
        Some("Ctrl+Alt+Shift+B")
    );

    // 2. Persist through stage.json save/load round-trip.
    let dir = std::env::temp_dir().join(format!("glyph3d-wm-mod-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let tmp = dir.join("stage.json");
    crate::live_config::save_live_config(&tmp, &cfg).expect("save stage.json");
    let loaded =
        crate::live_config::StageLiveConfig::from_json_bytes(&std::fs::read(&tmp).unwrap())
            .map(|(c, _)| c)
            .expect("load stage.json");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(loaded.keybinds.wm_mod, Some(StageModKey::CtrlAlt));

    // 3. Reset on Primary Modifier restores Super (clearing wm_mod override + CLI override).
    let (_, rst) = click_hit(
        &mut win,
        "settings:prop:reset:keybinds.wm_mod",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        next,
        clear_cli_wm_mod,
        ..
    } = rst
    else {
        panic!("expected ApplyConfig on wm_mod reset");
    };
    assert_eq!(next.keybinds.wm_mod, None);
    assert!(clear_cli_wm_mod);

    // 4. Booting with CLI `--stage-mod ctrl-alt` while stage.json already has
    // `keybinds.wm_mod = Some(Super)`: UI must display active `Ctrl+Alt` (modified=true),
    // flipping must switch to Super + signal `clear_cli_wm_mod = true`, Reset/ResetAll must
    // restore `None` + `clear_cli_wm_mod = true`, while unrelated edits/Save keep CLI override.
    let mut cli_cfg = StageLiveConfig::default();
    cli_cfg.keybinds.wm_mod = Some(StageModKey::Super);
    let cli_reg = KeybindRegistry::new(StageModKey::CtrlAlt, cli_cfg.keybinds.clone());

    let m = win.model(&cli_cfg, &cli_reg, None);
    let SettingsPaneContent::Properties { rows } = m.pane else {
        panic!("expected Behavior properties pane");
    };
    let wm_row = rows
        .iter()
        .find(|r| r.key == "keybinds.wm_mod")
        .expect("keybinds.wm_mod row");
    assert!(
        wm_row.modified,
        "active Ctrl+Alt must show modified=true even when stage.json has wm_mod=super"
    );
    assert_eq!(
        wm_row.value,
        SettingsPropertyValue::Enum {
            value: "Ctrl+Alt".to_owned()
        }
    );

    let (_, flip) = click_hit(
        &mut win,
        "settings:prop:next:keybinds.wm_mod",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        next,
        clear_cli_wm_mod,
        ..
    } = flip
    else {
        panic!("expected ApplyConfig when flipping CLI CtrlAlt -> Super");
    };
    assert_eq!(next.keybinds.wm_mod, Some(StageModKey::Super));
    assert!(clear_cli_wm_mod);

    let (_, rst_prop) = click_hit(
        &mut win,
        "settings:prop:reset:keybinds.wm_mod",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        next,
        clear_cli_wm_mod,
        ..
    } = rst_prop
    else {
        panic!("expected ApplyConfig on wm_mod reset with CLI override");
    };
    assert_eq!(next.keybinds.wm_mod, None);
    assert!(clear_cli_wm_mod);

    let (_, rst_cli) = click_hit(
        &mut win,
        "settings:reset_all",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        next,
        clear_cli_wm_mod,
        ..
    } = rst_cli
    else {
        panic!("expected ApplyConfig on reset_all");
    };
    assert_eq!(next.keybinds.wm_mod, None);
    assert!(clear_cli_wm_mod);

    // Unrelated setting edit & Save preserve active CLI `--stage-mod` override.
    win.open_tab(SettingsTab::Behavior);
    scroll_to_hit(
        &mut win,
        "settings:prop:inc:dock.width",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let (_, dock_inc) = click_hit(
        &mut win,
        "settings:prop:inc:dock.width",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        clear_cli_wm_mod, ..
    } = dock_inc
    else {
        panic!("expected ApplyConfig on dock.width inc");
    };
    assert!(!clear_cli_wm_mod);

    let (_, save) = click_hit(
        &mut win,
        "settings:save",
        viewport,
        &cli_cfg,
        &cli_reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig {
        persist,
        clear_cli_wm_mod,
        ..
    } = save
    else {
        panic!("expected ApplyConfig on save");
    };
    assert!(persist);
    assert!(!clear_cli_wm_mod);
}

#[test]
fn fuzzy_match_score_ranks_exact_prefix_boundary_subsequence_and_multi_token() {
    let exact = fuzzy_match_score("dock.width", &[("dock.width", 40)]).unwrap();
    let prefix = fuzzy_match_score("dock", &[("dock.width", 40)]).unwrap();
    let boundary = fuzzy_match_score("width", &[("dock.width", 40)]).unwrap();
    let subseq = fuzzy_match_score("dkw", &[("dock.width", 40)]).unwrap();
    assert!(exact > prefix);
    assert!(prefix > boundary);
    assert!(boundary > subseq);
    assert!(subseq > 0);

    // Multi-token query matches across separate fields and rejects missing tokens.
    assert!(fuzzy_match_score("dock width", &[("Dock Sidebar Width", 50)]).is_some());
    assert!(fuzzy_match_score("super t", &[("Super+T", 50)]).is_some());
    assert!(fuzzy_match_score("dock zzz", &[("Dock Sidebar Width", 50)]).is_none());

    // UTF-8 multi-byte queries never panic.
    assert!(fuzzy_match_score("café", &[("Café Theme", 50)]).is_some());
    assert!(fuzzy_match_score("日本語", &[("Dock Width", 50)]).is_none());
}

#[test]
fn fuzzy_search_across_keybindings_and_properties_ranks_scopes_and_edits_in_place() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let mut reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open();
    assert!(win.is_search_focused());

    // 1. Search by keybinding chord `"super+t"` ranks New Terminal #1.
    assert_eq!(win.handle_text("super+t"), SettingsOutcome::Redraw);
    let m = win.model(&cfg, &reg, None);
    let SettingsPaneContent::SearchResults { rows, .. } = &m.pane else {
        panic!("expected unified SearchResults pane");
    };
    assert!(!rows.is_empty());
    assert!(matches!(
        &rows[0],
        SettingsSearchItem::Keybind(kb) if kb.action_id == "spawn_terminal"
    ));

    // 2. Search `"shift+b"` ranks Open 3D Repo #1.
    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("shift+b");
    let m = win.model(&cfg, &reg, None);
    let SettingsPaneContent::SearchResults { rows, .. } = &m.pane else {
        panic!("expected SearchResults for shift+b");
    };
    assert!(matches!(
        &rows[0],
        SettingsSearchItem::Keybind(kb) if kb.action_id == "spawn_repo_scene"
    ));

    // 3. Cross-category search `"minimap"` matches BOTH keybind + property, updates left tab
    // badge counts, and allows in-place toggle + in-place live keybind recording!
    win.handle_key_event(
        Some(KeyCode::KeyU),
        &Key::Character("u".into()),
        None,
        true,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
        &cfg,
        &reg,
    );
    win.handle_text("minimap");
    let m = win.model(&cfg, &reg, None);
    assert_eq!(m.search.query, "minimap");
    assert!(m.search.scope_all);
    assert!(m.search.match_count >= 2);
    let kb_tab = m.tabs.iter().find(|t| t.id == "keybindings").unwrap();
    let behav_tab = m.tabs.iter().find(|t| t.id == "behavior").unwrap();
    assert!(kb_tab.count >= 1);
    assert!(behav_tab.count >= 1);

    let (_, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&dl).expect("minimap SearchResults draw list valid");

    // Toggle Show Workspace Minimap property in-place directly from SearchResults.
    let (_, tog) = click_hit(
        &mut win,
        "settings:prop:toggle:dock.minimap_visible",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = tog else {
        panic!("expected ApplyConfig toggling dock.minimap_visible inside search results");
    };
    cfg = *next;
    assert!(!cfg.dock.minimap_visible);
    assert_eq!(win.search_query(), "minimap");

    // Start live keybind recording directly inside SearchResults and commit a new chord.
    let (_, rec_start) = click_hit(
        &mut win,
        "settings:kb:rec:toggle_minimap",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(rec_start, SettingsOutcome::Redraw);
    assert!(win.is_recording());
    let (_, rec_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&rec_dl).expect("recording inside SearchResults validates");

    let ctrl_alt = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };
    win.handle_modifiers(ctrl_alt);
    win.handle_key_event(
        Some(KeyCode::KeyM),
        &Key::Character("m".into()),
        Some("m"),
        true,
        ctrl_alt,
        &cfg,
        &reg,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = win.handle_key_event(
        Some(KeyCode::KeyM),
        &Key::Character("m".into()),
        None,
        false,
        ctrl_alt,
        &cfg,
        &reg,
    ) else {
        panic!("expected ApplyConfig committing keybind inside search results");
    };
    cfg = *next;
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.keybinds.clone());
    assert_eq!(reg.display_for(KeybindAction::ToggleMinimap), "Ctrl+Alt+M");
    assert_eq!(win.search_query(), "minimap");

    // 4. Clicking a left tab scopes search to that tab; clicking All restores cross-category.
    let (_, scoped) = click_hit(
        &mut win,
        "settings:tab:behavior",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(scoped, SettingsOutcome::Redraw);
    let m_scoped = win.model(&cfg, &reg, None);
    assert!(!m_scoped.search.scope_all);
    assert!(matches!(
        m_scoped.pane,
        SettingsPaneContent::Properties { .. }
    ));
    let (_, scoped_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&scoped_dl).expect("scoped search draw list valid");

    let (_, all_again) = click_hit(
        &mut win,
        "settings:search:scope_all",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(all_again, SettingsOutcome::Redraw);
    assert!(win.model(&cfg, &reg, None).search.scope_all);

    // 5. Search by config key (`dock.width`) and current value (`240px`) works.
    let (_, cleared) = click_hit(
        &mut win,
        "settings:search:clear",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(cleared, SettingsOutcome::Redraw);
    assert!(win.search_query().is_empty());

    win.handle_text("240px");
    let m_val = win.model(&cfg, &reg, None);
    let SettingsPaneContent::SearchResults { rows, .. } = &m_val.pane else {
        panic!("expected SearchResults for value search");
    };
    assert!(rows.iter().any(|item| matches!(
        item,
        SettingsSearchItem::Property { row, .. } if row.key == "dock.width"
    )));

    // 6. Zero-match query renders clean empty state and passes draw-list validation.
    win.handle_text("zzzz_no_match");
    let m_empty = win.model(&cfg, &reg, None);
    assert_eq!(m_empty.search.match_count, 0);
    let (_, empty_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&empty_dl).expect("empty search draw list valid");
    assert!(empty_dl
        .texts
        .iter()
        .any(|t| t.text == "No matching settings or keybindings"));
}

#[test]
fn search_escape_cascade_scroll_reset_utf8_and_blur_work() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Keybindings);

    // Scroll down first, then typing into search must reset scroll_px to 0.
    let now = std::time::Instant::now();
    let _ = win.handle_scroll(
        Vec2::new(720.0, 450.0),
        viewport,
        VerticalWheel::Lines(3.0),
        now,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.scroll_px() > 0.0);
    win.handle_text("dock");
    assert_eq!(win.scroll_px(), 0.0);

    // UTF-8 IME text append and Backspace pop one full scalar cleanly.
    win.handle_text("é");
    assert_eq!(win.search_query(), "docké");
    win.handle_key_event(
        Some(KeyCode::Backspace),
        &Key::Named(NamedKey::Backspace),
        None,
        true,
        Modifiers::default(),
        &cfg,
        &reg,
    );
    assert_eq!(win.search_query(), "dock");

    // Blur clears search_focused cursor highlight while keeping query; `/` or Ctrl+F re-focuses.
    assert!(win.on_blur());
    assert!(!win.is_search_focused());
    assert_eq!(win.search_query(), "dock");
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Slash),
            &Key::Character("/".into()),
            Some("/"),
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(win.is_search_focused());
    assert_eq!(win.search_query(), "dock");

    // 4-step Escape cascade:
    // (1) Recording active -> Esc cancels recording only.
    scroll_to_hit(
        &mut win,
        "settings:kb:rec:toggle_dock",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let _ = click_hit(
        &mut win,
        "settings:kb:rec:toggle_dock",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_recording());
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(!win.is_recording());
    assert_eq!(win.search_query(), "dock");
    assert!(win.is_open());

    // (2) Property text edit active -> Esc cancels edit only.
    scroll_to_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(!win.is_editing_text());
    assert_eq!(win.search_query(), "dock");
    assert!(win.is_open());

    // (3) Non-empty search query -> Esc clears search query (keeps Settings open).
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Redraw
    );
    assert!(win.search_query().is_empty());
    assert!(win.is_open());

    // (4) Empty search query -> Esc closes Settings window.
    assert_eq!(
        win.handle_key_event(
            Some(KeyCode::Escape),
            &Key::Named(NamedKey::Escape),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ),
        SettingsOutcome::Closed
    );
    assert!(!win.is_open());
}

#[test]
fn search_precision_and_transient_recorder_editor_cleanup_regressions() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let mut reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Colors);

    // 1. `"minimap"` matches ONLY the 2 minimap items (Toggle Minimap + Show Minimap),
    // never dumping all 16 Behavior properties via loose category keywords.
    win.handle_text("minimap");
    let m_mini = win.model(&cfg, &reg, None);
    assert_eq!(m_mini.search.match_count, 2);
    let kb_tab = m_mini.tabs.iter().find(|t| t.id == "keybindings").unwrap();
    let behav_tab = m_mini.tabs.iter().find(|t| t.id == "behavior").unwrap();
    assert_eq!(kb_tab.count, 1);
    assert_eq!(behav_tab.count, 1);

    // 2. Starting recording inside SearchResults while underlying tab is Colors, then
    // clicking `[×]` clear must clear `recorder` so it never invisibly hijacks keys on Colors.
    let _ = click_hit(
        &mut win,
        "settings:kb:rec:toggle_minimap",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_recording());
    let (_, cleared) = click_hit(
        &mut win,
        "settings:search:clear",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(cleared, SettingsOutcome::Redraw);
    assert!(!win.is_recording());
    assert!(!win.is_editing_text());

    // 3. `"dock"` matches only actual dock items (1 keybind + 7 dock properties = 8),
    // never matching all 38 keybindings or all Behavior properties.
    win.handle_text("dock");
    let m_dock = win.model(&cfg, &reg, None);
    let kb_dock = m_dock.tabs.iter().find(|t| t.id == "keybindings").unwrap();
    let behav_dock = m_dock.tabs.iter().find(|t| t.id == "behavior").unwrap();
    assert_eq!(kb_dock.count, 1);
    assert_eq!(behav_dock.count, 7);
    assert_eq!(m_dock.search.match_count, 8);

    // Category prefix queries still match their whole category cleanly.
    win.open_tab(SettingsTab::Colors);
    win.handle_text("behavior");
    assert_eq!(
        win.model(&cfg, &reg, None).search.match_count,
        Setting::for_tab(SettingsTab::Behavior).count()
    );
    win.open_tab(SettingsTab::Colors);
    win.handle_text("keybind");
    let m_kb = win.model(&cfg, &reg, None);
    let kb_only = m_kb.tabs.iter().find(|t| t.id == "keybindings").unwrap();
    let behav_kb = m_kb.tabs.iter().find(|t| t.id == "behavior").unwrap();
    assert_eq!(kb_only.count, KeybindAction::ALL.len());
    // `keybinds.wm_mod` (Primary Modifier) also legitimately matches `"keybind"`.
    assert_eq!(behav_kb.count, 1);
    assert_eq!(m_kb.search.match_count, KeybindAction::ALL.len() + 1);

    // `"palette"` surfaces `palette.width` and `palette.height` in Geometry and adjusts live.
    win.open_tab(SettingsTab::Colors);
    win.handle_text("palette");
    let (_, pal_inc) = click_hit(
        &mut win,
        "settings:prop:inc:palette.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = pal_inc else {
        panic!("expected ApplyConfig for palette.width inc");
    };
    cfg = *next;
    assert!((cfg.palette.width - 600.0).abs() < 1e-3);
    let (_, pal_h_dec) = click_hit(
        &mut win,
        "settings:prop:dec:palette.height",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = pal_h_dec else {
        panic!("expected ApplyConfig for palette.height dec");
    };
    cfg = *next;
    assert!((cfg.palette.height - 500.0).abs() < 1e-3);
    win.open_tab(SettingsTab::Colors);

    // 4. Clicking any property control (`toggle`, `next`, `inc`, `reset`) inside unified
    // SearchResults cancels active recording; clicking `kb:reset` cancels active text edit;
    // clicking `scope_all` cancels active recording/editing.
    win.open_tab(SettingsTab::Keybindings);
    win.handle_text("dock");
    for hit_id in [
        "settings:prop:toggle:dock.collapsed",
        "settings:prop:next:dock.side",
        "settings:prop:inc:dock.width",
        "settings:prop:reset:dock.width",
    ] {
        scroll_to_hit(
            &mut win,
            "settings:kb:rec:toggle_dock",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let _ = click_hit(
            &mut win,
            "settings:kb:rec:toggle_dock",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_recording(), "recorder active before {hit_id}");
        scroll_to_hit(&mut win, hit_id, viewport, &cfg, &reg, &theme);
        let (_, out) = click_hit(&mut win, hit_id, viewport, &cfg, &reg, &theme);
        if let SettingsOutcome::ApplyConfig { next, .. } = out {
            cfg = *next;
        }
        assert!(!win.is_recording(), "{hit_id} must clear active recorder");
    }

    // Active text editor is cleared by clicking a keybind reset button.
    cfg.keybinds.set_for(
        KeybindAction::ToggleDock,
        KeyChord::parse("Ctrl+Alt+D").unwrap(),
        StageModKey::Super,
    );
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.keybinds.clone());
    scroll_to_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    scroll_to_hit(
        &mut win,
        "settings:kb:reset:toggle_dock",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let _ = click_hit(
        &mut win,
        "settings:kb:reset:toggle_dock",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(!win.is_editing_text());

    // Clicking `scope_all` clears active editing on a scoped tab.
    let _ = click_hit(
        &mut win,
        "settings:tab:behavior",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:dock.width",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    let _ = click_hit(
        &mut win,
        "settings:search:scope_all",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(!win.is_editing_text());
}

#[test]
fn settings_search_finds_kill_focused_by_label_and_shortcut() {
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Keybindings);

    // Search by "kill" must surface `kill_focused`.
    for ch in "kill".chars() {
        let s = ch.to_string();
        let _ = win.handle_text(&s);
    }
    let (_, dl_kill) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
    validate_draw_list(&dl_kill).expect("settings kill search valid");
    assert!(
        dl_kill
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:kb:rec:kill_focused"),
        "search 'kill' must list KillFocused keybind row"
    );

    // Clear and search by shortcut ("super+x" / "cmd+x") must also surface `kill_focused`.
    let _ = click_hit(
        &mut win,
        "settings:search:clear",
        (1440.0, 900.0),
        &cfg,
        &reg,
        &theme,
    );
    let shortcut_query = reg
        .display_for(KeybindAction::KillFocused)
        .to_ascii_lowercase();
    let _ = win.handle_text(&shortcut_query);
    let (_, dl_key) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
    validate_draw_list(&dl_key).expect("settings shortcut search valid");
    assert!(
        dl_key
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:kb:rec:kill_focused"),
        "search '{shortcut_query}' must list KillFocused keybind row"
    );
}

#[test]
fn settings_search_finds_split_keybinds_fit_all_and_3d_camera_props() {
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Keybindings);

    // Search "split" surfaces both Mod+D and Mod+Shift+D keybinds.
    let _ = win.handle_text("split");
    let (_, dl_split) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
    validate_draw_list(&dl_split).expect("split search valid");
    assert!(dl_split
        .hit_boxes
        .iter()
        .any(|h| h.id == "settings:kb:rec:split_terminal_vertical"));
    assert!(dl_split
        .hit_boxes
        .iter()
        .any(|h| h.id == "settings:kb:rec:split_terminal_horizontal"));

    // Clear and search "yaw" across all tabs surfaces `compose.perspective_yaw_deg`.
    let _ = click_hit(
        &mut win,
        "settings:search:clear",
        (1440.0, 900.0),
        &cfg,
        &reg,
        &theme,
    );
    let _ = win.handle_text("yaw");
    let (_, dl_yaw) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
    validate_draw_list(&dl_yaw).expect("yaw search valid");
    assert!(dl_yaw
        .hit_boxes
        .iter()
        .any(|h| h.id == "settings:prop:inc:compose.perspective_yaw_deg"));

    // Clear and search "navigation" surfaces `wm.navigation_mode`, and stepping cycles
    // Camera Pan <-> Row Slide cleanly.
    let mut cfg = cfg;
    let _ = click_hit(
        &mut win,
        "settings:search:clear",
        (1440.0, 900.0),
        &cfg,
        &reg,
        &theme,
    );
    let _ = win.handle_text("navigation");
    let (_, dl_nav) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
    validate_draw_list(&dl_nav).expect("navigation search valid");
    assert!(dl_nav
        .hit_boxes
        .iter()
        .any(|h| h.id == "settings:prop:next:wm.navigation_mode"));
    let (_, outcome) = click_hit(
        &mut win,
        "settings:prop:next:wm.navigation_mode",
        (1440.0, 900.0),
        &cfg,
        &reg,
        &theme,
    );
    match outcome {
        SettingsOutcome::ApplyConfig { next, .. } => {
            assert_eq!(next.wm.navigation_mode, NavigationMode::RowSlide);
            cfg = *next;
        }
        other => panic!("expected ApplyConfig for wm.navigation_mode, got {other:?}"),
    }
    assert_eq!(cfg.wm.navigation_mode, NavigationMode::RowSlide);
}

#[test]
fn yield_to_overlay_clears_recording_inline_edit_and_search_focus() {
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let viewport = (1440.0, 900.0);

    // 1. Active keybind recorder + search focus cleared cleanly.
    let mut win = SettingsWindow::new();
    win.open();
    assert!(win.is_search_focused());
    let _ = click_hit(
        &mut win,
        "settings:kb:rec:focus_left",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_recording());
    assert!(win.yield_to_overlay());
    assert!(!win.is_recording());
    assert!(!win.is_search_focused());
    assert!(win.is_open(), "Settings stays open while yielding focus");

    // 2. Active inline property text editor cleared cleanly.
    win.open_tab(SettingsTab::Geometry);
    let _ = click_hit(
        &mut win,
        "settings:prop:edit:wm.gap",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(win.is_editing_text());
    assert!(win.yield_to_overlay());
    assert!(!win.is_editing_text());
    assert!(!win.is_search_focused());
}

#[test]
fn fonts_tab_consolidates_all_font_and_text_settings_with_isolated_reset_and_smooth_scroll() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();

    assert_eq!(SettingsTab::parse("fonts"), Some(SettingsTab::Fonts));
    assert_eq!(SettingsTab::parse("typography"), Some(SettingsTab::Fonts));

    let keys: Vec<&str> = Setting::for_tab(SettingsTab::Fonts)
        .map(|s| s.key)
        .collect();
    assert_eq!(
        keys,
        vec![
            "terminal.cell_height",
            "viewer.text_scale",
            "theme.font_px",
            "compose.font_family",
            "compose.font_weight",
            "compose.text_gamma",
            "compose.text_softness",
        ]
    );

    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Fonts);
    let (_, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&dl).expect("fonts tab draw list valid");
    let clip = &dl.clips[0];
    assert!(clip.texts.iter().any(|t| t.text == "FONT SIZES"));
    assert!(clip.texts.iter().any(|t| t.text == "TEXT RENDERING"));

    // Customize a Fonts setting + an unrelated Geometry setting; Reset Tab on Fonts resets only Fonts.
    cfg.terminal.cell_height = 28.0;
    cfg.compose.text_gamma = 1.25;
    cfg.wm.gap = 30.0;
    let (_, rst) = click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
    let SettingsOutcome::ApplyConfig { next, .. } = rst else {
        panic!("expected ApplyConfig on Fonts reset_tab");
    };
    assert_eq!(
        next.terminal.cell_height,
        StageLiveConfig::default().terminal.cell_height
    );
    assert_eq!(
        next.compose.text_gamma,
        StageLiveConfig::default().compose.text_gamma
    );
    assert!((next.wm.gap - 30.0).abs() < 1e-3);

    // Trackpad pixel scroll is 1:1 immediate; discrete line scroll glides smoothly to 0 Hz idle.
    win.open_tab(SettingsTab::Keybindings);
    let (rect, _) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    let inside = Vec2::new(rect.x + rect.width * 0.65, rect.y + rect.height * 0.5);
    let now = std::time::Instant::now();
    assert_eq!(
        win.handle_scroll(
            inside,
            viewport,
            VerticalWheel::Pixels(42.5),
            now,
            &cfg,
            &reg,
            &theme
        ),
        (true, true)
    );
    assert!((win.scroll_px() - 42.5).abs() < 1e-3);
    assert_eq!(win.step_scroll(1.0 / 60.0), (false, false));

    assert_eq!(
        win.handle_scroll(
            inside,
            viewport,
            VerticalWheel::Lines(1.0),
            now,
            &cfg,
            &reg,
            &theme
        ),
        (true, true)
    );
    assert!(win.scroll_px() > 42.5);
    let mut steps = 0;
    loop {
        let (_, anim) = win.step_scroll(1.0 / 60.0);
        steps += 1;
        assert!(steps < 30, "settings scroll should settle briskly");
        if !anim {
            break;
        }
    }
    assert_eq!(win.step_scroll(1.0 / 60.0), (false, false));
}

#[test]
fn clicking_scrollable_pane_background_commits_active_inline_text_edit() {
    let viewport = (1440.0, 900.0);
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();

    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Fonts);
    let (rect, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    let (_, start_edit) = click_hit(
        &mut win,
        "settings:prop:edit:terminal.cell_height",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert_eq!(start_edit, SettingsOutcome::Redraw);
    assert!(win.is_editing_text());

    // Replace text with "24" and click blank row label space inside the scrolled pane: must commit.
    let _ = win.clear_active_text();
    assert_eq!(win.handle_text("24"), SettingsOutcome::Redraw);
    let clip = dl.clips[0].rect;
    let label_bg_pt = Vec2::new(rect.x + clip[0] + 18.0, rect.y + clip[1] + 40.0);
    let (consumed, outcome) = win.handle_mouse_press(
        label_bg_pt,
        viewport,
        MouseButton::Left,
        Modifiers::default(),
        &cfg,
        &reg,
        &theme,
        None,
    );
    assert!(consumed);
    assert!(!win.is_editing_text());
    let SettingsOutcome::ApplyConfig { next, .. } = outcome else {
        panic!(
            "expected ApplyConfig when committing edit via pane background click, got {outcome:?}"
        );
    };
    assert!((next.terminal.cell_height - 24.0).abs() < 1e-3);
}

#[test]
fn gpu_scrolled_settings_dock_and_guide_render_clipped_with_scrollbars() {
    use glyph_compose::{ComposeFrame, HudLayerDraw, StageCamera, StageCompositor};
    use glyph_ui::{
        build_dock_sidebar_with_bounds, DockHiddenTerminalEntry, DockSidebarModel, ThemeTokens,
        UiDrawList,
    };
    use glyph_wm::{LayerSurfaceId, OutputId, Rect2D};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, wgpu::TextureFormat::Rgba8UnormSrgb);
    let theme = ThemeTokens::dark();
    let proof_dir = std::env::var_os("GLYPH_UI_PROOF_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &proof_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    let render_hud =
        |comp: &mut StageCompositor, name: &str, w: u32, h: u32, rect: Rect2D, dl: &UiDrawList| {
            validate_draw_list(dl).unwrap_or_else(|e| panic!("{name}: invalid draw list: {e}"));
            let hud_layers = [HudLayerDraw {
                layer_id: LayerSurfaceId(900),
                rect,
                draw_list: dl,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: StageCamera {
                    target: glam::Vec3::new(w as f32 * 0.5, -(h as f32) * 0.5, 0.0),
                    ..StageCamera::default()
                },
                clear_color: [0.04, 0.05, 0.08, 1.0],
                windows: &[],
                hud_layers: &hud_layers,
                drag_hint: None,
                glyph_mode: None,
            };
            let rgba = comp.render_to_rgba(&gpu, w, h, &frame);
            if let Some(dir) = &proof_dir {
                let img =
                    image::RgbaImage::from_raw(w, h, rgba.clone()).expect("valid rgba buffer");
                img.save(dir.join(format!("{name}.png")))
                    .expect("save proof png");
            }
            let px = |x: u32, y: u32| -> [u8; 4] {
                let i = ((y * w + x) * 4) as usize;
                [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
            };
            let bg = px(1, 1);

            // Every clip viewport must contain rendered pixels different from the clear color.
            assert!(
                !dl.clips.is_empty(),
                "{name}: expected at least one UiClipRegion"
            );
            for (ci, clip) in dl.clips.iter().enumerate() {
                let x0 = (rect.x + clip.rect[0]).round().max(0.0) as u32;
                let y0 = (rect.y + clip.rect[1]).round().max(0.0) as u32;
                let x1 = ((rect.x + clip.rect[0] + clip.rect[2]).round() as u32).min(w);
                let y1 = ((rect.y + clip.rect[1] + clip.rect[3]).round() as u32).min(h);
                let mut non_bg = 0usize;
                for y in y0..y1 {
                    for x in x0..x1 {
                        if px(x, y) != bg {
                            non_bg += 1;
                        }
                    }
                }
                assert!(
                non_bg > 200,
                "{name} clip[{ci}]: expected rendered content inside clip rect, got {non_bg} px"
            );
            }

            // Zero pixels may bleed outside the card bounds (+2px AA tolerance).
            let cx0 = (rect.x.floor() as i32 - 2).max(0) as u32;
            let cy0 = (rect.y.floor() as i32 - 2).max(0) as u32;
            let cx1 = ((rect.x + rect.width).ceil() as u32 + 2).min(w);
            let cy1 = ((rect.y + rect.height).ceil() as u32 + 2).min(h);
            let mut bleed = 0usize;
            for y in 0..h {
                for x in 0..w {
                    if (x < cx0 || x >= cx1 || y < cy0 || y >= cy1) && px(x, y) != bg {
                        bleed += 1;
                    }
                }
            }
            assert_eq!(bleed, 0, "{name}: found {bleed} leaked pixels outside card");
        };

    // 1. Settings: Fonts & Text tab (inline subsection headers).
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let mut settings = SettingsWindow::new();
    settings.open_tab(SettingsTab::Fonts);
    let (s_rect, s_fonts_dl) = settings.build_draw_list((960.0, 680.0), &cfg, &reg, &theme, None);
    render_hud(&mut comp, "settings-fonts", 960, 680, s_rect, &s_fonts_dl);

    // 2. Settings: Layout & 3D tab scrolled mid-pixel with slim scrollbar.
    settings.open_tab(SettingsTab::Geometry);
    let (s_rect, _) = settings.build_draw_list((960.0, 680.0), &cfg, &reg, &theme, None);
    let inside_s = Vec2::new(
        s_rect.x + s_rect.width * 0.65,
        s_rect.y + s_rect.height * 0.5,
    );
    let _ = settings.handle_scroll(
        inside_s,
        (960.0, 680.0),
        VerticalWheel::Pixels(47.5),
        std::time::Instant::now(),
        &cfg,
        &reg,
        &theme,
    );
    let (s_rect, s_layout_dl) = settings.build_draw_list((960.0, 680.0), &cfg, &reg, &theme, None);
    render_hud(
        &mut comp,
        "settings-layout-scrolled",
        960,
        680,
        s_rect,
        &s_layout_dl,
    );

    // 3. Dock Sidebar: overflowing GROUPS scrolled mid-pixel with slim scrollbar.
    let mut hidden_rows = vec![DockHiddenTerminalEntry {
        termd_id: "default".into(),
        title: "default".into(),
        group: Some(false),
        open: true,
        ..DockHiddenTerminalEntry::default()
    }];
    hidden_rows.extend((0..20).map(|i| DockHiddenTerminalEntry {
        termd_id: format!("term-{i:02}"),
        title: format!("agent-session-{i:02}"),
        subtitle: format!("/workspace/proj-{i:02}"),
        open: i % 3 == 0,
        indented: true,
        ..DockHiddenTerminalEntry::default()
    }));
    let dock_model = DockSidebarModel {
        hidden_terminals: hidden_rows,
        hidden_scroll_px: 34.5,
        ..DockSidebarModel::default()
    };
    let (dock_dl, dock_bounds) =
        build_dock_sidebar_with_bounds(&dock_model, (260.0, 560.0), &theme);
    assert!(dock_bounds.hidden_terminals.max_scroll_px() > 40.0);
    render_hud(
        &mut comp,
        "dock-scrolled",
        320,
        600,
        Rect2D::new(20.0, 20.0, 260.0, 560.0),
        &dock_dl,
    );

    // 4. User Guide: overflowing left TOC rail + mid-pixel scrolled body with dual scrollbars.
    let mut md = String::new();
    for s in 1..=20 {
        md.push_str(&format!("## Section {s:02} Topic\n\n"));
        if s == 1 {
            for l in 1..=36 {
                md.push_str(&format!(
                    "- Guide line {l:02} covering [Stage Docs](https://example.org/{l}) smooth clipping.\n"
                ));
            }
        } else {
            md.push_str(&format!("Summary notes for section {s}.\n\n"));
        }
    }
    let mut guide = crate::guide::GuideWindow::from_markdown(&md);
    guide.open();
    let (g_rect, g_init_dl) = guide.build_draw_list((920.0, 480.0), &theme);
    let sb_hb = g_init_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "guide:sidebar")
        .expect("guide:sidebar");
    let body_hb = g_init_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "guide:body")
        .expect("guide:body");
    let now = std::time::Instant::now();
    let _ = guide.handle_scroll(
        Vec2::new(
            g_rect.x + sb_hb.rect[0] + 20.0,
            g_rect.y + sb_hb.rect[1] + 20.0,
        ),
        (920.0, 480.0),
        VerticalWheel::Pixels(48.5),
        now,
        &theme,
    );
    let _ = guide.handle_scroll(
        Vec2::new(
            g_rect.x + body_hb.rect[0] + 20.0,
            g_rect.y + body_hb.rect[1] + 20.0,
        ),
        (920.0, 480.0),
        VerticalWheel::Pixels(33.5),
        now,
        &theme,
    );
    let (g_rect, g_dl) = guide.build_draw_list((920.0, 480.0), &theme);
    assert_eq!(g_dl.clips.len(), 2);
    render_hud(&mut comp, "guide-scrolled", 920, 480, g_rect, &g_dl);
}

#[test]
fn color_picker_toggles_drags_hsv_and_applies_preset_swatch_live() {
    // Round-trip sanity check for glyph_ui::Color::to_hsv <-> from_hsv.
    for rgb in [
        [0.46, 0.70, 0.95],
        [0.96, 0.44, 0.34],
        [0.05, 0.06, 0.09],
        [0.91, 0.93, 0.97],
    ] {
        let [h, s, v] = Color([rgb[0], rgb[1], rgb[2], 1.0]).to_hsv();
        let back = Color::from_hsv(h, s, v, 1.0).0;
        for i in 0..3 {
            assert!(
                (rgb[i] - back[i]).abs() < 1e-3,
                "hsv round-trip mismatch {rgb:?} -> {back:?}"
            );
        }
    }

    let viewport = (1280.0, 820.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::default());
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Colors);

    // Click swatch to open inline HSV+A picker.
    let (consumed, out) = click_hit(
        &mut win,
        "settings:prop:picker:theme.accent",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(consumed);
    assert_eq!(out, SettingsOutcome::Redraw);
    let (rect, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
    validate_draw_list(&dl).expect("expanded color picker draw list valid");
    for ch in ['h', 's', 'v', 'a'] {
        assert!(dl
            .hit_boxes
            .iter()
            .any(|h| h.id == format!("settings:color:theme.accent:{ch}")));
    }

    // Drag hue slider to midpoint (~180°).
    let h_hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "settings:color:theme.accent:h")
        .unwrap();
    let press_pt = Vec2::new(
        rect.x + h_hb.rect[0] + h_hb.rect[2] * 0.5,
        rect.y + h_hb.rect[1] + h_hb.rect[3] * 0.5,
    );
    let (consumed, out) = win.handle_mouse_press(
        press_pt,
        viewport,
        MouseButton::Left,
        Modifiers::default(),
        &cfg,
        &reg,
        &theme,
        None,
    );
    assert!(consumed);
    if let SettingsOutcome::ApplyConfig { next, persist, .. } = out {
        assert!(!persist);
        cfg = *next;
    } else {
        panic!("expected ApplyConfig from hue press, got {out:?}");
    }
    let drag_pt = Vec2::new(rect.x + h_hb.rect[0] + h_hb.rect[2] * 0.1, press_pt.y);
    let drag_out = win
        .handle_color_drag(drag_pt, viewport, &cfg)
        .expect("drag should update color");
    if let SettingsOutcome::ApplyConfig { next, persist, .. } = drag_out {
        assert!(!persist);
        assert_ne!(next.theme.accent, cfg.theme.accent);
        cfg = *next;
    } else {
        panic!("expected ApplyConfig from hue drag");
    }
    assert!(win.handle_mouse_release(MouseButton::Left));

    // Click preset swatch (coral #f57057).
    scroll_to_hit(
        &mut win,
        "settings:color:theme.accent:swatch:f57057",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let (consumed, out) = click_hit(
        &mut win,
        "settings:color:theme.accent:swatch:f57057",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    assert!(consumed);
    if let SettingsOutcome::ApplyConfig { next, persist, .. } = out {
        assert!(!persist);
        assert!((next.theme.accent.0[0] - (0xf5 as f32 / 255.0)).abs() < 1e-3);
        assert!((next.theme.accent.0[3] - cfg.theme.accent.0[3]).abs() < 1e-3);
    } else {
        panic!("expected ApplyConfig from preset swatch");
    }
}

#[test]
fn pane_display_polish_settings_edit_validate_and_reset_in_geometry_tab() {
    let viewport = (1440.0, 900.0);
    let mut cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let theme = ThemeTokens::dark();
    let mut win = SettingsWindow::new();
    win.open_tab(SettingsTab::Geometry);

    // 1. Step focus_border_width (1.5 -> 2.0), focus_glow_width (2.75 -> 3.0),
    //    focus_glow_alpha (0.22 -> 0.27), compose.unfocused_dim (0.0 -> 0.05).
    for (hit_id, check) in [
        (
            "settings:prop:inc:theme.focus_border_width",
            (|c: &StageLiveConfig| (c.theme.focus_border_width - 2.0).abs() < 1e-3)
                as fn(&StageLiveConfig) -> bool,
        ),
        ("settings:prop:inc:theme.focus_glow_width", |c| {
            (c.theme.focus_glow_width - 3.0).abs() < 1e-3
        }),
        ("settings:prop:inc:theme.focus_glow_alpha", |c| {
            (c.theme.focus_glow_alpha - 0.27).abs() < 1e-3
        }),
        ("settings:prop:inc:compose.unfocused_dim", |c| {
            (c.compose.unfocused_dim - 0.05).abs() < 1e-3
        }),
    ] {
        scroll_to_hit(&mut win, hit_id, viewport, &cfg, &reg, &theme);
        let (_, out) = click_hit(&mut win, hit_id, viewport, &cfg, &reg, &theme);
        let SettingsOutcome::ApplyConfig { next, .. } = out else {
            panic!("expected ApplyConfig for {hit_id}");
        };
        cfg = *next;
        assert!(check(&cfg), "unexpected value after {hit_id}");
    }

    // 2. Toggle compose.floating_shadow (true -> false).
    scroll_to_hit(
        &mut win,
        "settings:prop:toggle:compose.floating_shadow",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let (_, out) = click_hit(
        &mut win,
        "settings:prop:toggle:compose.floating_shadow",
        viewport,
        &cfg,
        &reg,
        &theme,
    );
    let SettingsOutcome::ApplyConfig { next, .. } = out else {
        panic!("expected ApplyConfig for compose.floating_shadow");
    };
    cfg = *next;
    assert!(!cfg.compose.floating_shadow);

    // 3. Reset Geometry tab restores all 5 pane display polish settings to defaults.
    let (_, rst) = click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
    let SettingsOutcome::ApplyConfig { next, .. } = rst else {
        panic!("expected ApplyConfig on Geometry reset_tab");
    };
    let def = StageLiveConfig::default();
    assert!((next.theme.focus_border_width - def.theme.focus_border_width).abs() < 1e-4);
    assert!((next.theme.focus_glow_width - def.theme.focus_glow_width).abs() < 1e-4);
    assert!((next.theme.focus_glow_alpha - def.theme.focus_glow_alpha).abs() < 1e-4);
    assert!((next.compose.unfocused_dim - def.compose.unfocused_dim).abs() < 1e-4);
    assert_eq!(next.compose.floating_shadow, def.compose.floating_shadow);
}
