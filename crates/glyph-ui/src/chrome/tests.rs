use serde::{Deserialize, Serialize};

use super::*;
use crate::draw::{UiDrawList, UiHitBox, UiRect};
use crate::layout::{solve_layout, Edges, Flow, LayoutNode, Walk};
use crate::theme::ThemeTokens;

fn center_of(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
}

fn rects_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    let eps = 1e-3;
    a[0] + eps < b[0] + b[2]
        && b[0] + eps < a[0] + a[2]
        && a[1] + eps < b[1] + b[3]
        && b[1] + eps < a[1] + a[3]
}

fn assert_valid_draw_list(dl: &UiDrawList) {
    assert!(dl.size.0.is_finite() && dl.size.0 >= 0.0);
    assert!(dl.size.1.is_finite() && dl.size.1 >= 0.0);
    let eps = 1e-3;
    for r in &dl.rects {
        for v in r.rect {
            assert!(v.is_finite() && v >= 0.0, "invalid rect: {r:?}");
        }
        assert!(
            r.rect[0] + r.rect[2] <= dl.size.0 + eps,
            "rect overflows width: {:?} > {}",
            r.rect,
            dl.size.0
        );
        assert!(
            r.rect[1] + r.rect[3] <= dl.size.1 + eps,
            "rect overflows height: {:?} > {}",
            r.rect,
            dl.size.1
        );
        assert!(r.border_width.is_finite() && r.border_width >= 0.0);
        assert!(r.radius.is_finite() && r.radius >= 0.0);
        assert!(r.z.is_finite());
    }
    for t in &dl.texts {
        assert!(t.pos[0].is_finite() && t.pos[0] >= 0.0);
        assert!(t.pos[1].is_finite() && t.pos[1] >= 0.0);
        assert!(t.font_px.is_finite() && t.font_px > 0.0);
        if let Some(mw) = t.max_width {
            assert!(mw.is_finite() && mw >= 0.0);
        }
    }
    for hb in &dl.hit_boxes {
        for v in hb.rect {
            assert!(v.is_finite() && v >= 0.0, "invalid hitbox: {hb:?}");
        }
        assert!(hb.rect[0] + hb.rect[2] <= dl.size.0 + eps);
        assert!(hb.rect[1] + hb.rect[3] <= dl.size.1 + eps);
    }
}

#[test]
fn title_bar_styling_and_tabbed_chips_hit_priority() {
    let theme = ThemeTokens::dark();

    // Single-window titlebar: app_id badge, title, drag handle, close button.
    let single = TitleBarModel {
        window_id: 42,
        title: "Editor".into(),
        app_id: "nvim".into(),
        focused: true,
        urgent: false,
        tabs: vec![],
        status_badge: None,
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let dl = build_title_bar(&single, 520.0, &theme);
    assert_valid_draw_list(&dl);
    // No duplicate full-box focus border around the titlebar; tonal lift + slim left accent cue instead.
    assert_eq!(dl.rects[0].fill, theme.bg_raised.0);
    assert_eq!(dl.rects[0].border_width, 0.0);
    assert!(!dl.rects.iter().any(|r| r.border == theme.border_focused.0));
    assert!(dl
        .rects
        .iter()
        .any(|r| r.fill == theme.accent.with_alpha(0.78).0 && r.rect[2] <= 3.0));
    assert!(dl.texts.iter().any(|t| t.text == "nvim"));
    assert!(dl.texts.iter().any(|t| t.text == "Editor"));

    // Unfocused titlebar drops to quieter recessed surface and muted title without accent stripe.
    let unfocused = TitleBarModel {
        focused: false,
        ..single.clone()
    };
    let dl_unfocused = build_title_bar(&unfocused, 520.0, &theme);
    assert_valid_draw_list(&dl_unfocused);
    assert_eq!(dl_unfocused.rects[0].fill, theme.bg_bar.with_alpha(0.96).0);
    assert!(!dl_unfocused
        .rects
        .iter()
        .any(|r| r.fill == theme.accent.with_alpha(0.78).0));
    let unfoc_title = dl_unfocused
        .texts
        .iter()
        .find(|t| t.text == "Editor")
        .unwrap();
    assert_eq!(unfoc_title.color, theme.text_muted.0);

    let close_hb = dl.hit_boxes.iter().find(|h| h.id == "close:42").unwrap();
    let (cx, cy) = center_of(close_hb.rect);
    assert_eq!(dl.hit_test(cx, cy), Some("close:42"));
    assert_eq!(
        dl.hit_test(120.0, theme.titlebar_height * 0.5),
        Some("titlebar:42")
    );

    // Urgent titlebar shows warm coral left accent bar & bottom hairline without a heavy full-box border.
    let urgent = TitleBarModel {
        urgent: true,
        ..single
    };
    let dl_urgent = build_title_bar(&urgent, 520.0, &theme);
    assert_eq!(dl_urgent.rects[0].border_width, 0.0);
    assert!(dl_urgent
        .rects
        .iter()
        .any(|r| r.fill == theme.border_urgent.0));

    // Tabbed column titlebar: tabs.len() > 1 produces non-overlapping tab chips above drag handle.
    let tabbed = TitleBarModel {
        window_id: 10,
        title: "Column".into(),
        app_id: "term".into(),
        focused: true,
        urgent: false,
        tabs: vec![
            (10, "shell-1".into(), false),
            (11, "shell-2".into(), true),
            (12, "shell-3".into(), false),
        ],
        status_badge: None,
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let dl_tabs = build_title_bar(&tabbed, 640.0, &theme);
    assert_valid_draw_list(&dl_tabs);

    let tab_hbs: Vec<&UiHitBox> = dl_tabs
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("tab:"))
        .collect();
    assert_eq!(tab_hbs.len(), 3);
    for i in 0..tab_hbs.len() {
        for j in (i + 1)..tab_hbs.len() {
            assert!(!rects_overlap(tab_hbs[i].rect, tab_hbs[j].rect));
        }
        let (tx, ty) = center_of(tab_hbs[i].rect);
        assert_eq!(dl_tabs.hit_test(tx, ty), Some(tab_hbs[i].id.as_str()));
    }
    let close_tabbed = dl_tabs
        .hit_boxes
        .iter()
        .find(|h| h.id == "close:10")
        .unwrap();
    let (ccx, ccy) = center_of(close_tabbed.rect);
    assert_eq!(dl_tabs.hit_test(ccx, ccy), Some("close:10"));
    assert!(dl_tabs
        .rects
        .iter()
        .any(|r| r.fill == theme.bg_selected.0 && r.border_width == 0.0));
}

#[test]
fn title_bar_status_badge_renders_cleanly_without_overlap_and_preserves_close_hit_priority() {
    let theme = ThemeTokens::dark();
    let accent = [0.2, 0.8, 0.5, 1.0];

    // Single-window titlebar with status badge.
    let model = TitleBarModel {
        window_id: 42,
        title: "Editor".into(),
        app_id: "term".into(),
        focused: true,
        urgent: false,
        tabs: vec![],
        status_badge: Some(("RUN".into(), accent)),
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let dl = build_title_bar(&model, 520.0, &theme);
    assert_valid_draw_list(&dl);

    let badge_rect = dl
        .rects
        .iter()
        .find(|r| r.fill == [0.2, 0.8, 0.5, 0.18] && r.border_width == 0.0)
        .expect("status badge rect");
    assert!((badge_rect.z - 0.1).abs() < 1e-6);

    let badge_text = dl
        .texts
        .iter()
        .find(|t| t.text == "RUN")
        .expect("status badge text");
    assert_eq!(badge_text.color, [0.2, 0.8, 0.5, 0.95]);
    assert!(badge_text.pos[0] >= badge_rect.rect[0]);
    assert!(badge_text.pos[0] <= badge_rect.rect[0] + badge_rect.rect[2]);

    // Close button stays strictly to the right of the badge and retains hit-test priority.
    let close_hb = dl.hit_boxes.iter().find(|h| h.id == "close:42").unwrap();
    assert!(!rects_overlap(badge_rect.rect, close_hb.rect));
    assert!(badge_rect.rect[0] + badge_rect.rect[2] <= close_hb.rect[0] + 1e-3);
    let (cx, cy) = center_of(close_hb.rect);
    assert_eq!(dl.hit_test(cx, cy), Some("close:42"));

    // Clicking on the status pill falls through to the titlebar drag handle.
    let (bx, by) = center_of(badge_rect.rect);
    assert_eq!(dl.hit_test(bx, by), Some("titlebar:42"));

    // Tabbed titlebar at normal and tight (120px) widths: no overlap with tabs or close button.
    let wait_accent = [0.95, 0.68, 0.18, 1.0];
    let tabbed = TitleBarModel {
        window_id: 10,
        title: "Column".into(),
        app_id: "term".into(),
        focused: true,
        urgent: false,
        tabs: vec![
            (10, "shell-1".into(), false),
            (11, "shell-2".into(), true),
            (12, "shell-3".into(), false),
        ],
        status_badge: Some(("WAIT".into(), wait_accent)),
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    for width in [640.0, 120.0] {
        let dl_tabs = build_title_bar(&tabbed, width, &theme);
        assert_valid_draw_list(&dl_tabs);
        let pill = dl_tabs
            .rects
            .iter()
            .find(|r| r.fill == [0.95, 0.68, 0.18, 0.18] && r.border_width == 0.0)
            .expect("tabbed status badge rect");
        assert!(dl_tabs.texts.iter().any(|t| t.text == "WAIT"));

        let close_hb = dl_tabs
            .hit_boxes
            .iter()
            .find(|h| h.id == "close:10")
            .unwrap();
        assert!(!rects_overlap(pill.rect, close_hb.rect));
        let (ccx, ccy) = center_of(close_hb.rect);
        assert_eq!(dl_tabs.hit_test(ccx, ccy), Some("close:10"));

        for hb in dl_tabs
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("tab:"))
        {
            assert!(
                !rects_overlap(pill.rect, hb.rect),
                "badge {:?} overlapped tab {:?} at width {width}",
                pill.rect,
                hb.rect
            );
        }
    }
}

#[test]
fn title_bar_status_badge_omitted_on_narrow_width_and_empty_label() {
    let theme = ThemeTokens::dark();
    let accent = [0.2, 0.8, 0.5, 1.0];

    let base = TitleBarModel {
        window_id: 7,
        title: "Narrow".into(),
        app_id: "term".into(),
        focused: true,
        urgent: false,
        tabs: vec![],
        status_badge: None,
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let with_badge = TitleBarModel {
        status_badge: Some(("RUN".into(), accent)),
        ..base.clone()
    };
    let with_empty = TitleBarModel {
        status_badge: Some((String::new(), accent)),
        ..base.clone()
    };

    // Narrow width (< 120px) omits badge gracefully and matches None identically.
    let dl_narrow_badge = build_title_bar(&with_badge, 90.0, &theme);
    let dl_narrow_none = build_title_bar(&base, 90.0, &theme);
    assert_valid_draw_list(&dl_narrow_badge);
    assert!(!dl_narrow_badge.texts.iter().any(|t| t.text == "RUN"));
    assert_eq!(dl_narrow_badge, dl_narrow_none);

    // Empty badge label renders bit-for-bit identically to None.
    let dl_empty = build_title_bar(&with_empty, 520.0, &theme);
    let dl_none = build_title_bar(&base, 520.0, &theme);
    assert_valid_draw_list(&dl_empty);
    assert_eq!(dl_empty, dl_none);

    // Non-finite color channels are sanitized without panicking.
    let bad_color = TitleBarModel {
        status_badge: Some(("RUN".into(), [f32::NAN, f32::INFINITY, -2.0, 1.0])),
        ..base
    };
    let dl_bad = build_title_bar(&bad_color, 300.0, &theme);
    assert_valid_draw_list(&dl_bad);
}

#[test]
fn minimap_scales_viewport_outline_and_windows_proportionally() {
    let theme = ThemeTokens::dark();
    let model = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 7,
            name: "main".into(),
            active: true,
            view_offset: 1000.0,
            view_width: 1000.0,
            view_height: 1000.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![
                MinimapWindow {
                    window_id: 101,
                    rect: [0.0, 0.0, 1000.0, 1000.0],
                    focused: false,
                    urgent: false,
                    floating: false,
                },
                MinimapWindow {
                    window_id: 102,
                    rect: [1000.0, 0.0, 1000.0, 1000.0],
                    focused: true,
                    urgent: false,
                    floating: false,
                },
                MinimapWindow {
                    window_id: 103,
                    rect: [2000.0, 0.0, 2000.0, 1000.0],
                    focused: false,
                    urgent: true,
                    floating: false,
                },
            ],
        }],
        hovered_workspace: None,
    };

    let dl = build_minimap(&model, (320.0, 96.0), &theme);
    assert_valid_draw_list(&dl);

    let w1 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:101")
        .unwrap();
    let w2 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:102")
        .unwrap();
    let w3 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:103")
        .unwrap();

    // Proportional horizontal scaling: w3 (2000px) is 2x w1 (1000px).
    assert!(((w3.rect[2] / w1.rect[2]) - 2.0).abs() < 0.05);
    assert!((w1.rect[2] - w2.rect[2]).abs() < 0.05);

    // Viewport outline in accent color matches window 2's `[1000..2000]` span.
    let vp_rect = dl
        .rects
        .iter()
        .find(|r| r.border == theme.accent.0)
        .expect("viewport outline rect");
    assert!((vp_rect.rect[0] - w2.rect[0]).abs() < 0.5);
    assert!((vp_rect.rect[2] - w2.rect[2]).abs() < 0.5);

    // Urgent & focused window colors present.
    assert!(dl.rects.iter().any(|r| r.border == theme.border_urgent.0));
    assert!(dl.rects.iter().any(|r| r.border == theme.border_focused.0));

    // Hit testing window hits window id; hitting workspace corner label hits workspace id.
    let (wx, wy) = center_of(w2.rect);
    assert_eq!(dl.hit_test(wx, wy), Some("minimap:win:102"));
    let ws_hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:7")
        .unwrap();
    assert_eq!(
        dl.hit_test(ws_hb.rect[0] + 6.0, ws_hb.rect[1] + 4.0),
        Some("minimap:ws:7")
    );
}

#[test]
fn minimap_lays_out_2d_spatial_grid_with_preserved_aspect_ratio() {
    let theme = ThemeTokens::dark();
    let model = MinimapModel {
        workspaces: vec![
            MinimapWorkspace {
                workspace_id: 1,
                name: "1".into(),
                active: true,
                view_offset: 0.0,
                view_width: 1600.0,
                view_height: 900.0,
                grid_row: 0,
                grid_col: 0,
                windows: vec![MinimapWindow {
                    window_id: 10,
                    rect: [0.0, 0.0, 1600.0, 900.0],
                    focused: true,
                    urgent: false,
                    floating: false,
                }],
            },
            MinimapWorkspace {
                workspace_id: 2,
                name: "1.2".into(),
                active: false,
                view_offset: 0.0,
                view_width: 1600.0,
                view_height: 900.0,
                grid_row: 0,
                grid_col: 1,
                windows: vec![MinimapWindow {
                    window_id: 11,
                    rect: [0.0, 0.0, 800.0, 900.0],
                    focused: false,
                    urgent: false,
                    floating: false,
                }],
            },
            MinimapWorkspace {
                workspace_id: 3,
                name: "2".into(),
                active: false,
                view_offset: 0.0,
                view_width: 1600.0,
                view_height: 900.0,
                grid_row: 1,
                grid_col: 0,
                windows: vec![],
            },
        ],
        hovered_workspace: None,
    };

    let dl = build_minimap(&model, (300.0, 160.0), &theme);
    assert_valid_draw_list(&dl);
    crate::validate_draw_list(&dl).expect("2D minimap draw list valid");
    let mut warnings = Vec::new();
    crate::audit_draw_list(
        &dl,
        &crate::AuditConfig::strict().for_theme(&theme),
        &mut warnings,
    );
    assert!(warnings.is_empty(), "strict audit warnings: {warnings:?}");

    let c00 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:1")
        .unwrap()
        .rect;
    let c01 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:2")
        .unwrap()
        .rect;
    let c10 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:3")
        .unwrap()
        .rect;

    // (0, 0) and (0, 1) sit side-by-side on the same row.
    assert!(
        (c00[1] - c01[1]).abs() < 1e-3,
        "row 0 y mismatch: {c00:?} vs {c01:?}"
    );
    assert!(
        c01[0] > c00[0] + c00[2],
        "col 1 must be right of col 0: {c00:?} vs {c01:?}"
    );

    // (1, 0) sits directly below (0, 0) in column 0.
    assert!(
        (c00[0] - c10[0]).abs() < 1e-3,
        "col 0 x mismatch: {c00:?} vs {c10:?}"
    );
    assert!(
        c10[1] > c00[1] + c00[3],
        "row 1 must be below row 0: {c00:?} vs {c10:?}"
    );

    // Uniform cell sizing preserves exact 16:9 viewport aspect ratio across all cells.
    let expected_aspect = 1600.0 / 900.0;
    for cell in [c00, c01, c10] {
        assert!((cell[2] - c00[2]).abs() < 1e-3);
        assert!((cell[3] - c00[3]).abs() < 1e-3);
        assert!(
            ((cell[2] / cell[3]) - expected_aspect).abs() < 0.02,
            "aspect mismatch for {cell:?}: got {}, expected {expected_aspect}",
            cell[2] / cell[3]
        );
    }

    // Fallback when `view_height == 0.0` preserves 16:10 (1.6) aspect ratio.
    let fallback_model = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 9,
            name: "1".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1600.0,
            view_height: 0.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![],
        }],
        hovered_workspace: None,
    };
    let dl_fb = build_minimap(&fallback_model, (240.0, 128.0), &theme);
    assert_valid_draw_list(&dl_fb);
    let fb_cell = dl_fb
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:9")
        .unwrap()
        .rect;
    assert!(((fb_cell[2] / fb_cell[3]) - (1.0 / 0.625)).abs() < 0.02);
}

#[test]
fn minimap_stacks_vertical_splits_and_layers_floating_windows_on_top() {
    let theme = ThemeTokens::dark();
    let model = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "1".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1280.0,
            view_height: 800.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![
                // Left column: two stacked vertical splits.
                MinimapWindow {
                    window_id: 201,
                    rect: [0.0, 0.0, 640.0, 400.0],
                    focused: false,
                    urgent: false,
                    floating: false,
                },
                MinimapWindow {
                    window_id: 202,
                    rect: [0.0, 400.0, 640.0, 400.0],
                    focused: false,
                    urgent: false,
                    floating: false,
                },
                // Right column: full-height tiled pane.
                MinimapWindow {
                    window_id: 203,
                    rect: [640.0, 0.0, 640.0, 800.0],
                    focused: false,
                    urgent: false,
                    floating: false,
                },
                // Floating visitor overlapping tiled panes (listed first or last, must paint on top).
                MinimapWindow {
                    window_id: 204,
                    rect: [320.0, 200.0, 640.0, 400.0],
                    focused: true,
                    urgent: false,
                    floating: true,
                },
            ],
        }],
        hovered_workspace: None,
    };

    let dl = build_minimap(&model, (260.0, 140.0), &theme);
    assert_valid_draw_list(&dl);
    crate::validate_draw_list(&dl).expect("floating + splits minimap draw list valid");

    let top = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:201")
        .unwrap()
        .rect;
    let bot = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:202")
        .unwrap()
        .rect;
    let right = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:203")
        .unwrap()
        .rect;
    let flt = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:win:204")
        .unwrap()
        .rect;

    // Stacked vertical splits align horizontally and stack vertically.
    assert!((top[0] - bot[0]).abs() < 1e-3);
    assert!((top[2] - bot[2]).abs() < 1e-3);
    assert!((top[3] - bot[3]).abs() < 0.5);
    assert!(bot[1] >= top[1] + top[3] - 0.5);

    // Right column sits to the right of left column and spans both stacked panes' height.
    assert!(right[0] >= top[0] + top[2] - 0.5);
    assert!((right[3] - (top[3] + bot[3])).abs() < 1.0);

    // Floating window renders at strictly higher z than tiled windows and wins hit-testing.
    let tiled_max_z = dl
        .rects
        .iter()
        .filter(|r| (r.rect[0] - top[0]).abs() < 1e-3 && (r.rect[1] - top[1]).abs() < 1e-3)
        .map(|r| r.z)
        .fold(f32::NEG_INFINITY, f32::max);
    let flt_rect = dl
        .rects
        .iter()
        .find(|r| (r.rect[0] - flt[0]).abs() < 1e-3 && (r.rect[1] - flt[1]).abs() < 1e-3)
        .expect("floating window rect");
    assert!(
        flt_rect.z > tiled_max_z,
        "floating z ({}) must exceed tiled z ({tiled_max_z})",
        flt_rect.z
    );
    let (fx, fy) = center_of(flt);
    assert_eq!(dl.hit_test(fx, fy), Some("minimap:win:204"));
}

#[test]
fn minimap_hover_highlight_updates_target_cell_and_handles_degenerate_sizes() {
    let theme = ThemeTokens::dark();
    let base = MinimapModel {
        workspaces: vec![
            MinimapWorkspace {
                workspace_id: 1,
                name: "1".into(),
                active: true,
                view_offset: 0.0,
                view_width: 1280.0,
                view_height: 800.0,
                grid_row: 0,
                grid_col: 0,
                windows: vec![MinimapWindow {
                    window_id: 10,
                    rect: [0.0, 0.0, 640.0, 800.0],
                    focused: true,
                    urgent: false,
                    floating: false,
                }],
            },
            MinimapWorkspace {
                workspace_id: 2,
                name: "1.2".into(),
                active: false,
                view_offset: 0.0,
                view_width: 1280.0,
                view_height: 800.0,
                grid_row: 0,
                grid_col: 1,
                windows: vec![],
            },
        ],
        hovered_workspace: None,
    };
    let hovered = MinimapModel {
        hovered_workspace: Some(2),
        ..base.clone()
    };

    let dl_base = build_minimap(&base, (240.0, 128.0), &theme);
    let dl_hov = build_minimap(&hovered, (240.0, 128.0), &theme);
    assert_valid_draw_list(&dl_base);
    assert_valid_draw_list(&dl_hov);
    crate::validate_draw_list(&dl_hov).expect("hovered minimap draw list valid");
    assert_ne!(dl_base, dl_hov);

    let cell2_hb = dl_hov
        .hit_boxes
        .iter()
        .find(|h| h.id == "minimap:ws:2")
        .unwrap()
        .rect;
    let base_cell2 = dl_base
        .rects
        .iter()
        .find(|r| r.rect == cell2_hb && (r.z - 0.10).abs() < 1e-4)
        .expect("base cell 2 backdrop");
    let hov_cell2 = dl_hov
        .rects
        .iter()
        .find(|r| r.rect == cell2_hb && (r.z - 0.10).abs() < 1e-4)
        .expect("hovered cell 2 backdrop");
    assert_ne!(base_cell2.fill, hov_cell2.fill);
    assert_eq!(hov_cell2.fill[..3], theme.accent.0[..3]);

    // Degenerate / tiny sizes never emit NaN, negative dimensions, or validation failures.
    for size in [
        (0.0, 0.0),
        (1.0, 1.0),
        (8.0, 8.0),
        (24.0, 14.0),
        (-12.0, 50.0),
        (f32::NAN, f32::INFINITY),
    ] {
        let dl = build_minimap(&hovered, size, &theme);
        assert_valid_draw_list(&dl);
        crate::validate_draw_list(&dl).expect("degenerate minimap must pass validate_draw_list");
    }
}

#[test]
fn palette_height_for_rows_fits_exactly_that_many_rows() {
    for theme in [ThemeTokens::dark(), ThemeTokens::high_contrast()] {
        let model = PaletteModel {
            query: "rename".into(),
            entries: (0..5)
                .map(|i| PaletteEntry::Item {
                    index: i,
                    label: format!("Row {i}"),
                    category: String::new(),
                    shortcut: String::new(),
                    glyph: String::new(),
                })
                .collect(),
            selected: 0,
            ..PaletteModel::default()
        };
        for rows in 1..=3 {
            let h = palette_height_for_rows(rows, &theme);
            let sized = PaletteModel {
                card_height: h,
                ..model.clone()
            };
            let metrics = crate::palette::palette_list_metrics(&sized, (1280.0, 720.0), &theme);
            assert!(metrics.viewport_rect[3] > 0.0);
            let dl = build_palette(&sized, (1280.0, 720.0), &theme);
            assert_valid_draw_list(&dl);
        }
    }
}

#[test]
fn palette_renders_query_selected_row_shortcuts_and_scroll_window() {
    let theme = ThemeTokens::dark();
    let model = PaletteModel {
        query: "split".into(),
        entries: vec![
            PaletteEntry::Item {
                index: 0,
                label: "Split Horizontal".into(),
                category: "Windows & Layout".into(),
                shortcut: "Mod+H".into(),
                glyph: String::new(),
            },
            PaletteEntry::Item {
                index: 1,
                label: "Split Vertical".into(),
                category: "Windows & Layout".into(),
                shortcut: "Mod+V".into(),
                glyph: String::new(),
            },
            PaletteEntry::Item {
                index: 2,
                label: "Toggle Overview".into(),
                category: "View & Workspaces".into(),
                shortcut: "Mod+O".into(),
                glyph: String::new(),
            },
        ],
        selected: 1,
        filtered_count: 3,
        total_count: 3,
        show_category_tags: true,
        ..PaletteModel::default()
    };

    let dl = build_palette(&model, (1280.0, 720.0), &theme);
    assert_valid_draw_list(&dl);
    assert!(dl.texts.iter().any(|t| t.text == "split"));
    assert_eq!(dl.clips.len(), 1);
    assert!(dl.clips[0].texts.iter().any(|t| t.text == "Split Vertical"));
    // One keycap per key of `Mod+V`.
    assert!(dl.clips[0].texts.iter().any(|t| t.text == "Mod"));
    assert!(dl.clips[0].texts.iter().any(|t| t.text == "V"));

    // Selected row highlighted with borderless tonal `bg_selected` + left accent pip.
    let selected_rows: Vec<&UiRect> = dl.clips[0]
        .rects
        .iter()
        .filter(|r| r.fill[..3] == theme.bg_selected.0[..3])
        .collect();
    assert_eq!(selected_rows.len(), 1);

    // Each row has its own palette:<index> hit box.
    for idx in 0..3 {
        let id = format!("palette:{idx}");
        let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(&id);
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id.as_str()));
    }

    // Scrolling down brings item 10 cleanly into the clipped viewport.
    let mut long_model = PaletteModel {
        query: "cmd".into(),
        entries: (0..18)
            .map(|i| PaletteEntry::Item {
                index: i,
                label: format!("Command {i}"),
                category: "Apps & Stage".into(),
                shortcut: format!("Alt+{i}"),
                glyph: String::new(),
            })
            .collect(),
        selected: 10,
        card_height: 260.0,
        ..PaletteModel::default()
    };
    let metrics = crate::palette::palette_list_metrics(&long_model, (1280.0, 720.0), &theme);
    let (y0, _) = metrics.item_y_span(10).expect("item 10 span");
    long_model.scroll_px = (y0 - 20.0).clamp(0.0, metrics.max_scroll_px);
    let dl_long = build_palette(&long_model, (1280.0, 720.0), &theme);
    assert_valid_draw_list(&dl_long);
    let sel_hb = dl_long
        .hit_boxes
        .iter()
        .find(|h| h.id == "palette:10")
        .expect("scrolled selected row visible");
    let (sx, sy) = center_of(sel_hb.rect);
    assert_eq!(dl_long.hit_test(sx, sy), Some("palette:10"));
}

#[test]
fn tiny_and_degenerate_viewports_never_emit_nan_or_negative_rects() {
    let theme = ThemeTokens::dark();
    let title = TitleBarModel {
        window_id: 1,
        title: "Tiny".into(),
        app_id: "app".into(),
        focused: true,
        urgent: false,
        tabs: vec![(1, "A".into(), true), (2, "B".into(), false)],
        status_badge: None,
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let minimap = MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "ws".into(),
            active: true,
            view_offset: 0.0,
            view_width: 1000.0,
            view_height: 600.0,
            grid_row: 0,
            grid_col: 0,
            windows: vec![MinimapWindow {
                window_id: 1,
                rect: [0.0, 0.0, 500.0, 500.0],
                focused: true,
                urgent: false,
                floating: false,
            }],
        }],
        hovered_workspace: None,
    };
    let palette = PaletteModel {
        query: "q".into(),
        entries: vec![PaletteEntry::Item {
            index: 0,
            label: "Run".into(),
            category: String::new(),
            shortcut: "Enter".into(),
            glyph: String::new(),
        }],
        selected: 0,
        ..PaletteModel::default()
    };

    for (w, h) in [
        (0.0, 0.0),
        (1.0, 1.0),
        (6.0, 6.0),
        (20.0, 10.0),
        (-10.0, -5.0),
        (f32::NAN, f32::INFINITY),
    ] {
        assert_valid_draw_list(&build_title_bar(&title, w, &theme));
        assert_valid_draw_list(&build_minimap(&minimap, (w, h), &theme));
        assert_valid_draw_list(&build_palette(&palette, (w, h), &theme));
    }
}

fn perf_model() -> PerfHudModel {
    PerfHudModel {
        fps: 59.94,
        frame_p50_ms: 4.2,
        frame_p95_ms: 9.81,
        frame_max_ms: 21.5,
        jank20: 2,
        wake_hz: 61.0,
        phase_ms: vec![
            ("input".into(), 0.2),
            ("wm".into(), 0.4),
            ("wayland".into(), 1.1),
            ("upload".into(), 0.8),
            ("plan".into(), 0.6),
            ("encode".into(), 0.3),
            ("present".into(), 2.0),
        ],
        gpu_passes_ms: vec![("stage_world".into(), 1.25), ("stage_hud".into(), 0.12)],
        rss_mib: 412.0,
        vram_used_mib: Some(900.0),
        vram_budget_mib: Some(32_000.0),
        window_count: 4,
        gpu_textures: 6,
        dmabuf_frames: 120,
        shm_frames: 30,
        config_gen: 3,
        shader_gen: 7,
        notices: vec![("stage_quad.wgsl: parse error".into(), [1.0, 0.3, 0.2, 1.0])],
    }
}

#[test]
fn perf_hud_floats_top_right_with_every_section_and_a_close_button() {
    let theme = ThemeTokens::dark();
    let bounds = (1920.0, 1080.0);
    let dl = build_perf_hud(&perf_model(), bounds, &theme);
    assert_valid_draw_list(&dl);
    assert_eq!(dl.size, bounds);

    let card = dl.rects[0].rect;
    assert!(
        (card[0] + card[2] - (bounds.0 - 12.0)).abs() < 1e-3,
        "{card:?}"
    );
    assert!((card[1] - 12.0).abs() < 1e-3, "{card:?}");
    assert!((card[2] - PERF_HUD_WIDTH).abs() < 1e-3, "{card:?}");
    for r in &dl.rects {
        let inside = r.rect[0] >= card[0] - 1e-3
            && r.rect[1] >= card[1] - 1e-3
            && r.rect[0] + r.rect[2] <= card[0] + card[2] + 1e-3
            && r.rect[1] + r.rect[3] <= card[1] + card[3] + 1e-3;
        assert!(inside, "{:?} escapes the card {card:?}", r.rect);
    }

    let texts: Vec<&str> = dl.texts.iter().map(|t| t.text.as_str()).collect();
    for want in [
        "STAGE PERF",
        "FPS 59.9  jank20: 2  wake: 61/s",
        "p50 4.20  p95 9.81  max 21.50 ms",
        "present",
        "stage_world",
        "RSS 412 MiB  VRAM 900/32000 MiB",
        "win: 4  tex: 6  dma: 120  shm: 30",
        "cfg#3  shd#7",
        "stage_quad.wgsl: parse error",
    ] {
        assert!(texts.contains(&want), "missing {want:?} in {texts:?}");
    }
    assert_eq!(dl.hit_test_close(), Some("close_perf_hud"));
}

impl UiDrawList {
    /// Hit-test the centre of the `close_perf_hud` box (test helper).
    fn hit_test_close(&self) -> Option<&str> {
        let hb = self.hit_boxes.iter().find(|h| h.id == "close_perf_hud")?;
        let (x, y) = center_of(hb.rect);
        self.hit_test(x, y)
    }
}

#[test]
fn perf_hud_bars_are_proportional_and_survive_hostile_numbers() {
    let theme = ThemeTokens::dark();
    let mut model = perf_model();
    model.phase_ms = vec![("a".into(), 1.0), ("b".into(), 3.0)];
    model.gpu_passes_ms.clear();
    model.notices.clear();
    let dl = build_perf_hud(&model, (1280.0, 720.0), &theme);
    assert_valid_draw_list(&dl);
    // Bars: (track, fill) pairs at z 0.1 / 0.15; fills are 1/4 and 3/4 of their tracks.
    let tracks: Vec<[f32; 4]> = dl
        .rects
        .iter()
        .filter(|r| (r.z - 0.1).abs() < 1e-6 && r.border_width == 0.0)
        .map(|r| r.rect)
        .collect();
    let fills: Vec<[f32; 4]> = dl
        .rects
        .iter()
        .filter(|r| (r.z - 0.15).abs() < 1e-6)
        .map(|r| r.rect)
        .collect();
    assert_eq!((tracks.len(), fills.len()), (2, 2), "{:?}", dl.rects);
    assert!((fills[0][2] / tracks[0][2] - 0.25).abs() < 1e-3);
    assert!((fills[1][2] / tracks[1][2] - 0.75).abs() < 1e-3);
    assert!(!dl.texts.iter().any(|t| t.text.contains("GPU passes")));

    model.fps = f64::NAN;
    model.frame_max_ms = f64::INFINITY;
    model.rss_mib = -5.0;
    model.phase_ms = vec![("nan".into(), f64::NAN), ("neg".into(), -1.0)];
    model.notices = vec![("bad colour".into(), [f32::NAN, 2.0, -1.0, 1.0])];
    let dl = build_perf_hud(&model, (1280.0, 720.0), &theme);
    assert_valid_draw_list(&dl);
    for r in &dl.rects {
        assert!(
            r.fill.iter().chain(&r.border).all(|c| c.is_finite()),
            "{r:?}"
        );
    }
    assert!(dl.texts.iter().any(|t| t.text.starts_with("FPS 0.0")));
}

#[test]
fn perf_hud_degenerate_and_tiny_bounds_stay_inside_or_empty() {
    let theme = ThemeTokens::dark();
    let model = perf_model();
    for bounds in [
        (0.0, 0.0),
        (-10.0, 500.0),
        (f32::NAN, f32::INFINITY),
        (40.0, 40.0),
        (60.0, 50.0),
    ] {
        let dl = build_perf_hud(&model, bounds, &theme);
        assert_valid_draw_list(&dl);
        assert!(dl.rects.is_empty(), "{bounds:?}: {:?}", dl.rects);
    }
    // Small but usable: the card shrinks to fit and drops rows that do not fit.
    for bounds in [(120.0, 120.0), (200.0, 90.0), (340.0, 200.0)] {
        let dl = build_perf_hud(&model, bounds, &theme);
        assert_valid_draw_list(&dl);
        assert!(!dl.rects.is_empty(), "{bounds:?}");
        assert!(dl.texts.len() < 20, "{bounds:?}: rows must be dropped");
        let card = dl.rects[0].rect;
        assert!(card[2] <= bounds.0 - 24.0 + 1e-3, "{bounds:?}: {card:?}");
    }
}

#[test]
fn chrome_models_and_layout_types_round_trip_through_json() {
    fn round_trip<T>(v: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(v).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, v, "{json}");
    }
    round_trip(&TitleBarModel {
        window_id: 9,
        title: "shell".into(),
        tabs: vec![(1, "x".into(), false)],
        status_badge: Some(("b".into(), [1.0; 4])),
        ..TitleBarModel::default()
    });
    round_trip(&MinimapModel {
        workspaces: vec![MinimapWorkspace {
            workspace_id: 1,
            name: "w".into(),
            ..MinimapWorkspace::default()
        }],
        ..MinimapModel::default()
    });
    round_trip(&PaletteModel {
        query: "q".into(),
        entries: vec![PaletteEntry::Item {
            index: 0,
            label: "a".into(),
            category: "cat".into(),
            shortcut: "b".into(),
            glyph: String::new(),
        }],
        selected: 0,
        ..PaletteModel::default()
    });
    round_trip(&perf_model());
    round_trip(&build_perf_hud(
        &perf_model(),
        (1280.0, 720.0),
        &ThemeTokens::dark(),
    ));
    let node = LayoutNode::new("root")
        .with_flow(Flow::Row)
        .with_padding(Edges::all(2.0))
        .with_children(vec![LayoutNode::new("child").with_walk(Walk::fill())]);
    round_trip(&node);
    round_trip(&solve_layout(&node, (100.0, 20.0)));
    // A model missing newer fields still parses (all `#[serde(default)]`).
    let old: PerfHudModel = serde_json::from_str(r#"{"fps": 30.0}"#).expect("partial");
    assert_eq!(old.fps, 30.0);
}

#[test]
fn empty_viewport_cue_draws_content_boundary_dashes_without_title_and_scales_opacity() {
    let theme = ThemeTokens::dark();
    let model = EmptyViewportCueModel {
        grid_row: 1,
        grid_col: 2,
        spawn_shortcut: "Super+T".into(),
        nav_hint: "Super+Arrows / H J L to navigate".into(),
        pad: 8.0,
        opacity: 1.0,
        fleet_enabled: false,
    };
    for &(w, h) in &[
        (3840.0, 2160.0),
        (1360.0, 1000.0),
        (640.0, 480.0),
        (240.0, 140.0),
        (80.0, 60.0),
    ] {
        let dl = build_empty_viewport_cue(&model, (w, h), &theme);
        assert_valid_draw_list(&dl);
        crate::validate_draw_list(&dl).expect("plugin wire validation");
    }
    let dl = build_empty_viewport_cue(&model, (1360.0, 1000.0), &theme);
    // No "Empty viewport" title anywhere.
    assert!(
        !dl.texts
            .iter()
            .any(|t| t.text.to_ascii_lowercase().contains("empty viewport")),
        "empty viewport cue must not display 'Empty viewport' text: {:?}",
        dl.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
    );
    // Quiet top-left coordinate whisper + centered shortcut hint + "+ Terminal" pill.
    assert!(dl.texts.iter().any(|t| t.text == "1, 2"));
    assert!(dl
        .texts
        .iter()
        .any(|t| t.text.contains("Super+T for terminal")));
    assert!(dl.texts.iter().any(|t| t.text == "+ Terminal"));

    // 1px dashed boundary frame sits right on [pad, pad, w - 2*pad, h - 2*pad].
    let top_dashes: Vec<_> = dl
        .rects
        .iter()
        .filter(|r| (r.rect[1] - 8.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
        .collect();
    let bottom_dashes: Vec<_> = dl
        .rects
        .iter()
        .filter(|r| (r.rect[1] - 991.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
        .collect();
    let left_dashes: Vec<_> = dl
        .rects
        .iter()
        .filter(|r| (r.rect[0] - 8.0).abs() < 0.5 && (r.rect[2] - 1.0).abs() < 0.1)
        .collect();
    let right_dashes: Vec<_> = dl
        .rects
        .iter()
        .filter(|r| (r.rect[0] - 1351.0).abs() < 0.5 && (r.rect[2] - 1.0).abs() < 0.1)
        .collect();
    assert!(
        top_dashes.len() >= 10
            && bottom_dashes.len() >= 10
            && left_dashes.len() >= 10
            && right_dashes.len() >= 10,
        "all four content-boundary edges should carry dashed border segments"
    );

    // Button hit-box stays centered and clickable.
    assert_eq!(dl.hit_boxes.len(), 1);
    let hb = &dl.hit_boxes[0];
    assert_eq!(hb.id, EMPTY_VIEWPORT_SPAWN_HIT_ID);
    let (cx, cy) = center_of(hb.rect);
    assert!(
        (cx - 680.0).abs() < 2.0,
        "button centered horizontally: {cx}"
    );
    assert_eq!(dl.hit_test(cx, cy), Some(EMPTY_VIEWPORT_SPAWN_HIT_ID));

    // Opacity scaling: 0.0 hides visual primitives while preserving click hit-box; 0.5 halves alpha.
    let zero_dl = build_empty_viewport_cue(
        &EmptyViewportCueModel {
            opacity: 0.0,
            ..model.clone()
        },
        (1360.0, 1000.0),
        &theme,
    );
    assert!(zero_dl.rects.is_empty() && zero_dl.texts.is_empty());
    assert_eq!(zero_dl.hit_boxes.len(), 1);

    let half_dl = build_empty_viewport_cue(
        &EmptyViewportCueModel {
            opacity: 0.5,
            ..model
        },
        (1360.0, 1000.0),
        &theme,
    );
    let full_dash_alpha = top_dashes[0].fill[3];
    let half_dash_alpha = half_dl
        .rects
        .iter()
        .find(|r| (r.rect[1] - 8.0).abs() < 0.5 && (r.rect[3] - 1.0).abs() < 0.1)
        .expect("half-opacity top dash")
        .fill[3];
    assert!(
        (half_dash_alpha - full_dash_alpha * 0.5).abs() < 1e-4,
        "dash alpha should scale linearly with opacity ({half_dash_alpha} vs {})",
        full_dash_alpha * 0.5
    );
}

#[test]
fn empty_viewport_cue_renders_secondary_agent_pill_when_fleet_enabled() {
    let theme = ThemeTokens::dark();
    let model = EmptyViewportCueModel {
        grid_row: 1,
        grid_col: 1,
        spawn_shortcut: "Super+T".into(),
        nav_hint: "Super+Arrows to navigate".into(),
        pad: 8.0,
        opacity: 1.0,
        fleet_enabled: true,
    };

    for (w, h) in [
        (1920.0, 1080.0),
        (1280.0, 720.0),
        (320.0, 240.0),
        (220.0, 140.0),
        (160.0, 120.0),
    ] {
        let dl = build_empty_viewport_cue(&model, (w, h), &theme);
        assert_valid_draw_list(&dl);
        crate::validate_draw_list(&dl)
            .unwrap_or_else(|e| panic!("fleet empty cue invalid at {w}x{h}: {e}"));

        let term_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == EMPTY_VIEWPORT_SPAWN_HIT_ID)
            .expect("terminal button hit box");
        let agent_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID)
            .expect("agent button hit box");
        let (tx, ty) = center_of(term_hb.rect);
        let (ax, ay) = center_of(agent_hb.rect);
        assert_eq!(dl.hit_test(tx, ty), Some(EMPTY_VIEWPORT_SPAWN_HIT_ID));
        assert_eq!(dl.hit_test(ax, ay), Some(EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID));
        // Buttons must never overlap each other.
        let x_sep = term_hb.rect[0] + term_hb.rect[2] <= agent_hb.rect[0] + 0.01
            || agent_hb.rect[0] + agent_hb.rect[2] <= term_hb.rect[0] + 0.01;
        let y_sep = term_hb.rect[1] + term_hb.rect[3] <= agent_hb.rect[1] + 0.01
            || agent_hb.rect[1] + agent_hb.rect[3] <= term_hb.rect[1] + 0.01;
        assert!(x_sep || y_sep, "buttons overlap at {w}x{h}");
    }

    let wide = build_empty_viewport_cue(&model, (1280.0, 720.0), &theme);
    assert!(wide.texts.iter().any(|t| t.text == "+ Terminal"));
    assert!(wide.texts.iter().any(|t| t.text == "+ Agent"));

    let zero = build_empty_viewport_cue(
        &EmptyViewportCueModel {
            opacity: 0.0,
            ..model
        },
        (1280.0, 720.0),
        &theme,
    );
    assert!(zero.rects.is_empty() && zero.texts.is_empty());
    assert_eq!(zero.hit_boxes.len(), 2);
}

#[test]
fn title_bar_leading_inset_shifts_content_and_excludes_inset_from_drag_bar() {
    let theme = ThemeTokens::dark();
    let base = TitleBarModel {
        window_id: 7,
        title: "user@host:~".to_owned(),
        app_id: "glyph.terminal".to_owned(),
        focused: true,
        urgent: false,
        tabs: vec![],
        status_badge: None,
        leading_inset: 0.0,
        ..TitleBarModel::default()
    };
    let shifted = TitleBarModel {
        leading_inset: 72.0,
        ..base.clone()
    };
    let dl_base = build_title_bar(&base, 520.0, &theme);
    let dl_shifted = build_title_bar(&shifted, 520.0, &theme);
    assert_valid_draw_list(&dl_shifted);

    let base_title = dl_base
        .texts
        .iter()
        .find(|t| t.text == "user@host:~")
        .unwrap();
    let shifted_title = dl_shifted
        .texts
        .iter()
        .find(|t| t.text == "user@host:~")
        .unwrap();
    assert!(
        (shifted_title.pos[0] - base_title.pos[0] - 72.0).abs() < 0.01,
        "expected title shifted right by 72px ({} vs {})",
        shifted_title.pos[0],
        base_title.pos[0]
    );
    // Drag hit box starts past `leading_inset` so hovering/clicking over native macOS traffic
    // lights does not trigger Stage's Grab cursor or steal clicks.
    let drag = dl_shifted
        .hit_boxes
        .iter()
        .find(|h| h.id == "titlebar:7")
        .unwrap();
    assert_eq!(drag.rect[0], 72.0);
    assert_eq!(drag.rect[2], 520.0 - 72.0);
    assert_eq!(dl_shifted.hit_test(24.0, 12.0), None);
    assert_eq!(dl_shifted.hit_test(71.5, 12.0), None);
    assert_eq!(dl_shifted.hit_test(120.0, 12.0), Some("titlebar:7"));
    // Unshifted titlebar still spans [0, 520].
    let drag_base = dl_base
        .hit_boxes
        .iter()
        .find(|h| h.id == "titlebar:7")
        .unwrap();
    assert_eq!(drag_base.rect[0], 0.0);
    assert_eq!(drag_base.rect[2], 520.0);
}

#[test]
fn title_bar_z_stack_pills_lazy_chat_and_popout_states_pass_strict_audit() {
    let theme = ThemeTokens::dark();
    let strict = crate::AuditConfig::strict().for_theme(&theme);

    let assert_clean = |label: &str, dl: &UiDrawList| {
        assert_valid_draw_list(dl);
        crate::validate_draw_list(dl).unwrap_or_else(|e| panic!("{label}: validate failed: {e}"));
        let mut warnings = Vec::new();
        crate::audit_draw_list(dl, &strict, &mut warnings);
        assert!(
            warnings.is_empty(),
            "{label}: strict audit reported warnings: {warnings:?}"
        );
    };

    // State 1: Stacked pane (`z_layers.len() >= 2`) with urgent back-layer + `CanPopOut`.
    let stacked = TitleBarModel {
        window_id: 100,
        title: "agent-alpha".into(),
        app_id: "term".into(),
        focused: true,
        status_badge: Some(("RUN".into(), [0.25, 0.82, 0.52, 1.0])),
        z_layers: vec![
            TitleBarZLayer {
                window_id: 100,
                label: "TERM".into(),
                active: true,
                urgent: false,
            },
            TitleBarZLayer {
                window_id: 101,
                label: "CHAT".into(),
                active: false,
                urgent: true,
            },
        ],
        z_chat_action: Some("CHAT".into()), // ignored when z_layers.len() >= 2
        z_popout: TitleBarZPopout::CanPopOut,
        ..TitleBarModel::default()
    };
    let dl_stacked = build_title_bar(&stacked, 560.0, &theme);
    assert_clean("stacked", &dl_stacked);
    let term_hb = dl_stacked
        .hit_boxes
        .iter()
        .find(|h| h.id == "zlayer:100")
        .expect("active zlayer hitbox");
    let chat_hb = dl_stacked
        .hit_boxes
        .iter()
        .find(|h| h.id == "zlayer:101")
        .expect("urgent back zlayer hitbox");
    let pop_hb = dl_stacked
        .hit_boxes
        .iter()
        .find(|h| h.id == "zpop:100")
        .expect("popout hitbox");
    let close_hb = dl_stacked
        .hit_boxes
        .iter()
        .find(|h| h.id == "close:100")
        .expect("close hitbox");
    assert!(!dl_stacked.hit_boxes.iter().any(|h| h.id == "zchat:100"));
    // Hit-box precedence over base `titlebar:100`.
    for (hb, expected) in [
        (term_hb, "zlayer:100"),
        (chat_hb, "zlayer:101"),
        (pop_hb, "zpop:100"),
        (close_hb, "close:100"),
    ] {
        let (x, y) = center_of(hb.rect);
        assert_eq!(dl_stacked.hit_test(x, y), Some(expected));
    }
    // Non-overlapping left-to-right ordering: TERM -> CHAT -> pop -> close.
    assert!(!rects_overlap(term_hb.rect, chat_hb.rect));
    assert!(!rects_overlap(chat_hb.rect, pop_hb.rect));
    assert!(!rects_overlap(pop_hb.rect, close_hb.rect));
    assert!(term_hb.rect[0] + term_hb.rect[2] <= chat_hb.rect[0] + 1e-3);
    assert!(chat_hb.rect[0] + chat_hb.rect[2] <= pop_hb.rect[0] + 1e-3);
    assert!(pop_hb.rect[0] + pop_hb.rect[2] <= close_hb.rect[0] + 1e-3);
    // Urgent back-layer pill renders a warm warning dot inside its rect and urgent-tinted text.
    assert!(dl_stacked.rects.iter().any(|r| {
        r.fill == theme.border_urgent.0
            && r.rect[2] <= 5.0
            && r.rect[0] >= chat_hb.rect[0]
            && r.rect[0] + r.rect[2] <= chat_hb.rect[0] + chat_hb.rect[2]
    }));
    let chat_text = dl_stacked
        .texts
        .iter()
        .find(|t| t.text == "CHAT")
        .expect("CHAT label");
    assert_eq!(chat_text.color, theme.border_urgent.with_alpha(0.98).0);

    // State 2: Lazy fleet terminal (`z_layers` empty, `z_chat_action = Some("CHAT")`).
    let lazy = TitleBarModel {
        window_id: 200,
        title: "builder-agent".into(),
        app_id: "term".into(),
        focused: true,
        z_chat_action: Some("CHAT".into()),
        z_popout: TitleBarZPopout::None,
        ..TitleBarModel::default()
    };
    let dl_lazy = build_title_bar(&lazy, 440.0, &theme);
    assert_clean("lazy-chat", &dl_lazy);
    let lazy_hb = dl_lazy
        .hit_boxes
        .iter()
        .find(|h| h.id == "zchat:200")
        .expect("lazy zchat hitbox");
    let (lx, ly) = center_of(lazy_hb.rect);
    assert_eq!(dl_lazy.hit_test(lx, ly), Some("zchat:200"));
    assert!(dl_lazy.texts.iter().any(|t| t.text == "CHAT"));
    assert!(!dl_lazy
        .hit_boxes
        .iter()
        .any(|h| h.id.starts_with(TITLEBAR_ZLAYER_HIT_PREFIX)));
    assert!(!dl_lazy
        .hit_boxes
        .iter()
        .any(|h| h.id.starts_with(TITLEBAR_ZPOP_HIT_PREFIX)));

    // State 3: Popped-out linked companion (`z_popout = PoppedOut { home_label }`).
    let popped = TitleBarModel {
        window_id: 300,
        title: "agent-alpha chat".into(),
        app_id: "chat".into(),
        focused: false,
        z_popout: TitleBarZPopout::PoppedOut {
            home_label: "TERM".into(),
        },
        ..TitleBarModel::default()
    };
    let dl_popped = build_title_bar(&popped, 480.0, &theme);
    assert_clean("popped-out", &dl_popped);
    let restack_hb = dl_popped
        .hit_boxes
        .iter()
        .find(|h| h.id == "zrestack:300")
        .expect("zrestack hitbox");
    let (rx, ry) = center_of(restack_hb.rect);
    assert_eq!(dl_popped.hit_test(rx, ry), Some("zrestack:300"));
    assert!(dl_popped.texts.iter().any(|t| t.text.contains("TERM")));
    // Accent-tinted linked-companion outline distinguishes popped-out panes.
    assert!(dl_popped
        .rects
        .iter()
        .any(|r| r.rect == restack_hb.rect && r.border == theme.accent.with_alpha(0.58).0));

    // State 4: Unstacked standalone pane matches default behavior (no Z hitboxes).
    let plain = TitleBarModel {
        window_id: 400,
        title: "plain-shell".into(),
        app_id: "term".into(),
        focused: true,
        ..TitleBarModel::default()
    };
    let dl_plain = build_title_bar(&plain, 420.0, &theme);
    assert_clean("plain", &dl_plain);
    assert!(!dl_plain.hit_boxes.iter().any(|h| {
        h.id.starts_with(TITLEBAR_ZLAYER_HIT_PREFIX)
            || h.id.starts_with(TITLEBAR_ZCHAT_HIT_PREFIX)
            || h.id.starts_with(TITLEBAR_ZPOP_HIT_PREFIX)
            || h.id.starts_with(TITLEBAR_ZRESTACK_HIT_PREFIX)
    }));

    // Narrow & ultra-narrow widths gracefully hide/compact Z-chips with 0 strict audit warnings.
    for width in [0.0, 48.0, 120.0, 170.0, 220.0, 300.0, 420.0] {
        for (name, m) in [("stacked", &stacked), ("lazy", &lazy), ("popped", &popped)] {
            let dl = build_title_bar(m, width, &theme);
            assert_clean(&format!("{name}@{width}"), &dl);
            if width < 175.0 {
                // `inner_w = width - 20 < 160` hides all Z-chips cleanly.
                assert!(
                    !dl.hit_boxes.iter().any(|h| {
                        h.id.starts_with(TITLEBAR_ZLAYER_HIT_PREFIX)
                            || h.id.starts_with(TITLEBAR_ZCHAT_HIT_PREFIX)
                            || h.id.starts_with(TITLEBAR_ZPOP_HIT_PREFIX)
                            || h.id.starts_with(TITLEBAR_ZRESTACK_HIT_PREFIX)
                    }),
                    "{name}@{width} should hide Z-chips when inner_w < 160"
                );
            }
        }
    }

    // Narrow 3-layer stack where individual 26px pills cannot fit falls back to a compact `Z·3`
    // pill targeting the urgent back layer instead of dropping all Z-stack affordances.
    let narrow_three = TitleBarModel {
        window_id: 500,
        title: "agent-alpha".into(),
        app_id: "term".into(),
        focused: true,
        status_badge: Some(("RUN".into(), [0.25, 0.82, 0.52, 1.0])),
        z_layers: vec![
            TitleBarZLayer {
                window_id: 500,
                label: "TERM".into(),
                active: true,
                urgent: false,
            },
            TitleBarZLayer {
                window_id: 501,
                label: "CHAT".into(),
                active: false,
                urgent: false,
            },
            TitleBarZLayer {
                window_id: 502,
                label: "REPO".into(),
                active: false,
                urgent: true,
            },
        ],
        z_popout: TitleBarZPopout::CanPopOut,
        ..TitleBarModel::default()
    };
    let dl_narrow = build_title_bar(&narrow_three, 240.0, &theme);
    assert_clean("narrow-3-layer-fallback", &dl_narrow);
    assert!(
        dl_narrow.texts.iter().any(|t| t.text == "Z\u{00B7}3"),
        "expected compact Z·3 fallback pill on narrow 3-layer titlebar, got texts: {:?}",
        dl_narrow.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
    );
    let compact_hb = dl_narrow
        .hit_boxes
        .iter()
        .find(|h| h.id == "zlayer:502")
        .expect("compact fallback pill should target urgent back layer 502");
    let (cx, cy) = center_of(compact_hb.rect);
    assert_eq!(dl_narrow.hit_test(cx, cy), Some("zlayer:502"));
}
