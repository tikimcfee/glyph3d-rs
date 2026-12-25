use super::*;
use crate::draw::UiRect;
use crate::plugin_wire::validate_draw_list;
use crate::theme::ThemeTokens;

fn sample_tabs(active: &str) -> Vec<SettingsTabItem> {
    vec![
        SettingsTabItem {
            id: "keybindings".to_owned(),
            label: "Keybindings".to_owned(),
            count: 38,
            active: active == "keybindings",
        },
        SettingsTabItem {
            id: "colors".to_owned(),
            label: "Colors & Theme".to_owned(),
            count: 13,
            active: active == "colors",
        },
        SettingsTabItem {
            id: "geometry".to_owned(),
            label: "Geometry".to_owned(),
            count: 15,
            active: active == "geometry",
        },
        SettingsTabItem {
            id: "behavior".to_owned(),
            label: "Behavior".to_owned(),
            count: 11,
            active: active == "behavior",
        },
    ]
}

#[test]
fn keybindings_tab_with_live_recorder_passes_validation_and_exposes_hit_boxes() {
    let model = SettingsModel {
        tabs: sample_tabs("keybindings"),
        active_title: "Keybindings".to_owned(),
        active_subtitle: "Click any shortcut to record".to_owned(),
        search: SettingsSearchModel::default(),
        pane: SettingsPaneContent::Keybindings {
            recorder: Some(SettingsRecorderModel {
                action_id: "toggle_dock".to_owned(),
                action_label: "Toggle Dock Sidebar".to_owned(),
                ctrl_held: true,
                alt_held: true,
                shift_held: true,
                super_held: true,
                key_label: Some("D".to_owned()),
                live_preview: "Ctrl + Alt + Shift + Super + D".to_owned(),
                can_confirm: true,
            }),
            rows: vec![
                SettingsKeybindRow {
                    action_id: "toggle_dock".to_owned(),
                    group: "Stage".to_owned(),
                    label: "Toggle Dock Sidebar".to_owned(),
                    description: "Collapse or expand the Stage dock sidebar".to_owned(),
                    binding: "Ctrl + Alt + Shift + Super + D".to_owned(),
                    modified: true,
                    recording: true,
                    conflict_label: None,
                },
                SettingsKeybindRow {
                    action_id: "toggle_minimap".to_owned(),
                    group: "Stage".to_owned(),
                    label: "Toggle Minimap".to_owned(),
                    description: "Show or hide minimap".to_owned(),
                    binding: "Super+M".to_owned(),
                    modified: false,
                    recording: false,
                    conflict_label: Some("Toggle Dock Sidebar".to_owned()),
                },
            ],
        },
        color_picker: None,
        scroll_px: 0.0,
        dirty: true,
        status_text: "Unsaved changes".to_owned(),
        status_tone: SettingsStatusTone::Muted,
    };

    let theme = ThemeTokens::dark();
    let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl).expect("keybindings settings draw list valid");

    // Verify key hit boxes exist and close wins over header drag bar.
    for id in [
        "settings:header",
        "settings:close",
        "settings:tab:keybindings",
        "settings:tab:colors",
        "settings:kb:confirm",
        "settings:kb:unbind",
        "settings:kb:cancel",
        "settings:kb:rec:toggle_dock",
        "settings:kb:reset:toggle_dock",
        "settings:save",
        "settings:reset_tab",
        "settings:reset_all",
    ] {
        assert!(
            dl.hit_boxes.iter().any(|hb| hb.id == id),
            "missing hit box '{id}'"
        );
    }
    let close_hb = dl
        .hit_boxes
        .iter()
        .find(|hb| hb.id == "settings:close")
        .unwrap();
    assert_eq!(
        dl.hit_test(
            close_hb.rect[0] + close_hb.rect[2] * 0.5,
            close_hb.rect[1] + close_hb.rect[3] * 0.5
        ),
        Some("settings:close")
    );
    // Live preview text and all 4 modifier pill labels are rendered.
    let on_macos = cfg!(target_os = "macos");
    for needle in [
        "Ctrl",
        "Alt",
        "Shift",
        super_pill_label(on_macos),
        "Ctrl + Alt + Shift + Super + D",
    ] {
        assert!(
            dl.texts.iter().any(|t| t.text == needle),
            "missing live recording text '{needle}'"
        );
    }
}

#[test]
fn properties_tab_renders_all_widget_kinds_and_slices_scroll_cleanly() {
    let rows = vec![
        SettingsPropertyRow {
            key: "theme_preset".to_owned(),
            section: "Theme & Canvas".to_owned(),
            label: "Theme Preset".to_owned(),
            description: "Base palette".to_owned(),
            value: SettingsPropertyValue::Enum {
                value: "Dark".to_owned(),
            },
            modified: false,
        },
        SettingsPropertyRow {
            key: "theme.accent".to_owned(),
            section: "Theme & Canvas".to_owned(),
            label: "Accent Color".to_owned(),
            description: "Primary highlight".to_owned(),
            value: SettingsPropertyValue::Color {
                rgba: [0.42, 0.74, 1.0, 1.0],
                hex: "#6bbdff".to_owned(),
                editing: true,
                has_error: false,
            },
            modified: true,
        },
        SettingsPropertyRow {
            key: "wm.gap".to_owned(),
            section: "Tiling & Chrome".to_owned(),
            label: "Column Gap".to_owned(),
            description: "Space between columns".to_owned(),
            value: SettingsPropertyValue::Float {
                display: "12".to_owned(),
                unit: "px".to_owned(),
                editing: false,
                has_error: false,
            },
            modified: true,
        },
        SettingsPropertyRow {
            key: "anim.enabled".to_owned(),
            section: "Navigation & Animations".to_owned(),
            label: "Animations Enabled".to_owned(),
            description: "Smooth easing".to_owned(),
            value: SettingsPropertyValue::Bool { value: true },
            modified: false,
        },
    ];

    let model = SettingsModel {
        tabs: sample_tabs("colors"),
        active_title: "Colors & Theme".to_owned(),
        active_subtitle: "Palette and theme colors".to_owned(),
        search: SettingsSearchModel::default(),
        pane: SettingsPaneContent::Properties { rows },
        color_picker: None,
        scroll_px: 0.0,
        dirty: false,
        status_text: "Saved to stage.json".to_owned(),
        status_tone: SettingsStatusTone::Success,
    };

    let theme = ThemeTokens::dark();
    let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl).expect("properties settings draw list valid");
    for id in [
        "settings:prop:prev:theme_preset",
        "settings:prop:next:theme_preset",
        "settings:prop:edit:theme.accent",
        "settings:prop:reset:theme.accent",
        "settings:prop:dec:wm.gap",
        "settings:prop:edit:wm.gap",
        "settings:prop:inc:wm.gap",
        "settings:prop:toggle:anim.enabled",
    ] {
        assert!(
            dl.hit_boxes.iter().any(|hb| hb.id == id),
            "missing property hit box '{id}'"
        );
    }

    // Degenerate / tiny sizes never produce invalid NaN/negative geometry.
    for tiny in [(0.0, 0.0), (80.0, 80.0), (320.0, 240.0), (f32::NAN, 400.0)] {
        let tiny_dl = build_settings(&model, tiny, &theme);
        validate_draw_list(&tiny_dl).expect("tiny size must still validate");
    }
}

#[test]
fn settings_shell_and_pane_backgrounds_are_opaque_and_preserve_theme_rgb() {
    let model = SettingsModel {
        tabs: sample_tabs("behavior"),
        active_title: "Behavior & Dock".to_owned(),
        active_subtitle: "Dock and behavior".to_owned(),
        search: SettingsSearchModel::default(),
        pane: SettingsPaneContent::Properties { rows: Vec::new() },
        color_picker: None,
        scroll_px: 0.0,
        dirty: false,
        status_text: "Config: stage.json".to_owned(),
        status_tone: SettingsStatusTone::Muted,
    };
    for theme in [
        ThemeTokens::dark(),
        ThemeTokens::high_contrast(),
        ThemeTokens::warm(),
    ] {
        let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("opaque settings draw list valid");
        // Outer card (`z == 0.0`) and pane backgrounds (`z <= 0.05`) must all have alpha == 1.0.
        let shell_rects: Vec<&UiRect> = dl.rects.iter().filter(|r| r.z <= 0.05).collect();
        assert!(
            shell_rects.len() >= 5,
            "expected outer card + header + sidebar + content + footer shell rects"
        );
        for r in &shell_rects {
            assert!(
                (r.fill[3] - 1.0).abs() < 1e-6,
                "settings shell rect {:?} (z={}) must be fully opaque, got alpha={}",
                r.rect,
                r.z,
                r.fill[3]
            );
        }
        assert_eq!(shell_rects[0].fill[0..3], theme.bg_panel.0[0..3]);
    }
}

#[test]
fn super_pill_label_matches_platform_conventions() {
    assert_eq!(super_pill_label(true), "Cmd");
    assert_eq!(super_pill_label(false), "Super");
}

#[test]
fn search_results_and_empty_search_state_render_and_validate_cleanly() {
    let theme = ThemeTokens::dark();
    let active_model = SettingsModel {
        tabs: sample_tabs(""),
        active_title: "Search Results".to_owned(),
        active_subtitle: "Matching across all categories".to_owned(),
        search: SettingsSearchModel {
            query: "dock".to_owned(),
            focused: true,
            scope_all: true,
            match_count: 2,
            total_count: 82,
        },
        pane: SettingsPaneContent::SearchResults {
            recorder: None,
            rows: vec![
                SettingsSearchItem::Keybind(SettingsKeybindRow {
                    action_id: "toggle_dock".to_owned(),
                    group: "Stage".to_owned(),
                    label: "Toggle Dock Sidebar".to_owned(),
                    description: "Collapse or expand the Stage dock sidebar".to_owned(),
                    binding: "Super+B".to_owned(),
                    modified: false,
                    recording: false,
                    conflict_label: None,
                }),
                SettingsSearchItem::Property {
                    category: "Behavior".to_owned(),
                    row: SettingsPropertyRow {
                        key: "dock.width".to_owned(),
                        section: "Dock Sidebar".to_owned(),
                        label: "Dock Sidebar Width".to_owned(),
                        description: "Expanded width of the Stage dock sidebar".to_owned(),
                        value: SettingsPropertyValue::Float {
                            display: "240".to_owned(),
                            unit: "px".to_owned(),
                            editing: false,
                            has_error: false,
                        },
                        modified: false,
                    },
                },
            ],
        },
        color_picker: None,
        scroll_px: 0.0,
        dirty: false,
        status_text: "Config: stage.json".to_owned(),
        status_tone: SettingsStatusTone::Muted,
    };
    let dl = build_settings(&active_model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl).expect("active search draw list valid");
    for id in [
        "settings:search:input",
        "settings:search:scope_all",
        "settings:search:clear",
        "settings:kb:rec:toggle_dock",
        "settings:prop:inc:dock.width",
    ] {
        assert!(
            dl.hit_boxes.iter().any(|hb| hb.id == id),
            "missing search hit box '{id}'"
        );
    }
    // Clear button wins hit-testing over the search input bar.
    let clear_hb = dl
        .hit_boxes
        .iter()
        .find(|hb| hb.id == "settings:search:clear")
        .unwrap();
    assert_eq!(
        dl.hit_test(
            clear_hb.rect[0] + clear_hb.rect[2] * 0.5,
            clear_hb.rect[1] + clear_hb.rect[3] * 0.5
        ),
        Some("settings:search:clear")
    );
    assert!(dl.texts.iter().any(|t| t.text == "dock|"));
    assert!(dl.texts.iter().any(|t| t.text == "2 / 82 matches"));

    // Empty search state renders friendly empty notice and validates cleanly.
    let empty_model = SettingsModel {
        search: SettingsSearchModel {
            query: "zzzznope".to_owned(),
            focused: true,
            scope_all: true,
            match_count: 0,
            total_count: 82,
        },
        pane: SettingsPaneContent::SearchResults {
            recorder: None,
            rows: Vec::new(),
        },
        ..active_model
    };
    let empty_dl = build_settings(&empty_model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&empty_dl).expect("empty search draw list valid");
    assert!(empty_dl
        .texts
        .iter()
        .any(|t| t.text == "No matching settings or keybindings"));
    assert!(empty_dl.texts.iter().any(|t| t.text == "0 / 82 matches"));
}

#[test]
fn settings_clip_region_emits_subsection_headers_scrollbar_and_clips_hit_boxes() {
    let theme = ThemeTokens::dark();
    let mut rows = Vec::new();
    for i in 0..16 {
        rows.push(SettingsPropertyRow {
            key: format!("prop.{i}"),
            section: if i < 8 {
                "First Group".to_owned()
            } else {
                "Second Group".to_owned()
            },
            label: format!("Setting {i}"),
            description: format!("Description {i}"),
            value: SettingsPropertyValue::Bool { value: i % 2 == 0 },
            modified: false,
        });
    }
    let mut model = SettingsModel {
        tabs: sample_tabs("colors"),
        active_title: "Colors & Theme".to_owned(),
        active_subtitle: "Grouped properties".to_owned(),
        search: SettingsSearchModel::default(),
        pane: SettingsPaneContent::Properties { rows },
        color_picker: None,
        scroll_px: 0.0,
        dirty: false,
        status_text: String::new(),
        status_tone: SettingsStatusTone::Muted,
    };
    let metrics = settings_list_metrics(&model, SETTINGS_DEFAULT_SIZE, &theme);
    assert!(metrics.max_scroll_px > 200.0);

    let dl_top = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl_top).expect("top settings draw list valid");
    assert!(
        dl_top.clips[0]
            .texts
            .iter()
            .any(|t| t.text == "FIRST GROUP"),
        "expected uppercase subsection header inside clip at scroll=0"
    );

    model.scroll_px = 37.5; // Mid-row pixel scroll (culls FIRST GROUP above viewport)
    let dl = build_settings(&model, SETTINGS_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl).expect("mid-scroll settings draw list valid");
    assert_eq!(
        dl.clips.len(),
        1,
        "expected 1 UiClipRegion for settings list"
    );
    let clip = &dl.clips[0];
    assert_eq!(clip.rect, metrics.viewport_rect);
    assert!(
        !clip.texts.iter().any(|t| t.text == "FIRST GROUP"),
        "scrolled-past header should be culled"
    );
    // Slim scrollbar emitted outside clip region, and no legacy pagination arrows.
    assert!(dl
        .rects
        .iter()
        .any(|r| (r.rect[2] - crate::scroll::SCROLLBAR_WIDTH_PX).abs() < 0.05));
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "settings:scroll_up" || hb.id == "settings:scroll_down"));
    // Every clipped property hit box stays strictly inside viewport_rect.
    let vp = metrics.viewport_rect;
    for hb in dl
        .hit_boxes
        .iter()
        .filter(|hb| hb.id.starts_with("settings:prop:"))
    {
        assert!(
            hb.rect[1] >= vp[1] - 0.01 && hb.rect[1] + hb.rect[3] <= vp[1] + vp[3] + 0.01,
            "hit box {} {:?} escaped viewport {:?}",
            hb.id,
            hb.rect,
            vp
        );
    }
}
