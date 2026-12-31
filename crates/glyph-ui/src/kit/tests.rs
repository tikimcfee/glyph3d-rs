//! Comprehensive unit tests for `glyph_ui::kit`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::audit::{audit_draw_list, AuditConfig, AuditKind};
use crate::draw::{CustomPassOrder, ScrollViewportMeta, ShaderId, UiCustomPass, UiRect, UiTextFx};
use crate::inspect::{SurfaceTestHarness, UiTape};
use crate::kit::app::{
    DragEvent, DragPhase, GlyphApp, HostCtx, KitSurface, PollerControl, DRAG_THRESHOLD_PX,
};
use crate::kit::audio_widgets::{knob_step_from_drag, slider_norm_from_x, waveform_pos_from_x};
use crate::kit::canvas::Canvas;
use crate::kit::focus::{
    apply_ime_commit, apply_numeric_text_edit, apply_text_edit, translate_text_edit_key,
    FocusManager, FocusTransition, KeyInput, KeyOutcome, LogicalKey, NamedKey, TextEditAction,
};
use crate::kit::frame::{BuiltFrame, FrameCtx};
use crate::kit::geom::fit_path_tail;
use crate::kit::layout_helpers::{RowCursor, WrapRow};
use crate::kit::scroll_box::{resolve_content_height, ScrollInput, ScrollMetrics};
use crate::kit::settings_modal::{
    build_settings_modal, parse_settings_hit, SettingsAction, SettingsChoice, SettingsExtraRow,
    SettingsModalView, ShortcutEntry,
};
use crate::kit::style::{
    badge_style, chip_style, composite_over, ensure_contrast, rich_button_fill, solid_btn_style,
    tinted_btn_style, ButtonTone, SemanticColors, BUTTON_INK_LIGHT, WCAG_AA_TEXT_RATIO,
};
use crate::kit::table::{ColAlign, ColWidth, ColumnSpec, SolvedColumns};
use crate::kit::widgets::{
    BannerTone, BarSegment, ChoiceItem, ChoiceStyle, ConfirmOutcome, ConfirmState, ReserveMarker,
};
use crate::kit::z;
use crate::plugin_wire::validate_surface_frame;
use crate::scroll::{ScrollAnchor, ScrollState, SCROLLBAR_GUTTER_PX};
use crate::surface::{
    CapabilityRequest, GrantedCapabilities, KeyMods, SurfaceAction, SurfaceButton, SurfaceEvent,
    SurfaceFrame, SurfaceScrollUnit, WakeRequest,
};
use crate::text_input::TextInputState;
use crate::text_measure::TextStyle;
use crate::theme::{Color, ThemePatch, ThemePreference, ThemeTokens, THEME_PRESETS};

#[test]
fn contrast_calibration_passes_wcag_aa_across_all_12_themes_and_extreme_accents() {
    let extreme_accents = [
        Color::rgb_hex(0xffff00, 1.0), // pure yellow
        Color::rgb_hex(0x00ffff, 1.0), // pure cyan
        Color::rgb_hex(0xffffff, 1.0), // pure white
        Color::rgb_hex(0x000000, 1.0), // pure black
        Color::rgb_hex(0x00ff00, 1.0), // neon lime
        Color::rgb_hex(0xff40c0, 1.0), // hot magenta
        Color::rgb_hex(0xfabd2f, 1.0), // gruvbox bright yellow
        Color::rgb_hex(0xf59e0b, 1.0), // bright amber
        Color::rgb_hex(0x1d4ed8, 1.0), // deep royal blue
        Color::rgb_hex(0x777777, 1.0), // neutral mid-gray
    ];

    for preset in THEME_PRESETS {
        let theme = (preset.build_tokens)();
        let sem = SemanticColors::from_theme(&theme);

        // Semantic accents must meet >= 4.5:1 over both bg_panel and bg_raised.
        for (name, col) in [
            ("success", sem.success),
            ("warning", sem.warning),
            ("danger", sem.danger),
            ("info", sem.info),
        ] {
            for bg in [theme.bg_panel, theme.bg_raised] {
                let ratio = col.contrast_ratio(bg);
                assert!(
                    ratio >= WCAG_AA_TEXT_RATIO - 0.01,
                    "{} semantic {name} contrast {ratio:.2} < 4.5",
                    preset.name
                );
            }
        }

        // Solid buttons (preset accents + extreme accents, idle + hovered).
        for accent in [theme.accent, sem.success, sem.warning, sem.danger]
            .into_iter()
            .chain(extreme_accents)
        {
            for hovered in [false, true] {
                let fill = rich_button_fill(accent, hovered);
                let ratio = fill.contrast_ratio(BUTTON_INK_LIGHT);
                assert!(
                    ratio >= WCAG_AA_TEXT_RATIO - 0.01,
                    "{} solid fill ({:?}, hov={hovered}) contrast {ratio:.2} < 4.5",
                    preset.name,
                    accent.to_hex()
                );

                let solid = solid_btn_style(accent, hovered, false, &theme);
                assert!(
                    solid.text.contrast_ratio(solid.fill) >= WCAG_AA_TEXT_RATIO - 0.01,
                    "{} solid_btn_style contrast failed",
                    preset.name
                );

                // Tinted buttons over bg_panel and bg_raised.
                let tinted = tinted_btn_style(accent, hovered, false, &theme);
                for surf in [theme.bg_panel, theme.bg_raised] {
                    let eff_bg = composite_over(tinted.fill, surf);
                    let r = tinted.text.contrast_ratio(eff_bg);
                    assert!(
                        r >= WCAG_AA_TEXT_RATIO - 0.01,
                        "{} tinted_btn ({}, hov={hovered}) contrast {r:.2} < 4.5",
                        preset.name,
                        accent.to_hex()
                    );
                }

                // Badges over bg_panel and bg_raised.
                let badge = badge_style(accent, &theme);
                for surf in [theme.bg_panel, theme.bg_raised] {
                    let eff_bg = composite_over(badge.fill, surf);
                    let r = badge.text.contrast_ratio(eff_bg);
                    assert!(
                        r >= WCAG_AA_TEXT_RATIO - 0.01,
                        "{} badge ({}) contrast {r:.2} < 4.5",
                        preset.name,
                        accent.to_hex()
                    );
                }
            }
        }

        // Active chips across bg_panel and bg_raised.
        for hovered in [false, true] {
            let chip = chip_style(&theme, true, hovered);
            for surf in [theme.bg_panel, theme.bg_raised] {
                let eff_bg = composite_over(chip.fill, surf);
                let r = chip.text.contrast_ratio(eff_bg);
                assert!(
                    r >= WCAG_AA_TEXT_RATIO - 0.01,
                    "{} active chip (hov={hovered}) contrast {r:.2} < 4.5",
                    preset.name
                );
            }
        }
    }

    // ensure_contrast handles extreme mid-gray background too.
    let mid_gray = Color::rgb_hex(0x767676, 1.0);
    let calibrated = ensure_contrast(mid_gray, mid_gray, WCAG_AA_TEXT_RATIO);
    assert!(
        calibrated.contrast_ratio(mid_gray) >= WCAG_AA_TEXT_RATIO - 0.01,
        "ensure_contrast failed on mid-gray: ratio={:.2}",
        calibrated.contrast_ratio(mid_gray)
    );
}

#[test]
fn all_16_widgets_pass_strict_and_two_tier_contrast_audit_across_all_12_themes() {
    let peaks: Vec<f32> = (0..120)
        .map(|i| ((i as f32 * 0.27).sin().abs() * 0.85 + 0.1).min(1.0))
        .collect();
    let input_empty = TextInputState::new();
    let input_filled = TextInputState::with_text("alpha/beta/gamma.wav");
    let extra_rows = vec![SettingsExtraRow {
        label: "Sample Rate".to_owned(),
        value: "48 kHz".to_owned(),
        choices: vec![
            SettingsChoice {
                label: "44.1k".to_owned(),
                hit_id: "sr:44100".to_owned(),
                active: false,
            },
            SettingsChoice {
                label: "48k".to_owned(),
                hit_id: "sr:48000".to_owned(),
                active: true,
            },
        ],
        action_label: Some("Reset".to_owned()),
        action_hit_id: Some("reset".to_owned()),
    }];
    let shortcuts = [
        ShortcutEntry {
            key: "Space",
            desc: "Play / Pause",
        },
        ShortcutEntry {
            key: ",",
            desc: "Settings",
        },
        ShortcutEntry {
            key: "Esc",
            desc: "Close",
        },
    ];
    let col_specs = [
        ColumnSpec {
            id: "name",
            label: "NAME",
            width: ColWidth::Flex {
                weight: 2.0,
                min: 120.0,
            },
            align: ColAlign::Left,
            priority: 0,
            min_width: 100.0,
        },
        ColumnSpec {
            id: "rate",
            label: "RATE",
            width: ColWidth::Fixed(72.0),
            align: ColAlign::Right,
            priority: 1,
            min_width: 64.0,
        },
        ColumnSpec {
            id: "status",
            label: "STATUS",
            width: ColWidth::Fixed(80.0),
            align: ColAlign::Center,
            priority: 2,
            min_width: 64.0,
        },
    ];

    for preset in THEME_PRESETS {
        let theme = (preset.build_tokens)();
        let sem = SemanticColors::from_theme(&theme);
        let clear = preset.clear_color;
        let pref = ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
        };
        let ctx = FrameCtx {
            viewport: (1160.0, 820.0),
            theme: &theme,
            clear_color: clear,
            active_theme_name: preset.name,
            desktop_theme_name: preset.name,
            theme_pref: &pref,
            has_app_patch: true,
            hovered: Some("btn:solid"),
            focused: true,
            caps: GrantedCapabilities::default(),
            pause_when_unfocused: Some(true),
        };

        let mut c = Canvas::from_ctx(&ctx);
        let _ = c.flat([0.0, 0.0, 1160.0, 820.0], Color(clear), 0.0, z::BG);

        // 8. Banner
        let _ = c.banner(
            [12.0, 12.0, 1136.0, 36.0],
            BannerTone::Warning,
            "Audio buffer underrun recovered automatically",
            Some(("Inspect", "banner:act")),
            Some("banner:dismiss"),
        );

        // 6. Card + 1. Button (4 tones + disabled) + 2. ConfirmButton (idle & armed) + 3. TogglePill + 7. StatusBadge
        let top_inner = c.card(
            [12.0, 56.0, 1136.0, 120.0],
            Some("CONTROLS"),
            Some(sem.info),
        );
        let mut r1 = RowCursor::new([top_inner[0], top_inner[1] + 6.0, top_inner[2], 32.0], 10.0);
        if let Some(b) = r1.take_left(84.0, 28.0, 6.0) {
            let _ = c.button(
                b,
                Some("btn:solid"),
                "Export",
                ButtonTone::Solid(theme.accent),
                false,
            );
        }
        if let Some(b) = r1.take_left(84.0, 28.0, 6.0) {
            let _ = c.button(b, Some("btn:subtle"), "Reload", ButtonTone::Subtle, false);
        }
        if let Some(b) = r1.take_left(84.0, 28.0, 6.0) {
            let _ = c.button(
                b,
                Some("btn:tinted"),
                "Stop",
                ButtonTone::Tinted(sem.danger),
                false,
            );
        }
        if let Some(b) = r1.take_left(76.0, 28.0, 6.0) {
            let _ = c.button(b, Some("btn:ghost"), "Help", ButtonTone::Ghost, false);
        }
        if let Some(b) = r1.take_left(86.0, 28.0, 6.0) {
            let _ = c.button(b, Some("btn:off"), "Disabled", ButtonTone::Subtle, true);
        }
        if let Some(b) = r1.take_left(76.0, 24.0, 6.0) {
            let _ = c.toggle_pill(b, "tog:on", "Monitor", true, Some(sem.success));
        }
        if let Some(b) = r1.take_left(76.0, 24.0, 6.0) {
            let _ = c.toggle_pill(b, "tog:off", "Bypass", false, None);
        }
        if let Some(b) = r1.take_left(86.0, 24.0, 6.0) {
            let _ = c.status_badge(b, "LIVE", sem.success, true);
        }
        if let Some(b) = r1.take_left(78.0, 24.0, 6.0) {
            let _ = c.status_badge(b, "WARN", sem.warning, false);
        }
        assert!(c.confirm_button(&mut r1, "del:armed", "Delete", "Confirm", true, 6.0));
        assert!(c.confirm_button(&mut r1, "del:idle", "Clear", "Sure", false, 6.0));

        // 4. ChoiceStrip (Tabs + Segmented wrapping) + 5. TextInput (empty + filled)
        let r2_y = top_inner[1] + 44.0;
        let tabs = [
            ChoiceItem {
                label: "Overview",
                hit_id: "tab:0",
                active: true,
                tone: None,
            },
            ChoiceItem {
                label: "Voice",
                hit_id: "tab:1",
                active: false,
                tone: None,
            },
            ChoiceItem {
                label: "Logs",
                hit_id: "tab:2",
                active: false,
                tone: Some(sem.warning),
            },
        ];
        let _ = c.choice_strip(
            [top_inner[0] + 10.0, r2_y, 300.0, 28.0],
            &tabs,
            ChoiceStyle::Tabs,
            false,
        );
        let segs = [
            ChoiceItem {
                label: "Fast",
                hit_id: "seg:0",
                active: true,
                tone: None,
            },
            ChoiceItem {
                label: "HQ",
                hit_id: "seg:1",
                active: false,
                tone: None,
            },
        ];
        let _ = c.choice_strip(
            [top_inner[0] + 320.0, r2_y, 170.0, 28.0],
            &segs,
            ChoiceStyle::Segmented,
            false,
        );
        let _ = c.text_input(
            [top_inner[0] + 504.0, r2_y, 260.0, 28.0],
            "in:empty",
            &input_empty,
            "Type query…",
            false,
        );
        let _ = c.text_input(
            [top_inner[0] + 776.0, r2_y, 280.0, 28.0],
            "in:filled",
            &input_filled,
            "Path",
            true,
        );

        // 9. DataTable + 10. SegmentedBar & meter_bar
        let left_inner = c.card([12.0, 186.0, 560.0, 280.0], Some("TABLE & METERS"), None);
        let cols = SolvedColumns::solve(left_inner[0] + 10.0, left_inner[2] - 20.0, &col_specs);
        let _ = c.table_header([left_inner[0], left_inner[1], left_inner[2], 24.0], &cols);
        for row_i in 0..3 {
            let rr = [
                left_inner[0],
                left_inner[1] + 24.0 + row_i as f32 * 26.0,
                left_inner[2],
                26.0,
            ];
            let rid = format!("row:{row_i}");
            let _ = c.table_row_frame(rr, Some(&rid), row_i == 0, row_i % 2 == 1, z::CARD + 0.02);
            for col in cols.iter() {
                let txt = match col.id {
                    "name" => "voice_preset.wav",
                    "rate" => "48kHz",
                    _ => "OK",
                };
                c.table_cell_text(col, rr, txt, theme.text_primary, c.small_px, z::CONTENT);
            }
        }
        let bar_segs = [
            BarSegment {
                frac: 0.42,
                color: sem.info,
                full_label: "Voice 13.4G",
                short_label: "13G",
            },
            BarSegment {
                frac: 0.22,
                color: sem.warning,
                full_label: "Cache",
                short_label: "C",
            },
        ];
        let _ = c.segmented_bar(
            [
                left_inner[0] + 10.0,
                left_inner[1] + 116.0,
                left_inner[2] - 20.0,
                24.0,
            ],
            &bar_segs,
            Some(ReserveMarker {
                frac_from_right: 0.25,
                color: sem.danger,
            }),
        );
        let _ = c.meter_bar(
            [
                left_inner[0] + 10.0,
                left_inner[1] + 150.0,
                left_inner[2] - 20.0,
                34.0,
            ],
            "VRAM",
            "18.2 / 32 GiB",
            "13.8 GiB free",
            0.57,
            sem.success,
        );

        // Audio Widgets #13..#16: Slider, Knob, Waveform, LevelMeter (vertical + horizontal).
        let audio_inner = c.card([584.0, 186.0, 564.0, 280.0], Some("AUDIO WORKSHOP"), None);
        let _ = c.slider(
            [audio_inner[0] + 10.0, audio_inner[1] + 10.0, 250.0, 46.0],
            "sld:gain",
            "Output Gain",
            0.68,
            "-3.2 dB",
            true,
        );
        let _ = c.slider(
            [audio_inner[0] + 272.0, audio_inner[1] + 10.0, 250.0, 46.0],
            "sld:mix",
            "Dry / Wet",
            0.35,
            "35%",
            false,
        );
        let _ = c.knob(
            [audio_inner[0] + 10.0, audio_inner[1] + 64.0, 118.0, 118.0],
            "knb:warmth",
            "Warmth",
            "cfg_weight",
            0.72,
            "0.72",
            true,
        );
        let _ = c.knob(
            [audio_inner[0] + 136.0, audio_inner[1] + 64.0, 118.0, 118.0],
            "knb:pitch",
            "Pitch",
            "f0_shift",
            0.50,
            "+0.0 st",
            false,
        );
        let _ = c.waveform(
            [audio_inner[0] + 266.0, audio_inner[1] + 64.0, 232.0, 90.0],
            "wav:take",
            &peaks,
            Some(0.42),
        );
        let _ = c.level_meter(
            [audio_inner[0] + 508.0, audio_inner[1] + 64.0, 14.0, 118.0],
            0.88,
            Some(0.94),
            true,
        );
        let _ = c.level_meter(
            [audio_inner[0] + 266.0, audio_inner[1] + 164.0, 232.0, 14.0],
            0.76,
            Some(0.84),
            false,
        );

        let main = c.finish();

        // 11. ModalShell + 12. SettingsModal (also exercises ModalShell directly).
        let settings_view = SettingsModalView::from_ctx("Workshop", &ctx, &extra_rows, &shortcuts);
        let overlay = build_settings_modal(&settings_view, &theme, ctx.viewport);

        let frame = SurfaceFrame {
            main: main.clone(),
            overlay: Some(overlay.clone()),
            clear_color: Some(clear),
            wake: WakeRequest::Idle,
        };
        validate_surface_frame(&frame).unwrap_or_else(|e| {
            panic!("preset {} failed validate_surface_frame: {e}", preset.name)
        });

        let cfg = AuditConfig::strict()
            .for_theme(&theme)
            .with_canvas_bg(clear)
            .with_contrast_audit();
        let mut main_w = Vec::new();
        audit_draw_list(&main, &cfg, &mut main_w);
        assert!(
            main_w.is_empty(),
            "preset {} main audit warnings: {main_w:#?}",
            preset.name
        );

        let mut ov_w = Vec::new();
        audit_draw_list(&overlay, &cfg, &mut ov_w);
        assert!(
            ov_w.is_empty(),
            "preset {} settings modal audit warnings: {ov_w:#?}",
            preset.name
        );

        // Also audit ModalShell standalone with footer controls.
        let mut mc = Canvas::from_ctx(&ctx);
        let mg = mc.modal_shell("confirm", "Confirm Export", (460.0, 240.0), sem.info);
        mc.text(
            [mg.body[0], mg.body[1] + 6.0],
            "Write 24-bit WAV output to disk?",
            theme.text_primary,
            mc.small_px,
            mg.body[2],
            z::MODAL_CONTENT,
        );
        let mut frow = RowCursor::new(mg.footer, 0.0);
        if let Some(ok_r) = frow.take_right(84.0, 28.0, 8.0) {
            let _ = mc.button(
                ok_r,
                Some("confirm:ok"),
                "Write",
                ButtonTone::Solid(sem.success),
                false,
            );
        }
        let modal_dl = mc.finish();
        let mut mod_w = Vec::new();
        audit_draw_list(&modal_dl, &cfg, &mut mod_w);
        assert!(
            mod_w.is_empty(),
            "preset {} ModalShell audit warnings: {mod_w:#?}",
            preset.name
        );
    }
}

#[test]
fn nested_with_clip_preserves_order_intersects_bounds_and_resumes_outer_clip() {
    let theme = ThemeTokens::dark();
    let mut c = Canvas::new((400.0, 300.0), &theme);

    let outer_rect = [20.0, 20.0, 200.0, 200.0];
    let inner_rect = [150.0, 100.0, 180.0, 150.0]; // spills right/bottom past outer -> clipped to [150, 100, 70, 120]
    let disjoint_rect = [250.0, 250.0, 50.0, 40.0]; // completely outside outer

    c.with_clip(outer_rect, 8, 8, |c| {
        assert_eq!(c.active_clip_rect(), Some(outer_rect));
        let _ = c.flat([30.0, 30.0, 20.0, 20.0], theme.accent, 2.0, z::CONTENT);
        c.hit("outer:before", [10.0, 30.0, 40.0, 20.0]); // clipped to x >= 20

        // Disjoint nested clip must be skipped without disturbing outer.
        let ran_disjoint = c.with_clip(disjoint_rect, 4, 4, |_| 1usize);
        assert!(ran_disjoint.is_none());
        assert_eq!(c.active_clip_rect(), Some(outer_rect));

        // Overlapping inner clip flushes outer, draws intersected inner, then resumes outer.
        c.with_clip(inner_rect, 8, 8, |c| {
            let expected_inner = [150.0, 100.0, 70.0, 120.0];
            assert_eq!(c.active_clip_rect(), Some(expected_inner));
            let _ = c.flat(
                [160.0, 110.0, 30.0, 30.0],
                theme.border_urgent,
                2.0,
                z::CONTENT,
            );
            // Hit box clipped strictly to inner intersection.
            c.hit("inner:hit", [140.0, 110.0, 100.0, 30.0]);
            // Sibling outside inner is culled cleanly.
            assert!(c
                .flat([30.0, 30.0, 10.0, 10.0], theme.accent, 0.0, z::CONTENT)
                .is_none());
        });

        // Outer clip MUST still be active for trailing siblings!
        assert_eq!(c.active_clip_rect(), Some(outer_rect));
        let _ = c.flat(
            [40.0, 160.0, 25.0, 25.0],
            theme.text_primary,
            2.0,
            z::CONTENT,
        );
        // Primitive outside outer must still be culled (cannot escape!).
        assert!(c
            .flat([260.0, 40.0, 20.0, 20.0], theme.accent, 0.0, z::CONTENT)
            .is_none());
    });

    assert_eq!(c.active_clip_rect(), None);
    let dl = c.finish();

    assert_eq!(dl.clips.len(), 3, "expected outer1, inner, outer2 chunks");
    assert_eq!(dl.clips[0].rect, outer_rect);
    assert_eq!(dl.clips[0].rects.len(), 1);
    assert_eq!(dl.clips[1].rect, [150.0, 100.0, 70.0, 120.0]);
    assert_eq!(dl.clips[1].rects.len(), 1);
    assert_eq!(dl.clips[2].rect, outer_rect);
    assert_eq!(dl.clips[2].rects.len(), 1);
    assert_eq!(dl.clips[2].rects[0].rect, [40.0, 160.0, 25.0, 25.0]);

    // Hit boxes strictly clipped to their respective active clips.
    let hb_outer = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "outer:before")
        .unwrap();
    assert_eq!(hb_outer.rect, [20.0, 30.0, 30.0, 20.0]);
    let hb_inner = dl.hit_boxes.iter().find(|h| h.id == "inner:hit").unwrap();
    assert_eq!(hb_inner.rect, [150.0, 110.0, 70.0, 30.0]);

    let mut warnings = Vec::new();
    audit_draw_list(&dl, &AuditConfig::strict().for_theme(&theme), &mut warnings);
    assert!(warnings.is_empty(), "nested clip warnings: {warnings:#?}");
}

#[test]
fn capability_gated_canvas_degrades_text_fx_custom_pass_and_scroll_meta() {
    let theme = ThemeTokens::dark();
    let fx = UiTextFx {
        dilate_px: Some(0.4),
        softness: Some(1.2),
        gamma: Some(1.1),
        offset_px: Some([0.5, -0.5]),
    };
    let fb_rect = UiRect {
        rect: [10.0, 60.0, 100.0, 40.0],
        fill: theme.accent.0,
        border: [0.0; 4],
        border_width: 0.0,
        radius: 4.0,
        corners: 0,
        z: z::CONTENT,
    };
    let pass = UiCustomPass {
        shader_id: ShaderId(1),
        rect: [10.0, 60.0, 100.0, 40.0],
        z: z::CONTENT,
        order: CustomPassOrder::BeforeText,
        params: [[1.0, 0.0, 0.0, 1.0]; 4],
        fallback_rects: vec![fb_rect],
    };
    let scroll = ScrollState::new();

    // 1. Default capabilities (fx=false, custom_shader=false, local_scroll_physics=false).
    let mut c_plain = Canvas::new((300.0, 240.0), &theme);
    c_plain.text_styled(
        [10.0, 10.0],
        "Hello",
        theme.text_primary,
        Some(TextStyle::monospace(14.0)),
        120.0,
        true,
        Some(fx),
        z::CONTENT,
    );
    c_plain.custom_pass(pass.clone());
    let _ = c_plain.scroll_box_with_id(
        Some(7),
        [10.0, 120.0, 200.0, 100.0],
        300.0,
        &scroll,
        |c, sv| {
            let _ = c.flat(
                [sv.content_rect[0], sv.y_origin, 50.0, 20.0],
                theme.bg_raised,
                2.0,
                z::CONTENT,
            );
        },
    );
    let dl_plain = c_plain.finish();
    assert_eq!(
        dl_plain.texts[0].fx, None,
        "fx must be stripped when unsupported"
    );
    assert!(dl_plain.texts[0].ellipsize);
    assert!(dl_plain.custom_passes.is_empty());
    assert_eq!(
        dl_plain.rects.len(),
        2,
        "fallback rect + scrollbar thumb expected"
    );
    assert_eq!(dl_plain.clips[0].scroll_meta, None);

    // 2. Full desktop capabilities granted.
    let granted = GrantedCapabilities::local_desktop(&CapabilityRequest {
        custom_shaders: 2,
        text_fx: true,
        local_scroll_physics: true,
        services: 0,
    });
    let mut c_full = Canvas::new((300.0, 240.0), &theme).with_caps(granted);
    c_full.text_styled(
        [10.0, 10.0],
        "Hello",
        theme.text_primary,
        Some(TextStyle::monospace(14.0)),
        120.0,
        true,
        Some(fx),
        z::CONTENT,
    );
    c_full.custom_pass(pass);
    let _ = c_full.scroll_box_with_id(
        Some(7),
        [10.0, 120.0, 200.0, 100.0],
        300.0,
        &scroll,
        |c, sv| {
            let _ = c.flat(
                [sv.content_rect[0], sv.y_origin, 50.0, 20.0],
                theme.bg_raised,
                2.0,
                z::CONTENT,
            );
        },
    );
    let dl_full = c_full.finish();
    assert_eq!(dl_full.texts[0].fx, Some(fx));
    assert_eq!(dl_full.custom_passes.len(), 1);
    assert_eq!(
        dl_full.clips[0].scroll_meta,
        Some(ScrollViewportMeta {
            scroll_id: 7,
            committed_offset: [0.0, 0.0],
            content_size: [200.0 - SCROLLBAR_GUTTER_PX, 300.0],
            prebuffer_px: [0.0, 0.0],
            axes: 2,
        })
    );
}

#[test]
fn first_frame_bottom_anchored_scroll_box_has_zero_flash_and_scroll_input_sign_matches_both_anchors(
) {
    let theme = ThemeTokens::dark();
    // Brand-new bottom-anchored ScrollState BEFORE sync/set_bounds has ever been called!
    let bottom_scroll = ScrollState::new_anchored(ScrollAnchor::Bottom);
    assert_eq!(bottom_scroll.content_height(), 0.0);

    let mut c = Canvas::new((400.0, 240.0), &theme);
    let _ = c.flat([0.0, 0.0, 400.0, 240.0], theme.bg_panel, 0.0, z::BG);
    let viewport = [10.0, 10.0, 380.0, 100.0];
    let content_h = 500.0;
    let mut observed_view_top = -1.0;
    let mut drawn_lines = Vec::new();
    let metrics = c.scroll_box(viewport, content_h, &bottom_scroll, |c, sv| {
        observed_view_top = sv.view_top;
        assert!(sv.overflows);
        assert!((sv.content_rect[2] - (380.0 - SCROLLBAR_GUTTER_PX)).abs() < 1e-4);
        for i in 0..25 {
            let y = sv.y_origin + i as f32 * 20.0;
            if sv.is_visible(y, 20.0) {
                drawn_lines.push(i);
                c.text(
                    [sv.content_rect[0] + 4.0, y],
                    &format!("line {i}"),
                    theme.text_primary,
                    c.small_px,
                    sv.content_rect[2] - 8.0,
                    z::CONTENT,
                );
            }
        }
    });
    assert!(
        (observed_view_top - 400.0).abs() < 1e-4,
        "expected live bottom view_top=400, got {observed_view_top}"
    );
    assert!(
        drawn_lines.contains(&24),
        "newest bottom line #24 must render on Frame 1"
    );
    assert!(
        !drawn_lines.contains(&0),
        "oldest top line #0 must be culled on Frame 1"
    );

    let dl = c.finish();
    let mut warnings = Vec::new();
    audit_draw_list(
        &dl,
        &AuditConfig::strict()
            .for_theme(&theme)
            .with_contrast_audit(),
        &mut warnings,
    );
    assert!(warnings.is_empty(), "scroll_box warnings: {warnings:#?}");

    // resolve_content_height re-measures narrowed width iff overflowing.
    let measured = resolve_content_height([0.0, 0.0, 200.0, 100.0], |w| {
        if w < 195.0 {
            240.0
        } else {
            200.0
        }
    });
    assert!((measured - 240.0).abs() < 1e-4);
    let non_overflow = resolve_content_height([0.0, 0.0, 200.0, 100.0], |_| 80.0);
    assert!((non_overflow - 80.0).abs() < 1e-4);

    // ScrollInput::apply_to sign convention: +dy / +lines ALWAYS moves view_top_px downward!
    let mut top = ScrollState::new_anchored(ScrollAnchor::Top);
    metrics.sync(&mut top);
    assert_eq!(top.view_top_px(), 0.0);
    assert!(ScrollInput::Pixel(50.0).apply_to(&mut top));
    assert!((top.view_top_px() - 50.0).abs() < 1e-3);
    assert!(ScrollInput::Pixel(-20.0).apply_to(&mut top));
    assert!((top.view_top_px() - 30.0).abs() < 1e-3);

    let mut bot = ScrollState::new_anchored(ScrollAnchor::Bottom);
    metrics.sync(&mut bot);
    assert!((bot.view_top_px() - 400.0).abs() < 1e-3);
    // Scroll UP (-80 px) moves view_top_px upward (400 -> 320).
    assert!(ScrollInput::Pixel(-80.0).apply_to(&mut bot));
    assert!((bot.view_top_px() - 320.0).abs() < 1e-3);
    // Scroll DOWN (+50 px) moves view_top_px downward (320 -> 370).
    assert!(ScrollInput::Pixel(50.0).apply_to(&mut bot));
    assert!((bot.view_top_px() - 370.0).abs() < 1e-3);
    // Line scroll UP then DOWN with deterministic ms clock.
    assert!(ScrollInput::Line {
        lines: -2.0,
        now_ms: 100
    }
    .apply_to(&mut bot));
    let after_up = bot.target_px();
    assert!(after_up > 30.0);
    assert!(ScrollInput::Line {
        lines: 10.0,
        now_ms: 250
    }
    .apply_to(&mut bot));
    bot.snap();
    assert!(
        bot.is_at_bottom(),
        "scrolling down must return bottom-anchored list to bottom"
    );
}

#[test]
fn row_cursor_and_wrap_row_prevent_overlap_and_match_measurement() {
    let mut row = RowCursor::new([10.0, 20.0, 200.0, 32.0], 8.0);
    let r = row.take_right(60.0, 24.0, 6.0).unwrap();
    let l = row.take_left(50.0, 24.0, 6.0).unwrap();
    let mid = row.take_remaining(24.0).unwrap();
    // Disjoint horizontally with gaps preserved.
    assert!(l[0] + l[2] < mid[0]);
    assert!(mid[0] + mid[2] < r[0]);
    assert!(row.take_left(10.0, 20.0, 4.0).is_none());
    assert!(row.take_right(10.0, 20.0, 4.0).is_none());

    // WrapRow::measure_height matches WrapRow::next identically.
    let widths = [60.0, 70.0, 50.0, 80.0, 40.0, 90.0];
    let (rows, total_h) = WrapRow::measure_height(150.0, 24.0, 6.0, 8.0, None, widths);
    let mut flow = WrapRow::new([0.0, 0.0, 150.0, total_h], 24.0, 6.0, 8.0);
    let placed: Vec<[f32; 4]> = widths.into_iter().filter_map(|w| flow.next(w)).collect();
    assert_eq!(placed.len(), widths.len());
    assert_eq!(flow.used_rows(), rows);
    assert!((flow.used_height() - total_h).abs() < 1e-4);
    for r in &placed {
        assert!(r[0] + r[2] <= 150.01);
        assert!(r[1] + r[3] <= total_h + 0.01);
    }

    // max_rows cap stops placement cleanly.
    let (capped_rows, capped_h) = WrapRow::measure_height(150.0, 24.0, 6.0, 8.0, Some(2), widths);
    assert_eq!(capped_rows, 2);
    assert!((capped_h - 56.0).abs() < 1e-4);
}

#[test]
fn focus_manager_altgr_ime_and_numeric_input_behave_cleanly() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Field {
        Query,
        Gain,
    }

    let mut fm = FocusManager::<Field>::new();
    assert!(!fm.is_focused());
    assert_eq!(
        fm.route_click(Some("in:q"), |h| (h == "in:q").then_some(Field::Query)),
        FocusTransition::Focused(Field::Query)
    );
    assert!(fm.is(&Field::Query));
    assert_eq!(
        fm.route_click(Some("in:g"), |h| (h == "in:g").then_some(Field::Gain)),
        FocusTransition::Switched {
            prev: Field::Query,
            next: Field::Gain
        }
    );
    assert_eq!(
        fm.route_click(None, |_| Some(Field::Query)),
        FocusTransition::Blurred(Field::Gain)
    );
    assert!(!fm.is_focused());

    // AltGr / Option composed character (`alt: true, ctrl: false`) + Ctrl+W + Alt+Backspace + IME.
    let mut text = TextInputState::new();
    let altgr = KeyInput {
        logical_key: LogicalKey::Character("@".to_owned()),
        text: Some("@".to_owned()),
        mods: KeyMods {
            alt: true,
            ..KeyMods::default()
        },
    };
    assert!(apply_text_edit(
        &mut text,
        translate_text_edit_key(&altgr).unwrap()
    ));
    assert!(apply_ime_commit(&mut text, "日本語 test"));
    assert_eq!(text.as_str(), "@日本語 test");

    let ctrl_w = KeyInput {
        logical_key: LogicalKey::Character("w".to_owned()),
        text: Some("w".to_owned()),
        mods: KeyMods {
            ctrl: true,
            ..KeyMods::default()
        },
    };
    assert!(apply_text_edit(
        &mut text,
        translate_text_edit_key(&ctrl_w).unwrap()
    ));
    assert_eq!(text.as_str(), "@日本語 ");

    let alt_bs = KeyInput {
        logical_key: LogicalKey::Named(NamedKey::Backspace),
        text: None,
        mods: KeyMods {
            alt: true,
            ..KeyMods::default()
        },
    };
    assert!(apply_text_edit(
        &mut text,
        translate_text_edit_key(&alt_bs).unwrap()
    ));
    assert_eq!(text.as_str(), "");

    // Escape/Enter/Tab are left to caller.
    for named in [NamedKey::Escape, NamedKey::Enter, NamedKey::Tab] {
        let k = KeyInput {
            logical_key: LogicalKey::Named(named),
            text: None,
            mods: KeyMods::default(),
        };
        assert!(translate_text_edit_key(&k).is_none());
    }

    // Numeric entry accepts digits, '.', '-', '+' and rejects letters/symbols.
    let mut num = TextInputState::new();
    assert!(apply_numeric_text_edit(
        &mut num,
        TextEditAction::Insert("-12.5dB+0".to_owned())
    ));
    assert_eq!(num.as_str(), "-12.5+0");
    assert!(!apply_numeric_text_edit(
        &mut num,
        TextEditAction::Insert("abc!@#".to_owned())
    ));
    assert!(apply_numeric_text_edit(&mut num, TextEditAction::Backspace));
    assert_eq!(num.as_str(), "-12.5+");
}

#[test]
fn confirm_state_table_solver_audio_math_and_path_tail_work_accurately() {
    // ConfirmState transitions.
    let mut cs = ConfirmState::<u32>::new();
    assert_eq!(cs.handle_hit("stop:ok", "stop", 7), ConfirmOutcome::None);
    assert_eq!(cs.handle_hit("stop:req", "stop", 7), ConfirmOutcome::Armed);
    assert!(cs.is_pending(&7));
    assert_eq!(cs.handle_hit("stop:ok", "stop", 99), ConfirmOutcome::None);
    assert!(!cs.is_pending(&7));
    assert_eq!(cs.handle_hit("stop:req", "stop", 7), ConfirmOutcome::Armed);
    assert_eq!(
        cs.handle_hit("stop:cancel", "stop", 7),
        ConfirmOutcome::Cancelled
    );
    assert_eq!(cs.handle_hit("stop:req", "stop", 7), ConfirmOutcome::Armed);
    assert_eq!(
        cs.handle_hit("stop:ok", "stop", 7),
        ConfirmOutcome::Confirmed(7)
    );

    // DataTable priority dropping.
    let specs = [
        ColumnSpec {
            id: "name",
            label: "Name",
            width: ColWidth::Flex {
                weight: 1.0,
                min: 100.0,
            },
            align: ColAlign::Left,
            priority: 0,
            min_width: 100.0,
        },
        ColumnSpec {
            id: "size",
            label: "Size",
            width: ColWidth::Fixed(80.0),
            align: ColAlign::Right,
            priority: 1,
            min_width: 80.0,
        },
        ColumnSpec {
            id: "mode",
            label: "Mode",
            width: ColWidth::Fixed(80.0),
            align: ColAlign::Left,
            priority: 2,
            min_width: 80.0,
        },
    ];
    let wide = SolvedColumns::solve(0.0, 320.0, &specs);
    assert_eq!(wide.columns.len(), 3);
    let mid = SolvedColumns::solve(0.0, 210.0, &specs);
    assert_eq!(mid.columns.len(), 2);
    assert!(mid.get("mode").is_none());
    assert!(mid.get("name").is_some() && mid.get("size").is_some());
    let narrow = SolvedColumns::solve(0.0, 120.0, &specs);
    assert_eq!(narrow.columns.len(), 1);
    assert_eq!(narrow.columns[0].id, "name");

    // Audio math helpers.
    let srect = [100.0, 20.0, 216.0, 40.0]; // track spans 108..308 (200 px)
    assert!((slider_norm_from_x(srect, 108.0) - 0.0).abs() < 1e-5);
    assert!((slider_norm_from_x(srect, 208.0) - 0.5).abs() < 1e-5);
    assert!((slider_norm_from_x(srect, 308.0) - 1.0).abs() < 1e-5);
    assert!((slider_norm_from_x(srect, 999.0) - 1.0).abs() < 1e-5);
    assert_eq!(slider_norm_from_x(srect, f32::NAN), 0.0);

    let coarse = knob_step_from_drag(0.5, -32.0, false);
    let fine = knob_step_from_drag(0.5, -32.0, true);
    assert!((coarse - 0.7).abs() < 1e-5);
    assert!((fine - 0.54).abs() < 1e-5);
    assert!(((coarse - 0.5) * 0.2 - (fine - 0.5)).abs() < 1e-5);
    assert_eq!(knob_step_from_drag(0.1, 500.0, false), 0.0);
    assert_eq!(knob_step_from_drag(0.9, -500.0, false), 1.0);

    let wrect = [50.0, 10.0, 212.0, 80.0]; // inner spans 56..256 (200 px)
    assert!((waveform_pos_from_x(wrect, 156.0) - 0.5).abs() < 1e-5);

    // fit_path_tail preserves trailing segments within max_w.
    let theme = ThemeTokens::dark();
    let long_path = "/var/lib/projects/audio-workshop/samples/voice_take_04.wav";
    let max_w = theme.cols_width(28, 12.0);
    let fitted = fit_path_tail(long_path, max_w, 12.0, &theme);
    assert!(fitted.starts_with('…'));
    assert!(fitted.ends_with("voice_take_04.wav"));
    assert!(theme.text_width(&fitted, 12.0) <= max_w + 0.05);
}

struct MockPoller {
    paused: AtomicBool,
    nudges: AtomicUsize,
}

impl MockPoller {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            paused: AtomicBool::new(false),
            nudges: AtomicUsize::new(0),
        })
    }
}

impl PollerControl for MockPoller {
    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    fn nudge(&self) {
        self.nudges.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct DemoLayout {
    scroll: ScrollMetrics,
}

struct DemoKitApp {
    poller: Arc<MockPoller>,
    gain: f32,
    drag_log: Vec<(DragPhase, String, (f32, f32))>,
    double_clicks: usize,
    scroll_hits: Vec<(Option<String>, bool)>,
    ticks: usize,
    metering_ticks_left: usize,
    worker_msgs: Vec<String>,
    settings_open: bool,
    extra_clicks: Vec<String>,
    scroll: ScrollState,
    filter: TextInputState,
    focus: FocusManager<()>,
    shutdown_called: bool,
}

impl DemoKitApp {
    fn new(poller: Arc<MockPoller>) -> Self {
        Self {
            poller,
            gain: 0.5,
            drag_log: Vec::new(),
            double_clicks: 0,
            scroll_hits: Vec::new(),
            ticks: 0,
            metering_ticks_left: 0,
            worker_msgs: Vec::new(),
            settings_open: false,
            extra_clicks: Vec::new(),
            scroll: ScrollState::new_anchored(ScrollAnchor::Bottom),
            filter: TextInputState::new(),
            focus: FocusManager::new(),
            shutdown_called: false,
        }
    }
}

impl GlyphApp for DemoKitApp {
    type Event = String;
    type Layout = DemoLayout;

    fn title(&self) -> &str {
        "Demo Kit App"
    }

    fn app_id(&self) -> &str {
        "org.glyph.demo-kit"
    }

    fn default_theme_preference(&self) -> ThemePreference {
        ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
        }
    }

    fn supports_unfocused_pause(&self) -> bool {
        true
    }

    fn is_text_input_focused(&self) -> bool {
        !self.settings_open && self.focus.is_focused()
    }

    fn is_animating(&self) -> bool {
        self.scroll.is_animating()
    }

    fn step_animations(&mut self, dt_secs: f32) -> bool {
        self.scroll.step(dt_secs)
    }

    fn sync_layout(&mut self, layout: &Self::Layout) {
        layout.scroll.sync(&mut self.scroll);
    }

    fn on_start(&mut self, host: &mut HostCtx<Self::Event>) {
        let weak = Arc::downgrade(&self.poller);
        host.register_poller(weak);
    }

    fn on_worker_event(&mut self, event: Self::Event, _host: &mut HostCtx<Self::Event>) -> bool {
        self.worker_msgs.push(event);
        true
    }

    fn on_click(
        &mut self,
        hit_id: &str,
        _multi_mod: bool,
        is_double: bool,
        host: &mut HostCtx<Self::Event>,
    ) -> bool {
        if let Some(act) = parse_settings_hit(hit_id) {
            if let Some(extra) = host.handle_settings_action(act, &mut self.settings_open) {
                self.extra_clicks.push(extra);
            }
            return true;
        }
        self.focus
            .route_click(Some(hit_id), |h| (h == "in:filter").then_some(()));
        if hit_id == "knob:gain" && is_double {
            self.double_clicks += 1;
            self.gain = 0.5;
            return true;
        }
        if hit_id == "btn:meter" {
            self.metering_ticks_left = 2;
            host.request_wake(WakeRequest::AfterMs { ms: 100 });
            return true;
        }
        if hit_id == "btn:settings" {
            self.settings_open = true;
            return true;
        }
        true
    }

    fn on_drag(&mut self, drag: &DragEvent, _host: &mut HostCtx<Self::Event>) -> bool {
        self.drag_log
            .push((drag.phase, drag.hit_id.clone(), drag.pos));
        if drag.hit_id == "knob:gain" && matches!(drag.phase, DragPhase::Start | DragPhase::Move) {
            self.gain = knob_step_from_drag(self.gain, drag.delta.1, drag.mods.shift);
            return true;
        }
        matches!(drag.phase, DragPhase::End)
    }

    fn on_background_click(&mut self, _host: &mut HostCtx<Self::Event>) -> bool {
        self.focus.blur().is_some()
    }

    fn on_key(&mut self, key: &KeyInput, _host: &mut HostCtx<Self::Event>) -> KeyOutcome {
        if self.is_text_input_focused() {
            if key.logical_key == LogicalKey::Named(NamedKey::Escape) {
                self.focus.blur();
                return KeyOutcome::Handled;
            }
            if let Some(act) = translate_text_edit_key(key) {
                let _ = apply_text_edit(&mut self.filter, act);
                return KeyOutcome::Handled;
            }
        }
        match &key.logical_key {
            LogicalKey::Character(c) if c == "," => {
                self.settings_open = !self.settings_open;
                KeyOutcome::Handled
            }
            LogicalKey::Character(c) if c == "q" && key.mods.primary() => KeyOutcome::Quit,
            _ => KeyOutcome::Ignored,
        }
    }

    fn on_ime_commit(&mut self, text: String, _host: &mut HostCtx<Self::Event>) -> bool {
        apply_ime_commit(&mut self.filter, &text)
    }

    fn on_scroll(
        &mut self,
        pos: (f32, f32),
        hit_id: Option<&str>,
        mods: KeyMods,
        layout: Option<&Self::Layout>,
        delta: ScrollInput,
        _host: &mut HostCtx<Self::Event>,
    ) -> bool {
        self.scroll_hits
            .push((hit_id.map(str::to_owned), mods.shift));
        if hit_id == Some("knob:gain") {
            let step = if mods.shift { 0.01 } else { 0.05 };
            self.gain = (self.gain - delta.notch_delta() * step).clamp(0.0, 1.0);
            return true;
        }
        if layout.is_some_and(|l| l.scroll.contains(pos.0, pos.1)) {
            return delta.apply_to(&mut self.scroll);
        }
        false
    }

    fn on_tick(&mut self, _dt_secs: f32, host: &mut HostCtx<Self::Event>) -> bool {
        self.ticks += 1;
        if self.metering_ticks_left > 0 {
            self.metering_ticks_left -= 1;
            if self.metering_ticks_left > 0 {
                host.request_wake(WakeRequest::AfterMs { ms: 100 });
            }
            return true;
        }
        false
    }

    fn on_shutdown(&mut self) {
        self.shutdown_called = true;
    }

    fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<Self::Layout> {
        let mut c = Canvas::from_ctx(ctx);
        let (w, h) = ctx.viewport;
        let _ = c.flat([0.0, 0.0, w, h], Color(ctx.clear_color), 0.0, z::BG);

        let _ = c.knob(
            [16.0, 16.0, 120.0, 120.0],
            "knob:gain",
            "Gain",
            "output_db",
            self.gain,
            &format!("{:.0}%", self.gain * 100.0),
            false,
        );
        let _ = c.button(
            [152.0, 16.0, 100.0, 28.0],
            Some("btn:meter"),
            "Meter",
            ButtonTone::Solid(ctx.theme.accent),
            false,
        );
        let _ = c.button(
            [264.0, 16.0, 100.0, 28.0],
            Some("btn:settings"),
            "Settings",
            ButtonTone::Subtle,
            false,
        );
        let _ = c.text_input(
            [152.0, 56.0, 212.0, 28.0],
            "in:filter",
            &self.filter,
            "Filter…",
            self.focus.is(&()),
        );

        let inner = c.card(
            [16.0, 152.0, w - 32.0, (h - 168.0).max(80.0)],
            Some("LOG"),
            None,
        );
        let scroll_metrics = c.scroll_box(inner, 400.0, &self.scroll, |c, sv| {
            for i in 0..20 {
                let y = sv.y_origin + i as f32 * 20.0;
                if sv.is_visible(y, 20.0) {
                    c.text(
                        [sv.content_rect[0] + 8.0, y],
                        &format!("entry #{i:02}"),
                        ctx.theme.text_primary,
                        c.small_px,
                        sv.content_rect[2] - 16.0,
                        z::CONTENT,
                    );
                }
            }
        });

        let modal = self.settings_open.then(|| {
            let extra = [SettingsExtraRow {
                label: "Engine".to_owned(),
                value: String::new(),
                choices: vec![],
                action_label: Some("Ping".to_owned()),
                action_hit_id: Some("ping".to_owned()),
            }];
            let view = SettingsModalView::from_ctx(self.title(), ctx, &extra, &[]);
            build_settings_modal(&view, ctx.theme, ctx.viewport)
        });

        BuiltFrame {
            main: c.finish(),
            modal,
            layout: DemoLayout {
                scroll: scroll_metrics,
            },
        }
    }
}

#[test]
fn kit_surface_drag_capture_double_click_focus_cancel_after_ms_and_harness_invariants() {
    let poller = MockPoller::new();
    let surface = KitSurface::with_fixture(DemoKitApp::new(Arc::clone(&poller)), true);
    let mut h = SurfaceTestHarness::new(surface, (800.0, 600.0)).with_contrast_audit();
    h.assert_clean();
    h.assert_idle();

    // 1. Press on knob + tiny jitter (< 2.0 px) must NOT start drag.
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 60.0,
        y: 60.0,
        hit_id: Some("knob:gain".to_owned()),
        click_count: 1,
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 60.0,
        y: 60.0 - (DRAG_THRESHOLD_PX - 0.5),
        hit_id: Some("knob:gain".to_owned()),
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    assert!(h.surface.app().drag_log.is_empty());

    // 2. Move >= 2.0 px starts drag; moving FAR outside hit box (`hit_id: None`) still delivers Move!
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 60.0,
        y: 28.0, // -32 px -> +0.2 gain
        hit_id: Some("knob:gain".to_owned()),
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 500.0, // completely outside knob hit box!
        y: 12.0,  // -16 px with Shift -> +0.02 fine gain
        hit_id: None,
        frame_seq: 1,
        mods: KeyMods {
            shift: true,
            ..KeyMods::default()
        },
    });
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: false,
        x: 500.0,
        y: 12.0,
        hit_id: None,
        click_count: 0,
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    let phases: Vec<DragPhase> = h.surface.app().drag_log.iter().map(|d| d.0).collect();
    assert_eq!(
        phases,
        vec![DragPhase::Start, DragPhase::Move, DragPhase::End]
    );
    assert!((h.surface.app().gain - 0.72).abs() < 1e-4);

    // 3. Double-click on knob resets value and MUST NOT initiate drag on subsequent move.
    h.surface.app_mut().drag_log.clear();
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 60.0,
        y: 60.0,
        hit_id: Some("knob:gain".to_owned()),
        click_count: 2,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    assert_eq!(h.surface.app().double_clicks, 1);
    assert!((h.surface.app().gain - 0.5).abs() < 1e-5);
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 60.0,
        y: 10.0,
        hit_id: None,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: false,
        x: 60.0,
        y: 10.0,
        hit_id: None,
        click_count: 0,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    assert!(
        h.surface.app().drag_log.is_empty(),
        "double-click must not arm drag capture"
    );

    // 4. Focus(false) mid-drag emits DragPhase::End, pauses poller, and drops to 0 Hz idle.
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 60.0,
        y: 60.0,
        hit_id: Some("knob:gain".to_owned()),
        click_count: 1,
        frame_seq: 3,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 60.0,
        y: 44.0,
        hit_id: Some("knob:gain".to_owned()),
        frame_seq: 3,
        mods: KeyMods::default(),
    });
    let _ = h.set_focused(false);
    assert_eq!(
        h.surface.app().drag_log.last().map(|d| d.0),
        Some(DragPhase::End),
        "Focus(false) must cancel active drag with End"
    );
    assert!(poller.paused.load(Ordering::SeqCst));
    h.assert_idle();
    let _ = h.set_focused(true);
    assert!(!poller.paused.load(Ordering::SeqCst));

    // 5. Scroll over knob receives hit_id + Shift modifier for fine adjustment.
    let gain_before_scroll = h.surface.app().gain;
    let _ = h.deliver(SurfaceEvent::Scroll {
        x: 60.0,
        y: 60.0,
        dx: 0.0,
        dy: -1.0,
        unit: SurfaceScrollUnit::Lines,
        timestamp_ms: 500,
        mods: KeyMods {
            shift: true,
            ..KeyMods::default()
        },
    });
    assert_eq!(
        h.surface.app().scroll_hits.last(),
        Some(&(Some("knob:gain".to_owned()), true))
    );
    assert!((h.surface.app().gain - (gain_before_scroll + 0.01)).abs() < 1e-4);

    // 6. WakeRequest::AfterMs metering tick fires on_tick, re-arms once, then drops to Idle!
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 180.0,
        y: 28.0,
        hit_id: Some("btn:meter".to_owned()),
        click_count: 1,
        frame_seq: 4,
        mods: KeyMods::default(),
    });
    assert_eq!(h.last_wake(), WakeRequest::AfterMs { ms: 100 });
    let _ = h.deliver(SurfaceEvent::Tick { dt_secs: 0.1 });
    assert_eq!(h.surface.app().ticks, 1);
    assert_eq!(h.last_wake(), WakeRequest::AfterMs { ms: 100 });
    let _ = h.deliver(SurfaceEvent::Tick { dt_secs: 0.1 });
    assert_eq!(h.surface.app().ticks, 2);
    h.assert_idle();

    // 7. Worker EventSink wakes host and delivers typed worker events on Wake.
    let wakes_before = h.wake_count();
    assert!(h.surface.inject_event("worker:ready".to_owned()));
    assert_eq!(h.wake_count(), wakes_before + 1);
    let _ = h.pump_wake();
    assert_eq!(h.surface.app().worker_msgs, vec!["worker:ready".to_owned()]);

    // 8. SettingsModal via UiTape + SettingsAction handling (theme action + extra hit + close).
    let mut tape = UiTape::new();
    tape.key(",", 0);
    h.replay(&tape);
    assert!(h.surface.app().settings_open);

    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 300.0,
        y: 200.0,
        hit_id: Some("settings:theme:tokyo_night".to_owned()),
        click_count: 1,
        frame_seq: 5,
        mods: KeyMods::default(),
    });
    assert!(
        h.all_actions.iter().any(|a| matches!(
            a,
            SurfaceAction::SetThemePreference {
                pref: ThemePreference::Preset { name, .. }
            } if name == "tokyo_night"
        )),
        "expected SetThemePreference action; got {:?}",
        h.all_actions
    );
    assert_eq!(h.env.theme.preset_name, "tokyo_night");

    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 300.0,
        y: 300.0,
        hit_id: Some("settings:extra:ping".to_owned()),
        click_count: 1,
        frame_seq: 6,
        mods: KeyMods::default(),
    });
    assert_eq!(h.surface.app().extra_clicks, vec!["ping".to_owned()]);

    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 10.0,
        y: 10.0,
        hit_id: Some("settings:close".to_owned()),
        click_count: 1,
        frame_seq: 7,
        mods: KeyMods::default(),
    });
    assert!(!h.surface.app().settings_open);

    // 9. Strict audit + contrast audit + render idempotence + 0 Hz on unfocus + clean detach!
    h.assert_clean();
    h.assert_zero_hz_on_unfocus();
    h.detach();
    assert!(h.surface.app().shutdown_called);
    assert!(!h.surface.inject_event("after_detach".to_owned()));
}

#[test]
fn settings_hit_parser_covers_all_variants() {
    assert_eq!(
        parse_settings_hit("settings:close"),
        Some(SettingsAction::Close)
    );
    assert_eq!(
        parse_settings_hit("settings:scrim"),
        Some(SettingsAction::Close)
    );
    assert_eq!(
        parse_settings_hit("settings:mode:desktop"),
        Some(SettingsAction::FollowDesktop)
    );
    assert_eq!(
        parse_settings_hit("settings:mode:desktop_patch"),
        Some(SettingsAction::FollowDesktopWithAppStyle)
    );
    assert_eq!(
        parse_settings_hit("settings:theme:nord"),
        Some(SettingsAction::SelectPreset("nord".to_owned()))
    );
    assert_eq!(
        parse_settings_hit("settings:toggle_pause"),
        Some(SettingsAction::TogglePauseUnfocused)
    );
    assert_eq!(
        parse_settings_hit("settings:extra:poll:2000"),
        Some(SettingsAction::ExtraHit("poll:2000".to_owned()))
    );
    assert_eq!(parse_settings_hit("settings:theme:"), None);
    assert_eq!(parse_settings_hit("unrelated"), None);
}

#[test]
fn contrast_auditor_catches_counterfactual_low_contrast_regression() {
    let theme = ThemeTokens::dark();
    let mut c = Canvas::new((200.0, 80.0), &theme);
    let _ = c.flat([0.0, 0.0, 200.0, 80.0], theme.bg_panel, 0.0, z::BG);
    // Intentionally draw unreadable dark-on-dark text.
    c.text(
        [10.0, 20.0],
        "Hidden",
        theme.bg_panel,
        13.0,
        100.0,
        z::CONTENT,
    );
    let dl = c.finish();
    let mut warnings = Vec::new();
    audit_draw_list(
        &dl,
        &AuditConfig::strict()
            .for_theme(&theme)
            .with_canvas_bg(theme.bg_panel.0)
            .with_contrast_audit(),
        &mut warnings,
    );
    assert!(
        warnings.iter().any(|w| w.kind == AuditKind::LowContrast),
        "expected LowContrast warning, got {warnings:?}"
    );
}

#[test]
fn settings_modal_narrow_and_all_theme_modes_audit_clean() {
    let modes = [
        ThemePreference::FollowDesktop,
        ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(Color::rgb_hex(0x34d399, 1.0)),
        },
        ThemePreference::Preset {
            name: "nord".to_owned(),
            patch: None,
        },
    ];
    for preset in [THEME_PRESETS[0], THEME_PRESETS[4], THEME_PRESETS[8]] {
        let theme = (preset.build_tokens)();
        for pref in &modes {
            for pause in [None, Some(false), Some(true)] {
                let ctx = FrameCtx {
                    viewport: (720.0, 500.0),
                    theme: &theme,
                    clear_color: preset.clear_color,
                    active_theme_name: preset.name,
                    desktop_theme_name: preset.name,
                    theme_pref: pref,
                    has_app_patch: true,
                    hovered: Some("settings:mode:desktop"),
                    focused: true,
                    caps: GrantedCapabilities::default(),
                    pause_when_unfocused: pause,
                };
                let view = SettingsModalView::from_ctx("Narrow App", &ctx, &[], &[]);
                let dl = build_settings_modal(&view, &theme, ctx.viewport);
                let mut warnings = Vec::new();
                audit_draw_list(
                    &dl,
                    &AuditConfig::strict()
                        .for_theme(&theme)
                        .with_canvas_bg(preset.clear_color)
                        .with_contrast_audit(),
                    &mut warnings,
                );
                assert!(
                    warnings.is_empty(),
                    "narrow settings modal ({}, {pref:?}, pause={pause:?}) warnings: {warnings:#?}",
                    preset.name
                );
            }
        }
    }
}

#[test]
fn wrapping_choice_strip_all_banners_and_audio_edge_cases_audit_clean() {
    let theme = ThemeTokens::dark();
    let clear = THEME_PRESETS[0].clear_color;
    let mut c = Canvas::new((640.0, 520.0), &theme);
    let _ = c.flat([0.0, 0.0, 640.0, 520.0], Color(clear), 0.0, z::BG);

    // Wrapping ChoiceStrip with 8 items in narrow width.
    let items: Vec<ChoiceItem<'_>> = [
        ("Alpha", "c:0", true),
        ("Bravo", "c:1", false),
        ("Charlie", "c:2", false),
        ("Delta", "c:3", false),
        ("Echo", "c:4", false),
        ("Foxtrot", "c:5", false),
    ]
    .iter()
    .map(|&(label, hit_id, active)| ChoiceItem {
        label,
        hit_id,
        active,
        tone: None,
    })
    .collect();
    let used_h = c.choice_strip(
        [12.0, 12.0, 220.0, 100.0],
        &items,
        ChoiceStyle::Segmented,
        true,
    );
    assert!(
        used_h > 30.0,
        "expected wrapping to multiple rows; used_h={used_h}"
    );

    // All 4 banner tones.
    for (idx, tone) in [
        BannerTone::Info,
        BannerTone::Success,
        BannerTone::Warning,
        BannerTone::Danger,
    ]
    .into_iter()
    .enumerate()
    {
        let _ = c.banner(
            [12.0, 120.0 + idx as f32 * 40.0, 616.0, 34.0],
            tone,
            "Status notification message",
            None,
            None,
        );
    }

    // Huge 10,000-sample waveform downsamples safely under MAX_PLUGIN_RECTS, empty waveform is safe,
    // and NaN slider/knob/level_meter inputs never emit non-finite primitives.
    let huge_peaks: Vec<f32> = (0..10_000)
        .map(|i| {
            if i % 97 == 0 {
                f32::NAN
            } else {
                (i % 100) as f32 / 100.0
            }
        })
        .collect();
    let _ = c.waveform(
        [12.0, 290.0, 300.0, 72.0],
        "wav:huge",
        &huge_peaks,
        Some(0.3),
    );
    let _ = c.waveform([324.0, 290.0, 300.0, 72.0], "wav:empty", &[], None);
    let _ = c.slider(
        [12.0, 376.0, 200.0, 44.0],
        "sld:nan",
        "NaN",
        f32::NAN,
        "0.0",
        false,
    );
    let _ = c.knob(
        [224.0, 376.0, 88.0, 68.0],
        "knb:compact",
        "Tone",
        "",
        f32::INFINITY,
        "0%",
        false,
    );
    let _ = c.level_meter(
        [324.0, 376.0, 16.0, 68.0],
        f32::NAN,
        Some(f32::INFINITY),
        true,
    );

    let dl = c.finish();
    assert!(
        dl.rects.len() < 400,
        "waveform must cap bar count; rects={}",
        dl.rects.len()
    );

    let frame = SurfaceFrame {
        main: dl.clone(),
        overlay: None,
        clear_color: Some(clear),
        wake: WakeRequest::Idle,
    };
    validate_surface_frame(&frame).expect("frame must satisfy wire caps");

    let mut warnings = Vec::new();
    audit_draw_list(
        &dl,
        &AuditConfig::strict()
            .for_theme(&theme)
            .with_canvas_bg(clear)
            .with_contrast_audit(),
        &mut warnings,
    );
    assert!(warnings.is_empty(), "edge-case warnings: {warnings:#?}");
}

#[test]
fn host_ctx_settings_actions_paste_quit_and_pointer_leave_during_drag() {
    let poller = MockPoller::new();
    let surface = KitSurface::with_fixture(DemoKitApp::new(Arc::clone(&poller)), true)
        .with_pause_when_unfocused(true);
    let mut h = SurfaceTestHarness::new(surface, (800.0, 600.0));

    // Focus filter input, paste text, and verify on_paste -> on_ime_commit routing.
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 200.0,
        y: 68.0,
        hit_id: Some("in:filter".to_owned()),
        click_count: 1,
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::Paste {
        text: "pasted_clip".to_owned(),
    });
    assert_eq!(h.surface.app().filter.as_str(), "pasted_clip");

    // PointerLeave during active drag MUST NOT abort drag (only release or Focus(false) ends it).
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 60.0,
        y: 60.0,
        hit_id: Some("knob:gain".to_owned()),
        click_count: 1,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 60.0,
        y: 50.0,
        hit_id: Some("knob:gain".to_owned()),
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerLeave);
    assert_eq!(
        h.surface.app().drag_log.last().map(|d| d.0),
        Some(DragPhase::Start)
    );
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: false,
        x: 60.0,
        y: 50.0,
        hit_id: None,
        click_count: 0,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    assert_eq!(
        h.surface.app().drag_log.last().map(|d| d.0),
        Some(DragPhase::End)
    );

    // HostCtx settings actions: FollowDesktop, FollowDesktopWithAppStyle, TogglePauseUnfocused, cycle_theme, nudge_pollers.
    let mut open = true;
    h.surface
        .host_mut()
        .handle_settings_action(SettingsAction::FollowDesktop, &mut open);
    assert_eq!(
        h.surface.host().theme_state().preference(),
        &ThemePreference::FollowDesktop
    );
    h.surface
        .host_mut()
        .handle_settings_action(SettingsAction::FollowDesktopWithAppStyle, &mut open);
    assert!(matches!(
        h.surface.host().theme_state().preference(),
        ThemePreference::FollowWithPatch { patch } if !patch.is_empty()
    ));
    h.surface
        .host_mut()
        .handle_settings_action(SettingsAction::TogglePauseUnfocused, &mut open);
    assert!(!h.surface.host().pause_when_unfocused());
    h.surface.host_mut().nudge_pollers();
    assert_eq!(poller.nudges.load(Ordering::SeqCst), 1);
    let cycled = h.surface.host_mut().cycle_theme().to_owned();
    assert!(!cycled.is_empty());

    // Flush the pending SetThemePreference actions pushed via direct host_mut() calls above,
    // then verify KeyOutcome::Quit and CloseRequested emit SurfaceAction::RequestClose cleanly.
    let _ = h.deliver(SurfaceEvent::Configure { serial: 9 });
    let _ = h.deliver(SurfaceEvent::Key {
        key: "q".to_owned(),
        code: None,
        text: None,
        pressed: true,
        repeat: false,
        mods: KeyMods {
            ctrl: true,
            ..KeyMods::default()
        },
    });
    assert!(h.last_actions.contains(&SurfaceAction::RequestClose));

    let _ = h.deliver(SurfaceEvent::CloseRequested);
    assert!(h.last_actions.contains(&SurfaceAction::RequestClose));
    h.assert_clean();
}

#[test]
fn text_input_multibyte_utf8_and_cjk_caret_scrolling_stays_in_bounds() {
    let theme = ThemeTokens::dark();
    let sample = "café·日本語テスト·🚀·omega";
    let char_count = sample.chars().count();
    let rect = [12.0, 12.0, 110.0, 30.0];
    let audit_cfg = AuditConfig::strict()
        .for_theme(&theme)
        .with_canvas_bg(THEME_PRESETS[0].clear_color)
        .with_contrast_audit();

    let mut state = TextInputState::with_text(sample);
    // Walk the caret across every char position (from end back to 0) to cover start, middle,
    // CJK wide-char boundaries, emoji boundaries, and end scrolling.
    for step in 0..=char_count {
        let mut c = Canvas::new((240.0, 80.0), &theme);
        let _ = c.flat(
            [0.0, 0.0, 240.0, 80.0],
            Color(THEME_PRESETS[0].clear_color),
            0.0,
            z::BG,
        );
        let drawn = c
            .text_input(rect, "inp:utf8", &state, "placeholder", true)
            .expect("text_input renders");
        let dl = c.finish();

        // Exactly one text run + caret bar inside the box.
        assert_eq!(
            dl.texts.len(),
            1,
            "step {step} should emit one visible text run"
        );
        let text_run = &dl.texts[0];
        let caret_rect = dl
            .rects
            .iter()
            .find(|r| (r.rect[2] - 1.5).abs() < 1e-3 && r.fill == theme.accent.0)
            .expect("focused text_input must emit accent caret");
        assert!(
            caret_rect.rect[0] >= drawn[0] + 8.5
                && caret_rect.rect[0] + caret_rect.rect[2] <= drawn[0] + drawn[2] - 8.5,
            "step {step} caret x={} out of inner rect {:?}",
            caret_rect.rect[0],
            drawn
        );
        if step == 0 {
            // Caret at end of long multi-byte string: view must have scrolled past the prefix.
            assert!(
                !text_run.text.starts_with("café"),
                "scrolled end view should drop leading prefix, got {:?}",
                text_run.text
            );
            assert!(
                text_run.text.contains("omega"),
                "scrolled end view should include trailing suffix, got {:?}",
                text_run.text
            );
        } else if step == char_count {
            // Caret back at 0: view starts at the beginning of the string.
            assert!(
                text_run.text.starts_with("café"),
                "home view should start with prefix, got {:?}",
                text_run.text
            );
        }

        let mut warnings = Vec::new();
        audit_draw_list(&dl, &audit_cfg, &mut warnings);
        assert!(
            warnings.is_empty(),
            "step {step} audit warnings: {warnings:?}"
        );

        let _ = state.move_left();
    }
}

#[test]
fn slider_and_level_meter_survive_narrow_and_edge_clipped_rects() {
    let theme = ThemeTokens::dark();

    // H2: narrow slider (20..30px) and edge-clipped slider on 800w must never panic.
    for (bounds, rect) in [
        ((800.0, 400.0), [0.0, 0.0, 24.0, 40.0]),
        ((800.0, 400.0), [0.0, 0.0, 20.0, 40.0]),
        ((800.0, 400.0), [780.0, 100.0, 200.0, 40.0]),
    ] {
        let mut c = Canvas::new(bounds, &theme);
        let _ = c.slider(rect, "sl:edge", "Gain", 0.75, "75%", true);
        let dl = c.finish();
        assert!(crate::plugin_wire::validate_draw_list(&dl).is_ok());
    }

    // H3: edge-clipped vertical and horizontal level meters with peak markers must never panic.
    for (bounds, rect, vertical) in [
        ((400.0, 600.0), [10.0, 597.0, 12.0, 120.0], true),
        ((800.0, 400.0), [797.0, 10.0, 120.0, 12.0], false),
        ((400.0, 600.0), [10.0, 10.0, 12.0, 3.0], true),
        ((400.0, 600.0), [10.0, 10.0, 3.0, 12.0], false),
    ] {
        let mut c = Canvas::new(bounds, &theme);
        let _ = c.level_meter(rect, 0.5, Some(0.9), vertical);
        let dl = c.finish();
        assert!(crate::plugin_wire::validate_draw_list(&dl).is_ok());
    }
}

#[test]
fn kit_surface_preserves_after_ms_across_focus_visibility_snaps_scroll_and_emits_pause_action() {
    struct MeterScrollApp {
        scroll: ScrollState,
        drag_phases: Vec<DragPhase>,
        last_scroll_delta: Option<ScrollInput>,
    }

    impl MeterScrollApp {
        fn new() -> Self {
            let mut scroll = ScrollState::new();
            scroll.set_bounds(1200.0, 200.0);
            Self {
                scroll,
                drag_phases: Vec::new(),
                last_scroll_delta: None,
            }
        }
    }

    impl GlyphApp for MeterScrollApp {
        type Event = ();
        type Layout = ();

        fn title(&self) -> &str {
            "MeterScroll"
        }
        fn app_id(&self) -> &str {
            "meter-scroll"
        }
        fn supports_unfocused_pause(&self) -> bool {
            true
        }
        fn is_animating(&self) -> bool {
            self.scroll.is_animating()
        }
        fn step_animations(&mut self, dt_secs: f32) -> bool {
            self.scroll.step(dt_secs)
        }
        fn on_start(&mut self, host: &mut HostCtx<()>) {
            host.request_wake(WakeRequest::AfterMs { ms: 100 });
        }
        fn on_click(&mut self, hit_id: &str, _: bool, _: bool, host: &mut HostCtx<()>) -> bool {
            if let Some(act) = parse_settings_hit(hit_id) {
                let mut open = true;
                let _ = host.handle_settings_action(act, &mut open);
                return true;
            }
            false
        }
        fn on_drag(&mut self, drag: &DragEvent, _: &mut HostCtx<()>) -> bool {
            self.drag_phases.push(drag.phase);
            true
        }
        fn on_key(&mut self, _: &KeyInput, _: &mut HostCtx<()>) -> KeyOutcome {
            KeyOutcome::Ignored
        }
        fn on_scroll(
            &mut self,
            _: (f32, f32),
            _: Option<&str>,
            _: KeyMods,
            _: Option<&()>,
            delta: ScrollInput,
            _: &mut HostCtx<()>,
        ) -> bool {
            self.last_scroll_delta = Some(delta);
            delta.apply_to(&mut self.scroll)
        }
        fn on_tick(&mut self, _: f32, host: &mut HostCtx<()>) -> bool {
            host.request_wake(WakeRequest::AfterMs { ms: 100 });
            false
        }
        fn build_frame(&self, ctx: &FrameCtx<'_>) -> BuiltFrame<()> {
            let mut c = Canvas::from_ctx(ctx);
            let _ = c.flat(
                [0.0, 0.0, ctx.viewport.0, ctx.viewport.1],
                Color(ctx.clear_color),
                0.0,
                z::BG,
            );
            let _ = c.button(
                [20.0, 20.0, 120.0, 32.0],
                Some("btn:drag"),
                "Drag",
                ButtonTone::Subtle,
                false,
            );
            BuiltFrame {
                main: c.finish(),
                modal: None,
                layout: (),
            }
        }
    }

    let mut h = SurfaceTestHarness::new(KitSurface::new(MeterScrollApp::new()), (400.0, 300.0));
    assert_eq!(h.last_wake(), WakeRequest::AfterMs { ms: 100 });

    // M1: focus round-trip masks to Idle while unfocused and restores AfterMs on refocus.
    let _ = h.set_focused(false);
    assert_eq!(h.last_wake(), WakeRequest::Idle);
    let _ = h.set_focused(true);
    assert_eq!(h.last_wake(), WakeRequest::AfterMs { ms: 100 });

    // M1: visibility round-trip masks to Idle while hidden and restores AfterMs when shown.
    let _ = h.set_visible(false);
    assert_eq!(h.last_wake(), WakeRequest::Idle);
    let _ = h.set_visible(true);
    assert_eq!(h.last_wake(), WakeRequest::AfterMs { ms: 100 });

    // M2: TogglePauseUnfocused emits SetPauseWhenUnfocused and updates harness state.
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 50.0,
        y: 30.0,
        hit_id: Some("settings:toggle_pause".into()),
        click_count: 1,
        frame_seq: 1,
        mods: KeyMods::default(),
    });
    assert!(h
        .last_actions
        .contains(&SurfaceAction::SetPauseWhenUnfocused { pause: false }));
    assert_eq!(h.pause_when_unfocused, Some(false));

    // M5: focused wheel ease snaps immediately on Focus(false), and unfocused wheel scroll
    // jumps the full distance in 1 frame while staying 0 Hz Idle.
    let _ = h.deliver(SurfaceEvent::Scroll {
        x: 50.0,
        y: 50.0,
        dx: 0.0,
        dy: 2.0,
        unit: SurfaceScrollUnit::Lines,
        timestamp_ms: 10,
        mods: KeyMods::default(),
    });
    assert!(h.surface.app().scroll.is_animating());
    let target_before_blur = h.surface.app().scroll.target_px();
    let _ = h.set_focused(false);
    assert!(!h.surface.app().scroll.is_animating());
    assert!((h.surface.app().scroll.offset_px() - target_before_blur).abs() < 1e-2);
    assert_eq!(h.last_wake(), WakeRequest::Idle);

    // Unfocused wheel scroll completes full jump immediately in 1 frame with 0 Hz idle.
    let off_before = h.surface.app().scroll.offset_px();
    let _ = h.deliver(SurfaceEvent::Scroll {
        x: 50.0,
        y: 50.0,
        dx: 0.0,
        dy: 3.0,
        unit: SurfaceScrollUnit::Lines,
        timestamp_ms: 20,
        mods: KeyMods::default(),
    });
    assert!(!h.surface.app().scroll.is_animating());
    assert!(
        (h.surface.app().scroll.offset_px()
            - (off_before + 3.0 * crate::scroll::DEFAULT_LINE_HEIGHT_PX))
            .abs()
            < 1e-2
    );
    assert_eq!(h.last_wake(), WakeRequest::Idle);

    // #16: macOS Shift+wheel arriving on `dx` falls back to `dx` when `dy == 0`.
    let _ = h.set_focused(true);
    let _ = h.deliver(SurfaceEvent::Scroll {
        x: 50.0,
        y: 50.0,
        dx: -1.5,
        dy: 0.0,
        unit: SurfaceScrollUnit::Lines,
        timestamp_ms: 30,
        mods: KeyMods {
            shift: true,
            ..KeyMods::default()
        },
    });
    assert_eq!(
        h.surface.app().last_scroll_delta,
        Some(ScrollInput::Line {
            lines: -1.5,
            now_ms: 30
        })
    );

    // #16: Visibility(false) cancels an active drag cleanly.
    let _ = h.deliver(SurfaceEvent::PointerButton {
        button: SurfaceButton::Left,
        pressed: true,
        x: 40.0,
        y: 36.0,
        hit_id: Some("btn:drag".into()),
        click_count: 1,
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    let _ = h.deliver(SurfaceEvent::PointerMove {
        x: 55.0,
        y: 36.0,
        hit_id: Some("btn:drag".into()),
        frame_seq: 2,
        mods: KeyMods::default(),
    });
    assert_eq!(h.surface.app().drag_phases.last(), Some(&DragPhase::Start));
    let _ = h.set_visible(false);
    assert_eq!(h.surface.app().drag_phases.last(), Some(&DragPhase::End));

    // #15: SurfaceTestHarness::set_theme syncs theme_state so later SetThemePreference uses the
    // updated desktop base (not stale builtin_dark).
    let _ = h.set_visible(true);
    let nord = crate::ResolvedTheme::from_preset("nord").unwrap();
    let _ = h.set_theme(nord, "nord", ThemePreference::FollowDesktop);
    let green = Color::rgb_hex(0x34d399, 1.0);
    h.surface
        .host_mut()
        .set_theme_preference(ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(green),
        });
    let _ = h.deliver(SurfaceEvent::Configure { serial: 5 });
    assert_eq!(h.env.desktop_theme_name, "nord");
    assert_eq!(h.env.theme.preset_name, "nord");
    assert_eq!(h.env.theme.tokens.bg_panel, ThemeTokens::nord().bg_panel);
    assert_eq!(h.env.theme.tokens.accent, green);
}

#[test]
fn scrollbar_and_shadow_inside_with_clip_stay_inside_clip_region() {
    let theme = ThemeTokens::dark();
    let mut c = Canvas::new((400.0, 300.0), &theme);
    let outer_clip = [20.0, 20.0, 180.0, 120.0];
    let _ = c.with_clip(outer_clip, 8, 4, |c| {
        c.shadow(
            [140.0, 90.0, 120.0, 80.0],
            Color::rgba(0.0, 0.0, 0.0, 0.5),
            6.0,
            12.0,
            z::CARD,
        );
        c.paint_scrollbar([30.0, 30.0, 160.0, 100.0], 600.0, 100.0, z::SCROLLBAR);
    });
    let dl = c.finish();

    // Neither shadow nor scrollbar may escape to top-level unclipped dl.rects / dl.shadows.
    assert!(
        dl.shadows.is_empty(),
        "clipped shadow must not emit unclipped UiShadow"
    );
    assert!(
        dl.rects.is_empty(),
        "clipped scrollbar/shadow must not emit unclipped dl.rects"
    );
    assert_eq!(dl.clips.len(), 1);
    assert_eq!(dl.clips[0].rect, outer_clip);
    assert_eq!(
        dl.clips[0].rects.len(),
        2,
        "expected clipped shadow rect + clipped scrollbar thumb rect inside clip region"
    );
    for r in &dl.clips[0].rects {
        assert!(
            r.rect[0] >= outer_clip[0] - 0.1
                && r.rect[1] >= outer_clip[1] - 0.1
                && r.rect[0] + r.rect[2] <= outer_clip[0] + outer_clip[2] + 0.1
                && r.rect[1] + r.rect[3] <= outer_clip[1] + outer_clip[3] + 0.1,
            "clipped rect {:?} escaped outer_clip {:?}",
            r.rect,
            outer_clip
        );
    }
}

#[test]
fn windows_altgr_inserts_text_and_small_settings_modal_fits_viewport() {
    // #17: Windows AltGr reports ctrl + alt + printable text.
    let altgr_at = KeyInput::from_surface_key(
        "@",
        Some("@".to_owned()),
        KeyMods {
            ctrl: true,
            alt: true,
            shift: false,
            super_key: false,
        },
    );
    assert_eq!(
        translate_text_edit_key(&altgr_at),
        Some(TextEditAction::Insert("@".to_owned()))
    );

    // Regular Ctrl+A shortcut (without Alt) must still be ignored by text editing.
    let ctrl_a = KeyInput::from_surface_key(
        "a",
        Some("a".to_owned()),
        KeyMods {
            ctrl: true,
            alt: false,
            shift: false,
            super_key: false,
        },
    );
    assert_eq!(translate_text_edit_key(&ctrl_a), None);

    // #18: Settings modal on a small Stage pane fits strictly inside viewport (no 320x240 overflow).
    let theme = ThemeTokens::dark();
    let pref = ThemePreference::FollowDesktop;
    let ctx = FrameCtx {
        viewport: (240.0, 180.0),
        theme: &theme,
        clear_color: THEME_PRESETS[0].clear_color,
        active_theme_name: "dark",
        desktop_theme_name: "dark",
        theme_pref: &pref,
        has_app_patch: false,
        hovered: None,
        focused: true,
        caps: GrantedCapabilities::default(),
        pause_when_unfocused: Some(true),
    };
    let modal = build_settings_modal(
        &SettingsModalView::from_ctx("Mini", &ctx, &[], &[]),
        &theme,
        (240.0, 180.0),
    );
    assert_eq!(modal.size, (240.0, 180.0));
    assert!(crate::plugin_wire::validate_draw_list(&modal).is_ok());
}
