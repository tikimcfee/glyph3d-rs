//! Pins how a stage.json (or a `PatchConfig` patch) is read: a full file setting every key, each
//! key alone, `null`, unknown keys, and bad values for every key. Whatever the code behind
//! [`StageLiveConfig::from_json_str`] looks like, these results must hold.

use serde_json::{json, Value};

use super::*;
use crate::keybinds::{KeyChord, KeybindAction};
use crate::StageModKey;

/// A stage.json naming every key, each with a non-default value. Colors mix hex and arrays.
fn full_file() -> Value {
    json!({
        "theme_preset": "warm",
        "theme": {
            "bg_bar": "#101112",
            "bg_panel": [0.1, 0.2, 0.3, 0.9],
            "bg_raised": "#202122",
            "bg_selected": [0.2, 0.3, 0.4, 1.0],
            "bg_scrim": "#00000080",
            "border_subtle": [0.3, 0.3, 0.3, 1.0],
            "border_focused": "#40a0ff",
            "border_urgent": [0.9, 0.1, 0.1, 1.0],
            "text_primary": "#f0f0f0",
            "text_muted": [0.6, 0.6, 0.6, 1.0],
            "accent": "#22ddff",
            "radius_sm": 3.0,
            "radius_md": 10.0,
            "spacing": 6.0,
            "titlebar_height": 30.0,
            "border_width": 2.0,
            "font_px": 15.0
        },
        "wm": {
            "gap": 12.0,
            "pad": 6.0,
            "centering": "Always",
            "navigation_mode": "row_slide",
            "workspace_z_spacing": 40.0,
            "workspace_y_spacing": 200.0,
            "fullscreen_z_lift": 10.0,
            "floating_z_lift": 12.0,
            "floating_z_step": 2.0,
            "view_ease_rate": 20.0,
            "view_snap": 1.0
        },
        "anim": {
            "pose_ease_rate": 20.0,
            "opacity_ease_rate": 10.0,
            "geom_snap_px": 1.0,
            "spawn_z_offset": -30.0,
            "spawn_y_offset": -20.0,
            "tab_reveal_opacity": 0.3,
            "camera_lerp_rate": 9.0,
            "enabled": false
        },
        "compose": {
            "clear_color": "#102030",
            "floor_grid": false,
            "perspective_yaw_deg": 20.0,
            "perspective_pitch_deg": -25.0,
            "perspective_rows": 4.0,
            "overview_zoom": 0.6,
            "fit_all_min_zoom": 0.2
        },
        "dock": {
            "side": "right",
            "width": 300.0,
            "collapsed": true,
            "minimap_visible": false
        },
        "keybinds": {
            "wm_mod": "ctrl-alt",
            "overrides": { "save_state": "Ctrl+Alt+S", "toggle_minimap": null }
        }
    })
}

fn hex(s: &str) -> Color {
    Color::parse_hex(s).unwrap()
}

/// What [`full_file`] must load as, built field by field.
fn full_expected() -> StageLiveConfig {
    let mut c = StageLiveConfig {
        theme_preset: Some("warm".to_owned()),
        theme: ThemeTokens::warm(),
        ..StageLiveConfig::default()
    };
    let t = &mut c.theme;
    t.bg_bar = hex("#101112");
    t.bg_panel = Color::rgba(0.1, 0.2, 0.3, 0.9);
    t.bg_raised = hex("#202122");
    t.bg_selected = Color::rgba(0.2, 0.3, 0.4, 1.0);
    t.bg_scrim = hex("#00000080");
    t.border_subtle = Color::rgba(0.3, 0.3, 0.3, 1.0);
    t.border_focused = hex("#40a0ff");
    t.border_urgent = Color::rgba(0.9, 0.1, 0.1, 1.0);
    t.text_primary = hex("#f0f0f0");
    t.text_muted = Color::rgba(0.6, 0.6, 0.6, 1.0);
    t.accent = hex("#22ddff");
    t.radius_sm = 3.0;
    t.radius_md = 10.0;
    t.spacing = 6.0;
    t.titlebar_height = 30.0;
    t.border_width = 2.0;
    t.font_px = 15.0;
    let w = &mut c.wm;
    w.gap = 12.0;
    w.pad = 6.0;
    w.centering = glyph_wm::Centering::Always;
    w.navigation_mode = glyph_wm::NavigationMode::RowSlide;
    w.workspace_z_spacing = 40.0;
    w.workspace_y_spacing = 200.0;
    w.fullscreen_z_lift = 10.0;
    w.floating_z_lift = 12.0;
    w.floating_z_step = 2.0;
    w.view_ease_rate = 20.0;
    w.view_snap = 1.0;
    let a = &mut c.anim;
    a.pose_ease_rate = 20.0;
    a.opacity_ease_rate = 10.0;
    a.geom_snap_px = 1.0;
    a.spawn_z_offset = -30.0;
    a.spawn_y_offset = -20.0;
    a.tab_reveal_opacity = 0.3;
    a.camera_lerp_rate = 9.0;
    a.enabled = false;
    let k = &mut c.compose;
    k.clear_color = hex("#102030").0;
    k.floor_grid = false;
    k.perspective_yaw_deg = 20.0;
    k.perspective_pitch_deg = -25.0;
    k.perspective_rows = 4.0;
    k.overview_zoom = 0.6;
    k.fit_all_min_zoom = 0.2;
    let d = &mut c.dock;
    d.side = glyph_ui::DockSide::Right;
    d.width = 300.0;
    d.collapsed = true;
    d.minimap_visible = false;
    c.keybinds.wm_mod = Some(StageModKey::CtrlAlt);
    c.keybinds.overrides.insert(
        KeybindAction::SaveState,
        Some(KeyChord::parse("Ctrl+Alt+S").unwrap()),
    );
    c.keybinds
        .overrides
        .insert(KeybindAction::ToggleMinimap, None);
    c
}

fn load(v: &Value) -> Result<StageLiveConfig, String> {
    StageLiveConfig::from_json_str(&v.to_string())
}

/// Every `(section, key, value)` leaf of [`full_file`] outside `theme_preset` and `keybinds`.
fn leaves() -> Vec<(String, String, Value)> {
    let mut out = Vec::new();
    for (section, body) in full_file().as_object().unwrap() {
        if section == "theme_preset" || section == "keybinds" {
            continue;
        }
        for (key, value) in body.as_object().unwrap() {
            out.push((section.clone(), key.clone(), value.clone()));
        }
    }
    out
}

#[test]
fn full_file_loads_field_by_field_and_round_trips() {
    let loaded = load(&full_file()).expect("full file loads");
    assert_eq!(loaded, full_expected());

    // What Stage writes reads back the same.
    let saved = serde_json::to_string_pretty(&loaded).unwrap();
    assert_eq!(StageLiveConfig::from_json_str(&saved).unwrap(), loaded);
    let defaults = serde_json::to_string_pretty(&StageLiveConfig::default()).unwrap();
    assert_eq!(
        StageLiveConfig::from_json_str(&defaults).unwrap(),
        StageLiveConfig::default()
    );
    assert_eq!(
        StageLiveConfig::from_json_str("{}").unwrap(),
        StageLiveConfig::default()
    );
}

#[test]
fn each_key_alone_changes_only_that_key() {
    let full = serde_json::to_value(full_expected()).unwrap();
    let defaults = serde_json::to_value(StageLiveConfig::default()).unwrap();
    for (section, key, value) in leaves() {
        let got = load(&json!({ section.clone(): { key.clone(): value } }))
            .unwrap_or_else(|e| panic!("{section}.{key} alone rejected: {e}"));
        let mut want = defaults.clone();
        want[&section][&key] = full[&section][&key].clone();
        assert_eq!(
            serde_json::to_value(got).unwrap(),
            want,
            "{section}.{key} alone"
        );
    }

    // A preset replaces the whole theme; theme keys beside it apply on top.
    let preset = load(&json!({ "theme_preset": "high_contrast" })).unwrap();
    assert_eq!(preset.theme_preset.as_deref(), Some("high_contrast"));
    assert_eq!(preset.theme, ThemeTokens::high_contrast());
    let preset_plus = load(&json!({
        "theme_preset": "WARM",
        "theme": { "accent": "#ff0000" }
    }))
    .unwrap();
    assert_eq!(preset_plus.theme_preset.as_deref(), Some("warm"));
    let mut warm = ThemeTokens::warm();
    warm.accent = hex("#ff0000");
    assert_eq!(preset_plus.theme, warm);

    // Keybinds merge onto the base; reset and reset_all clear overrides.
    let kb = load(&json!({ "keybinds": { "wm_mod": "ctrl-alt" } })).unwrap();
    assert_eq!(kb.keybinds.wm_mod, Some(StageModKey::CtrlAlt));
    assert!(kb.keybinds.overrides.is_empty());
    let base = full_expected();
    let reset_one = StageConfigPatch::from_json_str(r#"{"keybinds":{"reset":["save_state"]}}"#)
        .unwrap()
        .apply_to(&base)
        .unwrap();
    assert!(!reset_one
        .keybinds
        .overrides
        .contains_key(&KeybindAction::SaveState));
    assert!(reset_one
        .keybinds
        .overrides
        .contains_key(&KeybindAction::ToggleMinimap));
    let reset_all = StageConfigPatch::from_json_str(r#"{"keybinds":{"reset_all":true}}"#)
        .unwrap()
        .apply_to(&base)
        .unwrap();
    assert_eq!(
        reset_all.keybinds,
        crate::keybinds::KeybindConfig::default()
    );
    assert_eq!(reset_all.wm, base.wm, "a keybinds patch leaves the rest");
}

#[test]
fn a_patch_applies_onto_the_live_config_not_the_defaults() {
    let base = full_expected();
    let next = StageConfigPatch::from_json_str(r#"{"wm":{"gap":20.0}}"#)
        .unwrap()
        .apply_to(&base)
        .unwrap();
    let mut want = base.clone();
    want.wm.gap = 20.0;
    assert_eq!(next, want);
}

#[test]
fn null_means_leave_as_is() {
    let defaults = StageLiveConfig::default();
    for doc in [
        json!({ "wm": { "gap": null } }),
        json!({ "wm": null }),
        json!({ "theme_preset": null }),
        json!({ "theme": { "accent": null } }),
        json!({ "keybinds": { "wm_mod": null } }),
    ] {
        assert_eq!(load(&doc).unwrap(), defaults, "{doc}");
    }
}

#[test]
fn unknown_keys_are_rejected_by_name() {
    let mut docs = vec![
        (json!({ "no_such_section": {} }), "no_such_section"),
        (json!({ "theme": { "bar_height": 28.0 } }), "bar_height"),
        (json!({ "keybinds": { "no_such_key": 1 } }), "no_such_key"),
    ];
    for section in ["theme", "wm", "anim", "compose", "dock"] {
        docs.push((json!({ section: { "no_such_key": 1 } }), "no_such_key"));
    }
    for (doc, name) in docs {
        let err = load(&doc).expect_err(&doc.to_string());
        assert!(err.contains(name), "{doc}: {err}");
    }
    for raw in ["5", "\"x\"", "{", ""] {
        assert!(StageLiveConfig::from_json_str(raw).is_err(), "{raw:?}");
    }
}

#[test]
fn bad_values_for_every_key_are_rejected() {
    for (section, key, value) in leaves() {
        // Out of range, and named in the error.
        let range_bad: Vec<Value> = match &value {
            Value::Number(_) => vec![json!(-1e9), json!(1e9)],
            Value::String(s) if s.starts_with('#') => vec![json!([2.0, 0.0, 0.0, 1.0])],
            Value::Array(_) => vec![json!([0.0, -0.5, 0.0, 1.0])],
            _ => vec![],
        };
        for bad in range_bad {
            let err = load(&json!({ section.clone(): { key.clone(): bad.clone() } }))
                .expect_err(&format!("{section}.{key} = {bad}"));
            assert!(err.contains(&key), "{section}.{key} = {bad}: {err}");
        }
        // The wrong type or an unknown name.
        let type_bad: Vec<Value> = match &value {
            Value::Number(_) => vec![json!("x"), json!(true)],
            Value::Bool(_) => vec![json!("yes"), json!(1)],
            Value::String(s) if s.starts_with('#') => vec![json!("#zz0000"), json!(5)],
            Value::String(_) => vec![json!("sideways"), json!(5)],
            Value::Array(_) => vec![json!("red"), json!([1.0, 2.0])],
            _ => unreachable!("{section}.{key}"),
        };
        for bad in type_bad {
            assert!(
                load(&json!({ section.clone(): { key.clone(): bad.clone() } })).is_err(),
                "{section}.{key} = {bad} accepted"
            );
        }
    }
    for (doc, name) in [
        (json!({ "theme_preset": "neon" }), "neon"),
        (json!({ "keybinds": { "wm_mod": "hyper" } }), ""),
        (
            json!({ "keybinds": { "overrides": { "save_state": "Shift" } } }),
            "Shift",
        ),
        (
            json!({ "keybinds": { "overrides": { "no_such_action": "Ctrl+S" } } }),
            "",
        ),
        (json!({ "wm": 5 }), ""),
        (json!({ "theme_preset": 5 }), ""),
    ] {
        let err = load(&doc).expect_err(&doc.to_string());
        assert!(err.contains(name), "{doc}: {err}");
    }
}

#[test]
fn defaults_and_every_preset_are_valid() {
    StageLiveConfig::default().validate().unwrap();
    for preset in ["dark", "high_contrast", "warm"] {
        let cfg = load(&json!({ "theme_preset": preset })).unwrap();
        cfg.validate().unwrap();
    }
}
