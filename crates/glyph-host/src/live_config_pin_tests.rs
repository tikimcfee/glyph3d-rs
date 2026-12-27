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
            "curve": "exponential",
            "spring_duration": 0.42,
            "spring_bounce": 0.15,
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
            "fit_all_min_zoom": 0.2,
            "text_gamma": 1.3,
            "text_softness": 1.25,
            "font_weight": 480.0,
            "frame_latency": 1
        },
        "dock": {
            "side": "right",
            "width": 300.0,
            "collapsed": true,
            "minimap_visible": false,
            "show_hidden_terminals": true,
            "group_sort": "active",
            "row_style": "two-line"
        },
        "palette": {
            "width": 620.0,
            "height": 640.0
        },
        "terminal": {
            "macos_option_as_alt": "left",
            "selection_clear_on_typing": false,
            "copy_on_select": !TerminalConfig::default().copy_on_select,
            "osc52_clipboard": false,
            "cell_height": 22.0
        },
        "viewer": {
            "text_scale": 1.3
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
    let mut c = StageLiveConfig::default();
    resolve_theme_bundle("warm")
        .unwrap()
        .apply_to(&mut c, ThemeApplyScope::All);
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
    a.curve = crate::anim::AnimCurveMode::Exponential;
    a.spring_duration = 0.42;
    a.spring_bounce = 0.15;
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
    k.text_gamma = 1.3;
    k.text_softness = 1.25;
    k.font_weight = 480.0;
    k.frame_latency = 1;
    let d = &mut c.dock;
    d.side = glyph_ui::DockSide::Right;
    d.width = 300.0;
    d.collapsed = true;
    d.minimap_visible = false;
    d.show_hidden_terminals = true;
    d.group_sort = crate::dock::DockGroupSort::Active;
    d.row_style = glyph_ui::DockRowStyle::TwoLine;
    c.palette.width = 620.0;
    c.palette.height = 640.0;
    c.terminal.macos_option_as_alt = MacosOptionAsAlt::Left;
    c.terminal.selection_clear_on_typing = false;
    c.terminal.copy_on_select = !TerminalConfig::default().copy_on_select;
    c.terminal.osc52_clipboard = false;
    c.terminal.cell_height = 22.0;
    c.viewer.text_scale = 1.3;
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
fn unknown_keys_are_skipped_by_a_file_and_rejected_by_a_patch_by_path() {
    let mut docs = vec![
        (
            json!({ "no_such_section": {} }),
            "no_such_section".to_owned(),
        ),
        (
            json!({ "theme": { "bar_height": 28.0 } }),
            "theme.bar_height".to_owned(),
        ),
        (
            json!({ "keybinds": { "no_such_key": 1 } }),
            "keybinds.no_such_key".to_owned(),
        ),
    ];
    for section in [
        "theme", "wm", "anim", "compose", "dock", "palette", "viewer",
    ] {
        docs.push((
            json!({ section: { "no_such_key": 1 } }),
            format!("{section}.no_such_key"),
        ));
    }
    for (doc, path) in docs {
        let err = load(&doc).expect_err(&doc.to_string());
        assert!(err.contains(&format!("`{path}`")), "{doc}: {err}");
        let raw = doc.to_string();
        let (cfg, skipped) = StageLiveConfig::from_json_bytes(raw.as_bytes()).expect(&raw);
        assert_eq!((cfg, skipped), (StageLiveConfig::default(), vec![path]));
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

/// What 6a827fc5 accepted for every numeric key: `(key, min, max, min_exclusive)`.
const ACCEPTED: &[(&str, f32, f32, bool)] = &[
    ("theme.titlebar_height", 0.0, 1e4, true),
    ("theme.font_px", 0.0, 1e3, true),
    ("theme.radius_sm", 0.0, 1e4, false),
    ("theme.radius_md", 0.0, 1e4, false),
    ("theme.spacing", 0.0, 1e4, false),
    ("theme.border_width", 0.0, 1e4, false),
    ("wm.gap", 0.0, 1e5, false),
    ("wm.pad", 0.0, 1e5, false),
    ("wm.workspace_z_spacing", 0.0, 1e5, false),
    ("wm.workspace_y_spacing", 0.0, 1e5, false),
    ("wm.fullscreen_z_lift", 0.0, 1e5, false),
    ("wm.floating_z_lift", 0.0, 1e5, false),
    ("wm.floating_z_step", 0.0, 1e5, false),
    ("wm.view_ease_rate", 0.0, 1e4, true),
    ("wm.view_snap", 0.0, 1e4, true),
    ("anim.spring_duration", 0.01, 10.0, false),
    ("anim.spring_bounce", -0.95, 0.95, false),
    ("anim.pose_ease_rate", 0.0, 1e4, true),
    ("anim.opacity_ease_rate", 0.0, 1e4, true),
    ("anim.camera_lerp_rate", 0.0, 1e4, true),
    ("anim.geom_snap_px", 0.0, 1e5, true),
    ("anim.spawn_z_offset", -1e5, 1e5, false),
    ("anim.spawn_y_offset", -1e5, 1e5, false),
    ("anim.tab_reveal_opacity", 0.0, 1.0, false),
    ("compose.perspective_yaw_deg", -75.0, 75.0, false),
    ("compose.perspective_pitch_deg", -75.0, 75.0, false),
    ("compose.perspective_rows", 1.0, 8.0, false),
    ("compose.overview_zoom", 0.15, 1.0, false),
    ("compose.fit_all_min_zoom", 0.08, 0.8, false),
    ("compose.text_gamma", 0.5, 2.5, false),
    ("compose.text_softness", 0.8, 2.0, false),
    ("compose.font_weight", 200.0, 800.0, false),
    ("dock.width", 180.0, 480.0, false),
    ("palette.width", 320.0, 960.0, false),
    ("palette.height", 240.0, 900.0, false),
    ("terminal.cell_height", 12.0, 48.0, false),
    ("viewer.text_scale", 0.6, 3.0, false),
];

const COLORS: &[&str] = &[
    "compose.clear_color",
    "theme.bg_bar",
    "theme.bg_panel",
    "theme.bg_raised",
    "theme.bg_selected",
    "theme.bg_scrim",
    "theme.border_subtle",
    "theme.border_focused",
    "theme.border_urgent",
    "theme.text_primary",
    "theme.text_muted",
    "theme.accent",
];

fn one_key(key: &str, value: Value) -> Value {
    let (section, field) = key.split_once('.').unwrap();
    json!({ section: { field: value } })
}

fn float_field<'a>(c: &'a mut StageLiveConfig, key: &str) -> &'a mut f32 {
    match key {
        "theme.titlebar_height" => &mut c.theme.titlebar_height,
        "theme.font_px" => &mut c.theme.font_px,
        "theme.radius_sm" => &mut c.theme.radius_sm,
        "theme.radius_md" => &mut c.theme.radius_md,
        "theme.spacing" => &mut c.theme.spacing,
        "theme.border_width" => &mut c.theme.border_width,
        "wm.gap" => &mut c.wm.gap,
        "wm.pad" => &mut c.wm.pad,
        "wm.workspace_z_spacing" => &mut c.wm.workspace_z_spacing,
        "wm.workspace_y_spacing" => &mut c.wm.workspace_y_spacing,
        "wm.fullscreen_z_lift" => &mut c.wm.fullscreen_z_lift,
        "wm.floating_z_lift" => &mut c.wm.floating_z_lift,
        "wm.floating_z_step" => &mut c.wm.floating_z_step,
        "wm.view_ease_rate" => &mut c.wm.view_ease_rate,
        "wm.view_snap" => &mut c.wm.view_snap,
        "anim.spring_duration" => &mut c.anim.spring_duration,
        "anim.spring_bounce" => &mut c.anim.spring_bounce,
        "anim.pose_ease_rate" => &mut c.anim.pose_ease_rate,
        "anim.opacity_ease_rate" => &mut c.anim.opacity_ease_rate,
        "anim.camera_lerp_rate" => &mut c.anim.camera_lerp_rate,
        "anim.geom_snap_px" => &mut c.anim.geom_snap_px,
        "anim.spawn_z_offset" => &mut c.anim.spawn_z_offset,
        "anim.spawn_y_offset" => &mut c.anim.spawn_y_offset,
        "anim.tab_reveal_opacity" => &mut c.anim.tab_reveal_opacity,
        "compose.perspective_yaw_deg" => &mut c.compose.perspective_yaw_deg,
        "compose.perspective_pitch_deg" => &mut c.compose.perspective_pitch_deg,
        "compose.perspective_rows" => &mut c.compose.perspective_rows,
        "compose.overview_zoom" => &mut c.compose.overview_zoom,
        "compose.fit_all_min_zoom" => &mut c.compose.fit_all_min_zoom,
        "compose.text_gamma" => &mut c.compose.text_gamma,
        "compose.text_softness" => &mut c.compose.text_softness,
        "compose.font_weight" => &mut c.compose.font_weight,
        "dock.width" => &mut c.dock.width,
        "palette.width" => &mut c.palette.width,
        "palette.height" => &mut c.palette.height,
        "terminal.cell_height" => &mut c.terminal.cell_height,
        "viewer.text_scale" => &mut c.viewer.text_scale,
        other => panic!("no float {other}"),
    }
}

fn color_field<'a>(c: &'a mut StageLiveConfig, key: &str) -> &'a mut [f32; 4] {
    let t = &mut c.theme;
    match key {
        "compose.clear_color" => &mut c.compose.clear_color,
        "theme.bg_bar" => &mut t.bg_bar.0,
        "theme.bg_panel" => &mut t.bg_panel.0,
        "theme.bg_raised" => &mut t.bg_raised.0,
        "theme.bg_selected" => &mut t.bg_selected.0,
        "theme.bg_scrim" => &mut t.bg_scrim.0,
        "theme.border_subtle" => &mut t.border_subtle.0,
        "theme.border_focused" => &mut t.border_focused.0,
        "theme.border_urgent" => &mut t.border_urgent.0,
        "theme.text_primary" => &mut t.text_primary.0,
        "theme.text_muted" => &mut t.text_muted.0,
        "theme.accent" => &mut t.accent.0,
        other => panic!("no color {other}"),
    }
}

/// Every numeric key loads unchanged at the limits 6a827fc5 accepted, and is refused, naming
/// the key, just past them: a file that loaded then loads now.
#[test]
fn numeric_keys_keep_the_accepted_limits() {
    for &(key, min, max, min_exclusive) in ACCEPTED {
        let leaf = key.split_once('.').unwrap().1;
        let lowest = if min_exclusive { min + 1e-3 } else { min };
        for v in [lowest, max] {
            let cfg = load(&one_key(key, json!(v)))
                .unwrap_or_else(|e| panic!("{key} = {v} refused: {e}"));
            let mut c = cfg.clone();
            assert_eq!(*float_field(&mut c, key), v, "{key} kept as given");
        }
        let past_max = max + (max.abs() * 0.01).max(0.01);
        let past_min = if min_exclusive {
            min
        } else {
            min - (min.abs() * 0.01).max(0.01)
        };
        // 1e39 overflows f32 to infinity.
        for v in [f64::from(past_max), f64::from(past_min), 1e39, -1e39] {
            let err = load(&one_key(key, json!(v))).expect_err(&format!("{key} = {v}"));
            assert!(err.contains(leaf), "{key} = {v}: {err}");
        }
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut c = StageLiveConfig::default();
            *float_field(&mut c, key) = v;
            assert!(c.validate().is_err(), "{key} = {v} validated");
        }
    }
}

/// Colours: every channel in `0..=1` loads; outside it, or not finite, is refused.
#[test]
fn colour_channels_keep_the_accepted_limits() {
    for &key in COLORS {
        let leaf = key.split_once('.').unwrap().1;
        for ok in [[0.0, 0.0, 0.0, 0.0], [1.0, 1.0, 1.0, 1.0]] {
            let cfg = load(&one_key(key, json!(ok))).unwrap_or_else(|e| panic!("{key}: {e}"));
            let mut c = cfg.clone();
            assert_eq!(*color_field(&mut c, key), ok);
        }
        for bad in [
            json!([-0.01, 0.0, 0.0, 1.0]),
            json!([0.0, 1.01, 0.0, 1.0]),
            json!([0.0, 0.0, 0.0, 1e39]),
        ] {
            let err = load(&one_key(key, bad)).expect_err(key);
            assert!(err.contains(leaf), "{key}: {err}");
        }
        for v in [f32::NAN, f32::INFINITY] {
            let mut c = StageLiveConfig::default();
            color_field(&mut c, key)[2] = v;
            assert!(c.validate().is_err(), "{key} channel {v} validated");
        }
    }
}

#[test]
fn compose_frame_latency_accepts_1_to_3_and_rejects_out_of_range_or_non_int() {
    assert_eq!(StageLiveConfig::default().compose.frame_latency, 2);
    for ok in [1u32, 2, 3] {
        let cfg = load(&one_key("compose.frame_latency", json!(ok)))
            .unwrap_or_else(|e| panic!("compose.frame_latency = {ok} refused: {e}"));
        assert_eq!(cfg.compose.frame_latency, ok);
    }
    for bad in [json!(0), json!(4), json!(-1), json!(1.5), json!("2")] {
        let err = load(&one_key("compose.frame_latency", bad.clone()))
            .expect_err(&format!("compose.frame_latency = {bad} must fail"));
        assert!(
            err.contains("frame_latency"),
            "error should name frame_latency for {bad}: {err}"
        );
    }
}
