use super::chord::is_supported_keycode;
use super::*;

#[test]
fn key_chord_supports_all_modifiers_and_roundtrips_display_and_json() {
    let cases = [
        (
            KeyChord {
                ctrl: true,
                alt: true,
                shift: true,
                super_key: true,
                code: KeyCode::KeyS,
            },
            "Ctrl+Alt+Shift+Super+S",
        ),
        (
            KeyChord {
                ctrl: false,
                alt: false,
                shift: false,
                super_key: true,
                code: KeyCode::Comma,
            },
            "Super+,",
        ),
        (
            KeyChord {
                ctrl: false,
                alt: false,
                shift: false,
                super_key: true,
                code: KeyCode::Backslash,
            },
            "Super+\\",
        ),
        (
            KeyChord {
                ctrl: false,
                alt: false,
                shift: false,
                super_key: false,
                code: KeyCode::F12,
            },
            "F12",
        ),
        (
            KeyChord {
                ctrl: true,
                alt: false,
                shift: true,
                super_key: false,
                code: KeyCode::ArrowLeft,
            },
            "Ctrl+Shift+Left",
        ),
        (
            KeyChord {
                ctrl: false,
                alt: true,
                shift: false,
                super_key: true,
                code: KeyCode::BracketRight,
            },
            "Alt+Super+]",
        ),
    ];

    let sup = KeyChord::super_label_for_macos(cfg!(target_os = "macos"));
    for (chord, expected) in cases {
        let display_expected = expected.replace("Super", sup);
        assert_eq!(chord.format_display(), display_expected);
        assert_eq!(chord.format_canonical(), expected);
        assert_eq!(
            KeyChord::parse(&display_expected).expect("parse display"),
            chord
        );
        assert_eq!(KeyChord::parse(expected).expect("parse canonical"), chord);
        let json = serde_json::to_string(&chord).expect("serialize");
        let parsed: KeyChord = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, chord);
    }

    // Alias spellings (Meta/Cmd/Control/KeyA/ArrowLeft).
    assert_eq!(
        KeyChord::parse("Control+Option+Meta+KeyK").unwrap(),
        KeyChord {
            ctrl: true,
            alt: true,
            shift: false,
            super_key: true,
            code: KeyCode::KeyK,
        }
    );
    // Rejects empty, duplicate modifiers, unknown keys, and standalone modifier keys.
    assert!(KeyChord::parse("").is_err());
    assert!(KeyChord::parse("Ctrl+Ctrl+K").is_err());
    assert!(KeyChord::parse("Hyper+K").is_err());
    assert!(KeyChord::parse("Ctrl+").is_err());
    assert!(KeyChord::new(KeyCode::ControlLeft, Modifiers::default()).is_err());
    assert!(KeyChord::new(KeyCode::SuperLeft, Modifiers::default()).is_err());
}

#[test]
fn registry_defaults_overrides_conflicts_and_reset_work() {
    let mut reg = KeybindRegistry::default_for(StageModKey::Super);
    let super_only = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    assert_eq!(
        reg.lookup(KeyCode::Comma, super_only),
        Some(KeybindAction::ToggleSettings)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyB, super_only),
        Some(KeybindAction::ToggleDock)
    );
    assert_eq!(
        reg.lookup(KeyCode::Backslash, super_only),
        Some(KeybindAction::ToggleDock)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyT, super_only),
        Some(KeybindAction::SpawnTerminal)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyN, super_only),
        Some(KeybindAction::AddOutputWindow)
    );
    assert_eq!(
        reg.lookup(
            KeyCode::KeyO,
            Modifiers {
                super_key: true,
                shift: true,
                ..Modifiers::default()
            }
        ),
        Some(KeybindAction::AddOutputWindow)
    );
    assert_eq!(
        reg.lookup(
            KeyCode::KeyM,
            Modifiers {
                super_key: true,
                shift: true,
                ..Modifiers::default()
            }
        ),
        Some(KeybindAction::MoveWindowToNextOutput)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyE, super_only),
        Some(KeybindAction::ToggleTabbed)
    );
    assert_eq!(
        reg.lookup(
            KeyCode::KeyB,
            Modifiers {
                super_key: true,
                shift: true,
                ..Modifiers::default()
            }
        ),
        Some(KeybindAction::SpawnRepoScene)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyM, super_only),
        Some(KeybindAction::ToggleMinimap)
    );
    // Default alias still active until overridden.
    assert_eq!(
        reg.lookup(KeyCode::Space, super_only),
        Some(KeybindAction::TogglePalette)
    );
    assert!(reg.conflicts_for(KeybindAction::ToggleDock).is_empty());

    // Override ToggleDock to Ctrl+Shift+D.
    let custom = KeyChord::parse("Ctrl+Shift+D").unwrap();
    let mut cfg = KeybindConfig::default();
    cfg.set_for(KeybindAction::ToggleDock, custom, StageModKey::Super);
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.clone());
    assert!(reg.is_customized(KeybindAction::ToggleDock));
    assert_eq!(reg.lookup(KeyCode::KeyB, super_only), None);
    assert_eq!(reg.lookup(KeyCode::Backslash, super_only), None);
    assert_eq!(
        reg.lookup(KeyCode::KeyD, custom.modifiers()),
        Some(KeybindAction::ToggleDock)
    );

    // Bind ToggleMinimap to the same chord -> conflict detection reports both ways.
    cfg.set_for(KeybindAction::ToggleMinimap, custom, StageModKey::Super);
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.clone());
    assert_eq!(
        reg.conflicts_for(KeybindAction::ToggleDock),
        vec![KeybindAction::ToggleMinimap]
    );
    assert_eq!(
        reg.conflicts_for(KeybindAction::ToggleMinimap),
        vec![KeybindAction::ToggleDock]
    );

    // Explicit override on Mod+Space beats TogglePalette's secondary alias Mod+Space.
    let mod_space = KeyChord::with_wm_mod(KeyCode::Space, StageModKey::Super, false);
    cfg.set_for(KeybindAction::ToggleDock, mod_space, StageModKey::Super);
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg.clone());
    assert_eq!(
        reg.lookup(KeyCode::Space, super_only),
        Some(KeybindAction::ToggleDock)
    );

    // Reset restores default cleanly.
    cfg.reset_action(KeybindAction::ToggleDock);
    cfg.reset_action(KeybindAction::ToggleMinimap);
    reg.set_wm_mod_and_config(reg.wm_mod(), cfg);
    assert!(!reg.is_customized(KeybindAction::ToggleDock));
    assert_eq!(
        reg.lookup(KeyCode::KeyB, super_only),
        Some(KeybindAction::ToggleDock)
    );
    assert_eq!(
        reg.lookup(KeyCode::Backslash, super_only),
        Some(KeybindAction::ToggleDock)
    );
}

#[test]
fn live_key_recorder_tracks_held_modifiers_and_key_live_then_commits_on_release() {
    let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleDock, Modifiers::default());
    assert_eq!(rec.live_preview(), "Press any key combo (Esc to cancel)");

    // Hold Ctrl (physical key arrives before ModifiersChanged).
    assert_eq!(
        rec.on_key_event(
            Some(KeyCode::ControlLeft),
            &Key::Named(NamedKey::Control),
            true,
        ),
        RecorderStep::Changed
    );
    assert!(rec.display_modifiers().ctrl);
    assert_eq!(rec.live_preview(), "Ctrl + ...");

    // Hold Super + Alt + Shift via ModifiersChanged & key events.
    assert!(rec.on_modifiers_changed(Modifiers {
        ctrl: true,
        alt: true,
        shift: true,
        super_key: true,
    }));
    let sup = KeyChord::super_label_for_macos(cfg!(target_os = "macos"));
    assert_eq!(
        rec.live_preview(),
        format!("Ctrl + Alt + Shift + {sup} + ...")
    );

    // Press D while all 4 modifiers are held -> displayed live before release!
    assert_eq!(
        rec.on_key_event(Some(KeyCode::KeyD), &Key::Character("d".into()), true),
        RecorderStep::Changed
    );
    assert_eq!(
        rec.live_preview(),
        format!("Ctrl + Alt + Shift + {sup} + D")
    );
    assert_eq!(rec.display_key_label().as_deref(), Some("D"));

    // Release Super BEFORE releasing D -> still commits the full 4-modifier chord!
    assert_eq!(
        rec.on_key_event(
            Some(KeyCode::SuperLeft),
            &Key::Named(NamedKey::Super),
            false,
        ),
        RecorderStep::Committed(
            KeybindAction::ToggleDock,
            KeyChord {
                ctrl: true,
                alt: true,
                shift: true,
                super_key: true,
                code: KeyCode::KeyD,
            }
        )
    );
}

#[test]
fn live_key_recorder_escape_cancels_bare_but_binds_with_modifier() {
    let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleSettings, Modifiers::default());
    assert_eq!(
        rec.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
        RecorderStep::Cancelled
    );

    // Ctrl+Escape is bindable!
    let mut rec2 = LiveKeyRecorder::start(
        KeybindAction::ToggleSettings,
        Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    );
    assert_eq!(
        rec2.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
        RecorderStep::Changed
    );
    assert_eq!(rec2.live_preview(), "Ctrl + Escape");
    assert_eq!(
        rec2.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), false),
        RecorderStep::Committed(
            KeybindAction::ToggleSettings,
            KeyChord {
                ctrl: true,
                alt: false,
                shift: false,
                super_key: false,
                code: KeyCode::Escape,
            }
        )
    );
}

#[test]
fn live_key_recorder_modifier_release_before_modifiers_changed_does_not_resurrect_mod() {
    let mut rec = LiveKeyRecorder::start(
        KeybindAction::ToggleSettings,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    assert_eq!(rec.live_preview(), "Shift + ...");
    // ShiftLeft released BEFORE OS sends ModifiersChanged(empty):
    assert_eq!(
        rec.on_key_event(
            Some(KeyCode::ShiftLeft),
            &Key::Named(NamedKey::Shift),
            false,
        ),
        RecorderStep::Changed
    );
    assert!(!rec.display_modifiers().shift);
    // Pressing Escape right away cancels instead of binding Shift+Escape.
    assert_eq!(
        rec.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
        RecorderStep::Cancelled
    );
}

#[test]
fn unserializable_keycodes_are_rejected_and_supported_extra_keys_roundtrip() {
    for code in [
        KeyCode::IntlBackslash,
        KeyCode::IntlRo,
        KeyCode::IntlYen,
        KeyCode::ContextMenu,
        KeyCode::NumpadEqual,
        KeyCode::NumpadComma,
    ] {
        let chord = KeyChord::new(code, Modifiers::default())
            .unwrap_or_else(|e| panic!("{code:?} should be supported: {e}"));
        let disp = chord.format_display();
        assert_eq!(KeyChord::parse(&disp).unwrap(), chord);
        let json = serde_json::to_string(&chord).expect("serialize");
        let back: KeyChord = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, chord);
    }

    // Unsupported media/browser key must never be accepted into KeyChord, KeybindConfig, or recorder.
    assert!(KeyChord::new(KeyCode::BrowserHome, Modifiers::default()).is_err());
    let mut bad_cfg = KeybindConfig::default();
    bad_cfg.overrides.insert(
        KeybindAction::ToggleDock,
        Some(KeyChord {
            ctrl: false,
            alt: false,
            shift: false,
            super_key: false,
            code: KeyCode::BrowserHome,
        }),
    );
    assert!(bad_cfg.validate().is_err());

    let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleDock, Modifiers::default());
    assert_eq!(
        rec.on_key_event(
            Some(KeyCode::BrowserHome),
            &Key::Named(NamedKey::BrowserHome),
            true,
        ),
        RecorderStep::Ignored
    );
    assert!(rec.captured().is_none());
    assert!(rec.held_key().is_none());
}

#[test]
fn keybind_config_patch_applies_overrides_and_resets() {
    let base = KeybindConfig::default();
    let patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
        "overrides": {
            "toggle_dock": "Ctrl+Alt+D",
            "save_state": "Super+S",
            "toggle_minimap": null
        }
    }))
    .expect("parse patch");
    let applied = patch.apply_to(&base).expect("apply");
    assert_eq!(
        applied.overrides.get(&KeybindAction::ToggleDock),
        Some(&Some(KeyChord::parse("Ctrl+Alt+D").unwrap()))
    );
    assert_eq!(
        applied.overrides.get(&KeybindAction::ToggleMinimap),
        Some(&None)
    );

    let reset_one: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
        "reset": ["toggle_dock"]
    }))
    .expect("parse reset");
    let after = reset_one.apply_to(&applied).expect("apply reset");
    assert!(!after.overrides.contains_key(&KeybindAction::ToggleDock));
    assert!(after.overrides.contains_key(&KeybindAction::SaveState));
}

#[test]
fn all_default_chords_and_aliases_roundtrip_display_and_json() {
    for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
        for action in KeybindAction::ALL {
            for chord in std::iter::once(action.default_chord(wm_mod))
                .chain(action.default_aliases(wm_mod))
                .flatten()
            {
                assert!(
                    is_supported_keycode(chord.code),
                    "{action:?} default {:?} must be supported",
                    chord.code
                );
                let display = chord.format_canonical();
                assert_eq!(KeyChord::parse(&display).unwrap(), chord);
                let json = serde_json::to_string(&chord).expect("serialize");
                let back: KeyChord = serde_json::from_str(&json).expect("deserialize");
                assert_eq!(back, chord);
            }
        }
    }
}

#[test]
fn default_chords_and_aliases_have_zero_conflicts() {
    for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
        let reg = KeybindRegistry::default_for(wm_mod);
        let mut seen: std::collections::HashMap<KeyChord, KeybindAction> =
            std::collections::HashMap::new();
        for action in KeybindAction::ALL {
            assert!(
                reg.conflicts_for(action).is_empty(),
                "default conflict for {action:?} under {wm_mod:?}"
            );
            for chord in std::iter::once(action.default_chord(wm_mod))
                .chain(action.default_aliases(wm_mod))
                .flatten()
            {
                if let Some(prev) = seen.insert(chord, action) {
                    panic!(
                        "duplicate default/alias chord {} for {:?} and {:?} under {:?}",
                        chord.format_canonical(),
                        prev,
                        action,
                        wm_mod
                    );
                }
            }
        }
    }
}

#[test]
fn platform_cmd_and_super_labels_and_canonical_json_work() {
    let chord = KeyChord::parse("Cmd+T").expect("parse Cmd+T");
    assert_eq!(chord, KeyChord::parse("Super+T").unwrap());
    assert_eq!(chord, KeyChord::parse("Meta+T").unwrap());
    assert_eq!(chord.format_display_for(true), "Cmd+T");
    assert_eq!(chord.format_display_for(false), "Super+T");
    assert_eq!(chord.format_canonical(), "Super+T");
    // JSON serialization always emits portable canonical `"Super+..."`.
    assert_eq!(serde_json::to_string(&chord).unwrap(), "\"Super+T\"");

    let mut rec = LiveKeyRecorder::start(
        KeybindAction::SpawnTerminal,
        Modifiers {
            ctrl: true,
            super_key: true,
            ..Modifiers::default()
        },
    );
    assert_eq!(rec.live_preview_for(true), "Ctrl + Cmd + ...");
    assert_eq!(rec.live_preview_for(false), "Ctrl + Super + ...");
    assert_eq!(
        rec.on_key_event(Some(KeyCode::KeyT), &Key::Character("t".into()), true),
        RecorderStep::Changed
    );
    assert_eq!(rec.live_preview_for(true), "Ctrl + Cmd + T");
    assert_eq!(rec.live_preview_for(false), "Ctrl + Super + T");

    assert_eq!(StageModKey::Super.display_label_for(true), "Cmd");
    assert_eq!(StageModKey::Super.display_label_for(false), "Super");
    assert_eq!(StageModKey::CtrlAlt.display_label_for(true), "Ctrl+Alt");
}

#[test]
fn keybind_config_wm_mod_patch_precedence_and_live_switch_work() {
    // Precedence: explicit CLI override wins while active, else config.wm_mod, else Super.
    assert_eq!(
        KeybindRegistry::resolve_wm_mod(None, None),
        StageModKey::Super
    );
    assert_eq!(
        KeybindRegistry::resolve_wm_mod(None, Some(StageModKey::CtrlAlt)),
        StageModKey::CtrlAlt
    );
    assert_eq!(
        KeybindRegistry::resolve_wm_mod(Some(StageModKey::CtrlAlt), Some(StageModKey::Super)),
        StageModKey::CtrlAlt
    );

    let patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
        "wm_mod": "ctrl-alt",
        "overrides": { "save_state": "Cmd+S" }
    }))
    .expect("parse wm_mod patch");
    assert!(patch.overrides_wm_mod());
    let reset_patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
        "reset_all": true
    }))
    .expect("parse reset_all patch");
    assert!(reset_patch.overrides_wm_mod());
    let unrelated_patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
        "overrides": { "save_state": "Cmd+S" }
    }))
    .expect("parse unrelated patch");
    assert!(!unrelated_patch.overrides_wm_mod());
    let applied = patch
        .apply_to(&KeybindConfig::default())
        .expect("apply wm_mod patch");
    assert_eq!(applied.wm_mod, Some(StageModKey::CtrlAlt));
    let json = serde_json::to_string(&applied).expect("serialize");
    assert!(json.contains("\"wm_mod\":\"ctrl-alt\""));
    assert!(json.contains("\"Super+S\""));

    let mut reg = KeybindRegistry::new(StageModKey::Super, applied.clone());
    reg.set_wm_mod_and_config(StageModKey::CtrlAlt, applied);
    let ctrl_alt = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };
    assert_eq!(
        reg.lookup(KeyCode::KeyT, ctrl_alt),
        Some(KeybindAction::SpawnTerminal)
    );
    assert_eq!(
        reg.lookup(KeyCode::KeyB, ctrl_alt),
        Some(KeybindAction::ToggleDock)
    );
}

#[test]
fn kill_focused_keybind_defaults_rebinding_and_macos_label_work() {
    let super_mods = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let ctrl_alt = Modifiers {
        ctrl: true,
        alt: true,
        ..Modifiers::default()
    };

    let reg_super = KeybindRegistry::default_for(StageModKey::Super);
    assert_eq!(
        reg_super.lookup_command(KeyCode::KeyX, super_mods),
        Some(HostKeyCommand::KillFocused)
    );
    let chord = reg_super
        .primary_chord(KeybindAction::KillFocused)
        .expect("KillFocused default chord");
    assert_eq!(chord.format_display_for(false), "Super+X");
    assert_eq!(chord.format_display_for(true), "Cmd+X");

    let reg_ctrl_alt = KeybindRegistry::default_for(StageModKey::CtrlAlt);
    assert_eq!(
        reg_ctrl_alt.lookup_command(KeyCode::KeyX, ctrl_alt),
        Some(HostKeyCommand::KillFocused)
    );

    let mut cfg = KeybindConfig::default();
    cfg.set_for(
        KeybindAction::KillFocused,
        KeyChord::parse("Ctrl+Shift+K").expect("parse rebind"),
        StageModKey::Super,
    );
    let rebound = KeybindRegistry::new(StageModKey::Super, cfg);
    assert_eq!(rebound.lookup_command(KeyCode::KeyX, super_mods), None);
    assert_eq!(
        rebound.lookup_command(
            KeyCode::KeyK,
            Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::default()
            }
        ),
        Some(HostKeyCommand::KillFocused)
    );
}

#[test]
fn split_terminal_and_fit_all_overview_defaults_have_zero_conflicts() {
    let super_mods = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let super_shift = Modifiers {
        super_key: true,
        shift: true,
        ..Modifiers::default()
    };
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    assert_eq!(
        reg.lookup_command(KeyCode::KeyD, super_mods),
        Some(HostKeyCommand::SplitTerminalVertical)
    );
    assert_eq!(
        reg.lookup_command(KeyCode::KeyD, super_shift),
        Some(HostKeyCommand::SplitTerminalHorizontal)
    );
    assert_eq!(
        reg.lookup_command(KeyCode::KeyG, super_mods),
        Some(HostKeyCommand::Wm(WmAction::ToggleFitAllOverview))
    );
    assert!(reg
        .conflicts_for(KeybindAction::SplitTerminalVertical)
        .is_empty());
    assert!(reg
        .conflicts_for(KeybindAction::SplitTerminalHorizontal)
        .is_empty());
    assert!(reg
        .conflicts_for(KeybindAction::ToggleFitAllOverview)
        .is_empty());
}

#[test]
fn pivot_coupled_resize_equalize_and_vim_focus_aliases_work_without_conflicts() {
    let super_only = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    let super_ctrl = Modifiers {
        super_key: true,
        ctrl: true,
        ..Modifiers::default()
    };
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    assert_eq!(
        reg.lookup_command(KeyCode::BracketLeft, super_only),
        Some(HostKeyCommand::Wm(WmAction::PivotWindow {
            dir: Side::Left
        }))
    );
    assert_eq!(
        reg.lookup_command(KeyCode::BracketRight, super_only),
        Some(HostKeyCommand::Wm(WmAction::PivotWindow {
            dir: Side::Right,
        }))
    );
    assert_eq!(
        reg.lookup_command(KeyCode::Equal, super_ctrl),
        Some(HostKeyCommand::Wm(WmAction::EqualizeSplits))
    );
    #[cfg(target_os = "macos")]
    assert_eq!(
        reg.lookup_command(KeyCode::KeyH, super_only),
        Some(HostKeyCommand::HideStage)
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        reg.lookup_command(KeyCode::KeyH, super_only),
        Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
    );
    assert_eq!(
        reg.lookup_command(KeyCode::KeyL, super_only),
        Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Right)))
    );
    assert_eq!(
        reg.lookup_command(KeyCode::KeyJ, super_only),
        Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Down)))
    );
    for (code, dx, dy) in [
        (KeyCode::KeyH, -COUPLED_RESIZE_STEP_PX, 0.0),
        (KeyCode::ArrowLeft, -COUPLED_RESIZE_STEP_PX, 0.0),
        (KeyCode::KeyL, COUPLED_RESIZE_STEP_PX, 0.0),
        (KeyCode::ArrowRight, COUPLED_RESIZE_STEP_PX, 0.0),
        (KeyCode::KeyK, 0.0, -COUPLED_RESIZE_STEP_PX),
        (KeyCode::ArrowUp, 0.0, -COUPLED_RESIZE_STEP_PX),
        (KeyCode::KeyJ, 0.0, COUPLED_RESIZE_STEP_PX),
        (KeyCode::ArrowDown, 0.0, COUPLED_RESIZE_STEP_PX),
    ] {
        assert_eq!(
            reg.lookup_command(code, super_ctrl),
            Some(HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: dx,
                dy_px: dy,
            })),
            "coupled resize binding failed for {code:?}"
        );
    }
    // Under Ctrl+Alt mode, coupled resize uses Ctrl+Alt+Super+... with zero conflicts.
    let reg_ca = KeybindRegistry::default_for(StageModKey::CtrlAlt);
    let ca_super = Modifiers {
        ctrl: true,
        alt: true,
        super_key: true,
        ..Modifiers::default()
    };
    assert_eq!(
        reg_ca.lookup_command(KeyCode::KeyL, ca_super),
        Some(HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
            dx_px: COUPLED_RESIZE_STEP_PX,
            dy_px: 0.0,
        }))
    );
    assert_eq!(
        reg_ca.lookup_command(KeyCode::Equal, ca_super),
        Some(HostKeyCommand::Wm(WmAction::EqualizeSplits))
    );
}

#[test]
fn content_zoom_keybinds_aliases_plus_parse_and_reassigned_bindings() {
    // `+` key parsing accepts standalone/trailing `+` as NumpadAdd while rejecting malformed chords.
    assert_eq!(
        KeyChord::parse("+").unwrap(),
        KeyChord {
            ctrl: false,
            alt: false,
            shift: false,
            super_key: false,
            code: KeyCode::NumpadAdd,
        }
    );
    assert_eq!(
        KeyChord::parse("Super++").unwrap(),
        KeyChord {
            ctrl: false,
            alt: false,
            shift: false,
            super_key: true,
            code: KeyCode::NumpadAdd,
        }
    );
    assert_eq!(
        KeyChord::parse("Ctrl+Shift++").unwrap(),
        KeyChord {
            ctrl: true,
            alt: false,
            shift: true,
            super_key: false,
            code: KeyCode::NumpadAdd,
        }
    );
    assert!(KeyChord::parse("Ctrl+").is_err());
    assert!(KeyChord::parse("Super+++").is_err());

    for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
        let reg = KeybindRegistry::default_for(wm_mod);
        let base = match wm_mod {
            StageModKey::Super => Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
            StageModKey::CtrlAlt => Modifiers {
                ctrl: true,
                alt: true,
                ..Modifiers::default()
            },
        };
        let shifted = Modifiers {
            shift: true,
            ..base
        };
        let eq_mods = match wm_mod {
            StageModKey::Super => Modifiers {
                ctrl: true,
                super_key: true,
                ..Modifiers::default()
            },
            StageModKey::CtrlAlt => Modifiers {
                ctrl: true,
                alt: true,
                super_key: true,
                ..Modifiers::default()
            },
        };

        // ContentZoomIn: Mod+=, Mod+Shift+=, Mod+NumpadAdd
        assert_eq!(
            reg.lookup_command(KeyCode::Equal, base),
            Some(HostKeyCommand::ContentZoomIn)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::Equal, shifted),
            Some(HostKeyCommand::ContentZoomIn)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::NumpadAdd, base),
            Some(HostKeyCommand::ContentZoomIn)
        );

        // ContentZoomOut: Mod+-, Mod+Shift+-, Mod+NumpadSubtract
        assert_eq!(
            reg.lookup_command(KeyCode::Minus, base),
            Some(HostKeyCommand::ContentZoomOut)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::Minus, shifted),
            Some(HostKeyCommand::ContentZoomOut)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::NumpadSubtract, base),
            Some(HostKeyCommand::ContentZoomOut)
        );

        // ContentZoomReset: Mod+0, Mod+Numpad0
        assert_eq!(
            reg.lookup_command(KeyCode::Digit0, base),
            Some(HostKeyCommand::ContentZoomReset)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::Numpad0, base),
            Some(HostKeyCommand::ContentZoomReset)
        );

        // Reassigned EqualizeSplits & ResetCamera
        assert_eq!(
            reg.lookup_command(KeyCode::Equal, eq_mods),
            Some(HostKeyCommand::Wm(WmAction::EqualizeSplits))
        );
        assert_eq!(
            reg.lookup_command(KeyCode::Digit0, shifted),
            Some(HostKeyCommand::ResetCamera)
        );
    }

    // Overriding ContentZoomIn disables its default aliases cleanly.
    let mut cfg = KeybindConfig::default();
    cfg.set_for(
        KeybindAction::ContentZoomIn,
        KeyChord::parse("Ctrl+Alt+F8").unwrap(),
        StageModKey::Super,
    );
    let custom = KeybindRegistry::new(StageModKey::Super, cfg);
    let super_only = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    assert_eq!(custom.lookup(KeyCode::Equal, super_only), None);
    assert_eq!(custom.lookup(KeyCode::NumpadAdd, super_only), None);
    assert_eq!(
        custom.lookup(
            KeyCode::F8,
            Modifiers {
                ctrl: true,
                alt: true,
                ..Modifiers::default()
            }
        ),
        Some(KeybindAction::ContentZoomIn)
    );
}

#[test]
fn capture_quit_hide_defaults_are_conflict_free_on_both_macos_and_linux() {
    let release = KeyChord {
        ctrl: true,
        alt: true,
        shift: false,
        super_key: true,
        code: KeyCode::Backspace,
    };
    let cmd_q = KeyChord {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: true,
        code: KeyCode::KeyQ,
    };
    let cmd_h = KeyChord {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: true,
        code: KeyCode::KeyH,
    };

    for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
        for is_macos in [false, true] {
            assert_eq!(
                KeybindAction::ToggleInputCapture.default_chord_for_os(wm_mod, is_macos),
                Some(release)
            );
            assert_eq!(
                KeybindAction::QuitStage.default_chord_for_os(wm_mod, is_macos),
                is_macos.then_some(cmd_q)
            );
            assert_eq!(
                KeybindAction::HideStage.default_chord_for_os(wm_mod, is_macos),
                is_macos.then_some(cmd_h)
            );
            if is_macos {
                assert_eq!(
                    KeybindAction::FocusLeft.default_aliases_for_os(wm_mod, true),
                    [None, None],
                    "FocusLeft must drop Mod+H alias on macOS"
                );
            } else {
                assert_eq!(
                    KeybindAction::FocusLeft.default_aliases_for_os(wm_mod, false),
                    [
                        Some(KeyChord::with_wm_mod(KeyCode::KeyH, wm_mod, false)),
                        None
                    ]
                );
            }

            let mut seen = std::collections::HashMap::new();
            for action in KeybindAction::ALL {
                for chord in action
                    .default_chord_for_os(wm_mod, is_macos)
                    .into_iter()
                    .chain(
                        action
                            .default_aliases_for_os(wm_mod, is_macos)
                            .into_iter()
                            .flatten(),
                    )
                {
                    if let Some(prev) = seen.insert(chord, action) {
                        panic!(
                            "duplicate default/alias chord {chord} for {prev:?} and {action:?} \
                             (wm_mod={wm_mod:?}, is_macos={is_macos})"
                        );
                    }
                }
            }
        }
    }
}
