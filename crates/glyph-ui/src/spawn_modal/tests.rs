//! Unit tests for the Fleet Spawn modal (`Agent | Shell` layout, hit boxes, serde, and viewports).

use super::painter::{DEFAULT_MODEL_PLACEHOLDER, REMOTE_OPTIONS_NOTICE};
use super::*;
use crate::draw::UiDrawList;
use crate::theme::ThemeTokens;
use crate::validate_draw_list;

fn center_of(r: [f32; 4]) -> (f32, f32) {
    (r[0] + r[2] * 0.5, r[1] + r[3] * 0.5)
}

fn sample_agent_model() -> SpawnModalModel {
    SpawnModalModel {
        mode: SpawnMode::Agent,
        focused_field: SpawnField::Name,
        hosts: vec![
            SpawnHostChoice {
                host: "local-box".into(),
                is_local: true,
                online: true,
                roster_count: 6,
            },
            SpawnHostChoice {
                host: "peer-a".into(),
                is_local: false,
                online: true,
                roster_count: 3,
            },
            SpawnHostChoice {
                host: "peer-off".into(),
                is_local: false,
                online: false,
                roster_count: 0,
            },
        ],
        selected_host: 0,
        harnesses: vec![
            SpawnHarnessChoice {
                backend: "claude".into(),
                label: "Claude".into(),
                model_count: 4,
                available: true,
            },
            SpawnHarnessChoice {
                backend: "agy".into(),
                label: "AGY".into(),
                model_count: 3,
                available: true,
            },
            SpawnHarnessChoice {
                backend: "codex".into(),
                label: "Codex".into(),
                model_count: 1,
                available: false,
            },
        ],
        selected_harness: Some(0),
        models: vec![
            SpawnModelChoice {
                model: String::new(),
                label: "default".into(),
                default_effort: None,
                available: true,
                is_recent: false,
            },
            SpawnModelChoice {
                model: "opus".into(),
                label: "opus".into(),
                default_effort: Some("high".into()),
                available: true,
                is_recent: false,
            },
            SpawnModelChoice {
                model: "sonnet".into(),
                label: "sonnet".into(),
                default_effort: Some("medium".into()),
                available: true,
                is_recent: false,
            },
            SpawnModelChoice {
                model: "haiku".into(),
                label: "haiku".into(),
                default_effort: Some("low".into()),
                available: false,
                is_recent: false,
            },
            SpawnModelChoice {
                model: "claude-4-custom".into(),
                label: "claude-4-custom".into(),
                default_effort: None,
                available: true,
                is_recent: true,
            },
        ],
        selected_model: Some(1),
        model_input: "opus".into(),
        selected_effort: Some("high".into()),
        name: String::new(),
        name_placeholder: "stage-feature-1".into(),
        cwd: "~/dev/app".into(),
        cwd_chips: vec!["~/dev/app".into(), "~/dev/tools".into()],
        trust_workspace: true,
        skip_permissions: true,
        ..SpawnModalModel::default()
    }
}

#[test]
fn agent_mode_manual_emits_harness_model_effort_options_and_validates() {
    let theme = ThemeTokens::dark();
    let model = sample_agent_model();

    for (w, h) in [(1280.0, 800.0), (1600.0, 1000.0), (1280.0, 720.0)] {
        let dl = build_spawn_modal(&model, (w, h), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("invalid at {w}x{h}: {e}"));

        let expected = [
            "spawn:backdrop",
            "spawn:card",
            "spawn:close",
            "spawn:mode:agent",
            "spawn:mode:shell",
            "spawn:host:0",
            "spawn:host:1",
            "spawn:host:2",
            "spawn:refresh_roster",
            "spawn:harness:0",
            "spawn:harness:1",
            "spawn:harness:2",
            "spawn:harness:custom",
            "spawn:harness:auto",
            "spawn:model:0",
            "spawn:model:1",
            "spawn:model:2",
            "spawn:model:3",
            "spawn:model:4",
            "spawn:field:model",
            "spawn:effort:default",
            "spawn:effort:low",
            "spawn:effort:medium",
            "spawn:effort:high",
            "spawn:effort:xhigh",
            "spawn:effort:max",
            "spawn:field:name",
            "spawn:field:cwd",
            "spawn:cwd_chip:0",
            "spawn:cwd_chip:1",
            "spawn:toggle_trust",
            "spawn:toggle_skip_perms",
            "spawn:submit",
        ];
        for id in expected {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|hb| hb.id == id)
                .unwrap_or_else(|| panic!("missing hit box '{id}' at {w}x{h}"));
            if id != "spawn:backdrop" && id != "spawn:card" {
                let (cx, cy) = center_of(hb.rect);
                assert_eq!(
                    dl.hit_test(cx, cy),
                    Some(id),
                    "center of '{id}' should win hit_test at {w}x{h}"
                );
            }
        }

        // Manual mode must NOT emit --pick chips or backend field when custom is inactive.
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|hb| hb.id.starts_with("spawn:pick:")));
        assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:backend"));

        // Clicking outside the card hits `spawn:backdrop`.
        assert_eq!(dl.hit_test(4.0, 4.0), Some("spawn:backdrop"));
        // Host pills mark (local), offline status, and roster counts.
        assert!(dl.texts.iter().any(|t| t.text == "local-box (local) · 6"));
        assert!(dl.texts.iter().any(|t| t.text == "peer-a · 3"));
        assert!(dl.texts.iter().any(|t| t.text == "peer-off (offline)"));
        // Harness pills show clean labels + counts.
        assert!(dl.texts.iter().any(|t| t.text == "Claude · 4"));
        assert!(dl.texts.iter().any(|t| t.text == "AGY · 3"));
        assert!(dl.texts.iter().any(|t| t.text == "+ custom"));
        assert!(dl.texts.iter().any(|t| t.text == "Auto (--pick)"));
        // Clean short model chips (no redundant harness/ or speed/cost clutter).
        assert!(dl.texts.iter().any(|t| t.text == "default"));
        assert!(dl.texts.iter().any(|t| t.text == "opus"));
        assert!(dl.texts.iter().any(|t| t.text == "haiku"));
        // Both checkboxes render side-by-side on the same row.
        let trust_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "spawn:toggle_trust")
            .unwrap();
        let skip_hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == "spawn:toggle_skip_perms")
            .unwrap();
        assert!((trust_hb.rect[1] - skip_hb.rect[1]).abs() < 0.5);
        assert!(skip_hb.rect[0] > trust_hb.rect[0] + trust_hb.rect[2]);
        assert!(dl.texts.iter().any(|t| t.text == "[✓] Trust workspace"));
        assert!(dl.texts.iter().any(|t| t.text == "[✓] Skip permissions"));
        assert!(dl.texts.iter().any(|t| t.text == "Spawn Agent"));
    }
}

#[test]
fn custom_harness_shows_backend_input_alongside_model_and_effort() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.custom_harness_active = true;
    model.custom_harness = "kimi".into();
    model.focused_field = SpawnField::Backend;
    model.models = vec![SpawnModelChoice {
        model: String::new(),
        label: "default".into(),
        ..Default::default()
    }];
    model.selected_model = Some(0);
    model.model_input.clear();

    let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&dl).expect("valid custom harness modal");
    for id in [
        "spawn:harness:custom",
        "spawn:field:backend",
        "spawn:model:0",
        "spawn:field:model",
        "spawn:effort:default",
        "spawn:toggle_trust",
        "spawn:toggle_skip_perms",
    ] {
        let hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .unwrap_or_else(|| panic!("missing hit box '{id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id));
    }
    assert!(dl.texts.iter().any(|t| t.text == "kimi"));
    assert!(dl.texts.iter().any(|t| t.text == DEFAULT_MODEL_PLACEHOLDER));
}

#[test]
fn auto_pick_mode_shows_pick_chips_and_hides_model_and_effort() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.auto_pick_active = true;
    model.selected_pick = Some("review".into());

    let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&dl).expect("valid auto-pick modal");

    for kind in DEFAULT_PICK_KINDS {
        let id = format!("spawn:pick:{kind}");
        let hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .unwrap_or_else(|| panic!("missing pick hit box '{id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
    }
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id.starts_with("spawn:model:")));
    assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:model"));
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id.starts_with("spawn:effort:")));
    assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:backend"));
}

#[test]
fn model_chips_support_up_to_four_rows_without_truncating_many_models() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.models = (0..14)
        .map(|i| SpawnModelChoice {
            model: if i == 0 {
                String::new()
            } else {
                format!("model-tier-{i}")
            },
            label: if i == 0 {
                "default".into()
            } else {
                format!("model-tier-{i}")
            },
            default_effort: None,
            available: i % 5 != 4,
            is_recent: i >= 12,
        })
        .collect();
    model.selected_model = Some(0);
    model.model_input.clear();

    let dl = build_spawn_modal(&model, (1600.0, 1000.0), &theme);
    validate_draw_list(&dl).expect("valid many-models modal");
    for i in 0..14 {
        let id = format!("spawn:model:{i}");
        let hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .unwrap_or_else(|| panic!("model chip '{id}' should not be clipped"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
    }
}

#[test]
fn remote_host_replaces_both_option_toggles_with_remote_notice() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.selected_host = 1; // remote peer-a

    let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&dl).expect("valid remote agent modal");
    assert!(
        !dl.hit_boxes.iter().any(|hb| hb.id == "spawn:toggle_trust"),
        "remote hosts must not expose spawn:toggle_trust"
    );
    assert!(
        !dl.hit_boxes
            .iter()
            .any(|hb| hb.id == "spawn:toggle_skip_perms"),
        "remote hosts must not expose spawn:toggle_skip_perms"
    );
    assert!(
        dl.texts.iter().any(|t| t.text == REMOTE_OPTIONS_NOTICE),
        "remote hosts must render trust & permission notice"
    );
}

#[test]
fn shell_mode_renders_namespace_cwd_command_and_chips() {
    let theme = ThemeTokens::dark();
    let model = SpawnModalModel {
        mode: SpawnMode::Shell,
        focused_field: SpawnField::Namespace,
        hosts: vec![
            SpawnHostChoice {
                host: "local-box".into(),
                is_local: true,
                online: true,
                roster_count: 3,
            },
            SpawnHostChoice {
                host: "remote-box".into(),
                is_local: false,
                online: true,
                roster_count: 1,
            },
        ],
        selected_host: 1,
        namespace: "work".into(),
        namespace_chips: vec!["default".into(), "work".into(), "agents".into()],
        cwd: "~/dev".into(),
        cwd_chips: vec!["~/dev".into(), "~/notes".into()],
        command: "htop".into(),
        ..SpawnModalModel::default()
    };

    let dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&dl).expect("valid shell modal");

    for id in [
        "spawn:backdrop",
        "spawn:card",
        "spawn:close",
        "spawn:mode:agent",
        "spawn:mode:shell",
        "spawn:host:0",
        "spawn:host:1",
        "spawn:field:ns",
        "spawn:ns_chip:0",
        "spawn:ns_chip:1",
        "spawn:ns_chip:2",
        "spawn:field:cwd",
        "spawn:cwd_chip:0",
        "spawn:cwd_chip:1",
        "spawn:field:cmd",
        "spawn:submit",
    ] {
        let hb = dl
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .unwrap_or_else(|| panic!("missing shell hit box '{id}'"));
        if id != "spawn:backdrop" && id != "spawn:card" {
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id));
        }
    }
    assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:name"));
    assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:field:model"));
    assert!(!dl.hit_boxes.iter().any(|hb| hb.id == "spawn:toggle_trust"));
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "spawn:toggle_skip_perms"));
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "spawn:refresh_roster"));
    assert!(dl.texts.iter().any(|t| t.text == "Open Shell"));
}

#[test]
fn loading_empty_roster_and_error_banner_states_render_cleanly() {
    let theme = ThemeTokens::warm();
    let mut model = SpawnModalModel {
        roster_loading: true,
        error: Some("Host 'peer-off' is offline".into()),
        ..SpawnModalModel::default()
    };

    let loading_dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&loading_dl).expect("valid loading modal");
    assert!(loading_dl
        .texts
        .iter()
        .any(|t| t.text == "Loading host roster..."));
    assert!(loading_dl
        .texts
        .iter()
        .any(|t| t.text == "Host 'peer-off' is offline"));
    // Model input remains editable even while roster is loading.
    assert!(loading_dl
        .hit_boxes
        .iter()
        .any(|hb| hb.id == "spawn:field:model"));

    model.roster_loading = false;
    model.roster_error = Some("roster timed out".into());
    let empty_err_dl = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&empty_err_dl).expect("valid empty-roster error modal");
    assert!(empty_err_dl
        .texts
        .iter()
        .any(|t| t.text == "roster timed out"));
}

#[test]
fn degenerate_and_narrow_viewports_always_validate() {
    let theme = ThemeTokens::high_contrast();
    let mut model = sample_agent_model();
    model.custom_harness_active = true;
    model.error = Some("Validation failed".into());

    for (w, h) in [
        (0.0, 0.0),
        (-10.0, 100.0),
        (f32::NAN, 400.0),
        (100.0, 80.0),
        (320.0, 240.0),
        (480.0, 360.0),
        (800.0, 600.0),
        (1280.0, 800.0),
        (1920.0, 1080.0),
    ] {
        let dl = build_spawn_modal(&model, (w, h), &theme);
        validate_draw_list(&dl)
            .unwrap_or_else(|e| panic!("spawn modal failed validation at ({w}, {h}): {e}"));
    }
}

#[test]
fn serde_roundtrip_and_defaults() {
    let empty: SpawnModalModel = serde_json::from_str("{}").expect("default json");
    assert_eq!(empty.mode, SpawnMode::Agent);
    assert_eq!(empty.focused_field, SpawnField::Name);
    assert_eq!(empty.pick_kinds.len(), DEFAULT_PICK_KINDS.len());
    assert!(!empty.auto_pick_active);
    assert!(!empty.custom_harness_active);
    assert!(empty.trust_workspace);
    assert!(empty.skip_permissions);

    assert_eq!(SpawnField::Backend.as_str(), "backend");
    assert_eq!(SpawnField::Model.as_str(), "model");
    assert_eq!(
        DEFAULT_EFFORT_LEVELS,
        ["default", "low", "medium", "high", "xhigh", "max"]
    );

    let host: SpawnHostChoice = serde_json::from_str(r#"{"host":"node1"}"#).expect("host");
    assert!(host.online);
    assert!(!host.is_local);

    let harness: SpawnHarnessChoice =
        serde_json::from_str(r#"{"backend":"claude","model_count":4}"#).expect("harness");
    assert!(harness.available);
    assert_eq!(harness.pill_label(), "claude · 4");

    let default_model: SpawnModelChoice = serde_json::from_str("{}").expect("default model");
    assert!(default_model.available);
    assert_eq!(default_model.chip_label(), "default");

    let custom_model: SpawnModelChoice =
        serde_json::from_str(r#"{"model":"gemini-4-helium"}"#).expect("custom model");
    assert_eq!(custom_model.chip_label(), "gemini-4-helium");

    let full = sample_agent_model();
    let json = serde_json::to_string(&full).expect("serialize");
    let back: SpawnModalModel = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, full);
}

#[test]
fn caret_position_card_shield_and_selected_effort_and_model_styling() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.selected_model = Some(1);
    model.selected_effort = None; // None highlights "default"
    model.name = "builder-agent".into();
    model.name_cursor = Some(3);

    let dl_mid = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    validate_draw_list(&dl_mid).expect("valid mid-caret modal");

    // Dead space inside card corner is shielded by `spawn:card`.
    let card = dl_mid
        .hit_boxes
        .iter()
        .find(|hb| hb.id == "spawn:card")
        .expect("card hit box");
    assert_eq!(
        dl_mid.hit_test(card.rect[0] + 4.0, card.rect[1] + 4.0),
        Some("spawn:card")
    );

    // Selected model chip and `"default"` effort pill get `bg_selected` fill.
    for id in ["spawn:model:1", "spawn:effort:default"] {
        let hb = dl_mid
            .hit_boxes
            .iter()
            .find(|hb| hb.id == id)
            .unwrap_or_else(|| panic!("missing '{id}'"));
        let rect = dl_mid
            .rects
            .iter()
            .find(|r| r.rect == hb.rect)
            .unwrap_or_else(|| panic!("missing rect for '{id}'"));
        assert_eq!(rect.fill, theme.bg_selected.0);
    }

    // Caret rect sits inside `spawn:field:name` and advances rightward when cursor moves to end.
    let name_hb = dl_mid
        .hit_boxes
        .iter()
        .find(|hb| hb.id == "spawn:field:name")
        .expect("name field hit box");
    let find_caret_x = |dl: &UiDrawList| -> f32 {
        dl.rects
            .iter()
            .find(|r| {
                (r.rect[2] - 1.5).abs() < 0.05
                    && r.rect[0] >= name_hb.rect[0]
                    && r.rect[0] <= name_hb.rect[0] + name_hb.rect[2]
                    && r.rect[1] >= name_hb.rect[1]
                    && r.rect[1] <= name_hb.rect[1] + name_hb.rect[3]
            })
            .expect("focused input caret rect")
            .rect[0]
    };
    let mid_x = find_caret_x(&dl_mid);

    model.name_cursor = None;
    let dl_end = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    let end_x = find_caret_x(&dl_end);
    assert!(
        end_x > mid_x,
        "end-of-text caret ({end_x}) should be right of mid-text caret ({mid_x})"
    );
}

#[test]
fn submitting_state_updates_primary_cta_label() {
    let theme = ThemeTokens::dark();
    let mut model = sample_agent_model();
    model.submitting = true;
    let dl_agent = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    assert!(dl_agent.texts.iter().any(|t| t.text == "Spawning..."));

    model.mode = SpawnMode::Shell;
    let dl_shell = build_spawn_modal(&model, (1280.0, 800.0), &theme);
    assert!(dl_shell.texts.iter().any(|t| t.text == "Opening..."));
}
