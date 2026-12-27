use super::*;
use crate::plugin_wire::validate_draw_list;

fn center_of(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
}

fn all_rects(dl: &UiDrawList) -> impl Iterator<Item = &UiRect> {
    dl.rects
        .iter()
        .chain(dl.clips.iter().flat_map(|c| c.rects.iter()))
}

fn all_texts(dl: &UiDrawList) -> impl Iterator<Item = &UiText> {
    dl.texts
        .iter()
        .chain(dl.clips.iter().flat_map(|c| c.texts.iter()))
}

fn sample_model(side: DockSide) -> DockSidebarModel {
    DockSidebarModel {
        side,
        output_name: "DP-1".into(),
        workspaces: vec![
            (1, "main".into(), true, false),
            (2, "code".into(), false, false),
            (3, "alert".into(), false, true),
        ],
        focused_title: "shell — glyph3d-rs".into(),
        projection_label: "Ortho 2D".into(),
        overview: false,
        fit_all_overview: false,
        minimap_visible: true,
        settings_open: false,
        window_count: 4,
        notice: Some(("SHD ERR".into(), [0.96, 0.34, 0.28, 1.0])),
        surfaces: vec![
            DockSurfaceEntry {
                window_id: 10,
                workspace_id: 1,
                workspace_name: "main".into(),
                on_active_workspace: true,
                title: "shell".into(),
                kind_badge: "TERM".into(),
                focused: true,
                urgent: false,
                floating: false,
                inactive_tab: false,
                status_badge: Some(("RUN".into(), [0.2, 0.8, 0.5, 1.0])),
                kill_armed_progress: 0.0,
                reveal: None,
            },
            DockSurfaceEntry {
                window_id: 11,
                workspace_id: 1,
                workspace_name: "main".into(),
                on_active_workspace: true,
                title: "glyph3d-rs".into(),
                kind_badge: "REPO".into(),
                focused: false,
                urgent: false,
                floating: false,
                inactive_tab: true,
                status_badge: None,
                kill_armed_progress: 0.0,
                reveal: None,
            },
            DockSurfaceEntry {
                window_id: 12,
                workspace_id: 2,
                workspace_name: "code".into(),
                on_active_workspace: false,
                title: "firefox".into(),
                kind_badge: "APP".into(),
                focused: false,
                urgent: true,
                floating: true,
                inactive_tab: false,
                status_badge: None,
                kill_armed_progress: 0.0,
                reveal: None,
            },
        ],
        surface_scroll_px: 0.0,
        hidden_terminals: Vec::new(),
        hidden_scroll_px: 0.0,
        moving: false,
        resizing: false,
        ..DockSidebarModel::default()
    }
}

#[test]
fn dock_sidebar_left_and_right_pass_validation_and_expose_all_hit_boxes() {
    let theme = ThemeTokens::dark();
    for side in [DockSide::Left, DockSide::Right] {
        // Default (`Cards`) shows `dock:close` only on focused/hovered rows; `Classic` shows all.
        let model = sample_model(side);
        assert_eq!(model.row_style, DockRowStyle::Cards);
        let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);
        validate_draw_list(&dl).expect("cards dock draw list valid");

        let expected_cards = [
            "dock:drag_move",
            "dock:flip_side",
            "dock:toggle_collapse",
            "dock:tab:workspace",
            "dock:tab:apps",
            "ws:1",
            "ws:2",
            "ws:3",
            "dock:spawn_terminal",
            "dock:toggle_palette",
            "dock:toggle_settings",
            "dock:surface_list",
            "dock:win:10",
            "dock:close:10",
            "dock:win:11",
            "dock:win:12",
            "dock:resize_edge",
        ];
        for id in expected_cards {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing hit box {id} for {side:?}"));
            let (cx, cy) = center_of(hb.rect);
            if id != "dock:drag_move" && id != "dock:surface_list" && !id.starts_with("dock:win:") {
                assert_eq!(
                    dl.hit_test(cx, cy),
                    Some(id),
                    "button {id} shadowed on {side:?}"
                );
            }
        }
        assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:close:11"));
        assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:close:12"));

        // Hovering unfocused window 11 reveals its `×` without shifting others.
        let mut hovered = model.clone();
        hovered.hovered = Some("dock:win:11".into());
        let dl_hov = build_dock_sidebar(&hovered, (240.0, 900.0), &theme);
        assert!(dl_hov.hit_boxes.iter().any(|h| h.id == "dock:close:11"));
        assert!(!dl_hov.hit_boxes.iter().any(|h| h.id == "dock:close:12"));

        // Classic exposes close buttons on every window row.
        let mut classic = model.clone();
        classic.row_style = DockRowStyle::Classic;
        let dl_classic = build_dock_sidebar(&classic, (240.0, 900.0), &theme);
        validate_draw_list(&dl_classic).expect("classic dock draw list valid");
        for id in ["dock:close:10", "dock:close:11", "dock:close:12"] {
            assert!(dl_classic.hit_boxes.iter().any(|h| h.id == id));
        }

        // Clicking left side of a surface row hits `dock:win:10`, while close button hits `dock:close:10`.
        let row = dl.hit_boxes.iter().find(|h| h.id == "dock:win:10").unwrap();
        assert_eq!(
            dl.hit_test(row.rect[0] + 12.0, row.rect[1] + row.rect[3] * 0.5),
            Some("dock:win:10")
        );
        let close = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:close:10")
            .unwrap();
        let (ccx, ccy) = center_of(close.rect);
        assert_eq!(dl.hit_test(ccx, ccy), Some("dock:close:10"));

        // Resize edge sits on the inner edge of the dock.
        let edge = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:resize_edge")
            .unwrap();
        match side {
            DockSide::Left => {
                assert!((edge.rect[0] + edge.rect[2] - 240.0).abs() < 1e-3);
            }
            DockSide::Right => {
                assert!(edge.rect[0].abs() < 1e-3);
            }
        }
    }
}

#[test]
fn dock_sidebar_scroll_slicing_keeps_visible_window_in_bounds() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.surfaces = (0..25)
        .map(|i| DockSurfaceEntry {
            window_id: 100 + i,
            workspace_id: 1,
            workspace_name: "main".into(),
            on_active_workspace: true,
            title: format!("Terminal {i}"),
            kind_badge: "TERM".into(),
            focused: i == 20,
            urgent: false,
            floating: false,
            inactive_tab: false,
            status_badge: None,
            kill_armed_progress: 0.0,
            reveal: None,
        })
        .collect();
    model.surface_scroll_px = 99999.0; // Overshoot must clamp cleanly to bottom.

    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 520.0), &theme);
    validate_draw_list(&dl).expect("scrolled dock valid");
    assert!(bounds.open_surfaces.max_scroll_px() > 0.0);
    assert_eq!(dl.clips.len(), 1, "expected UiClipRegion for surface list");
    // Slim scrollbar emitted outside clip region; clean total count ("25"), no range label.
    assert!(dl
        .rects
        .iter()
        .any(|r| (r.rect[2] - crate::scroll::SCROLLBAR_WIDTH_PX).abs() < 0.05));
    assert!(dl.texts.iter().any(|t| t.text == "25"));

    // Final surface (window 124) must be visible, total visible rows < 25, and all hit boxes
    // stay strictly inside the list clip viewport.
    let vp = dl.clips[0].rect;
    let win_hits: Vec<&UiHitBox> = dl
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("dock:win:"))
        .collect();
    assert!(!win_hits.is_empty() && win_hits.len() < 25);
    assert_eq!(win_hits.last().map(|h| h.id.as_str()), Some("dock:win:124"));
    for hb in &win_hits {
        assert!(
            hb.rect[1] >= vp[1] - 0.01 && hb.rect[1] + hb.rect[3] <= vp[1] + vp[3] + 0.01,
            "hit box {} {:?} escaped viewport {:?}",
            hb.id,
            hb.rect,
            vp
        );
    }
}

#[test]
fn collapsed_tab_passes_validation_and_rounds_inner_corners() {
    let theme = ThemeTokens::dark();
    for (side, expected_corners, expected_glyph) in
        [(DockSide::Left, 2 | 4, ">"), (DockSide::Right, 1 | 8, "<")]
    {
        let dl = build_dock_collapsed_tab(side, false, DOCK_COLLAPSED_TAB_SIZE, &theme);
        validate_draw_list(&dl).expect("collapsed tab valid");
        assert_eq!(dl.rects[0].corners, expected_corners);
        assert!(dl.texts.iter().any(|t| t.text == expected_glyph));
        assert_eq!(dl.hit_test(11.0, 28.0), Some("dock:toggle_collapse"));

        let urgent = build_dock_collapsed_tab(side, true, DOCK_COLLAPSED_TAB_SIZE, &theme);
        validate_draw_list(&urgent).expect("urgent collapsed tab valid");
        assert_eq!(urgent.rects[0].border, theme.border_urgent.0);
    }
}

#[test]
fn degenerate_dock_sizes_never_produce_invalid_draw_lists() {
    let theme = ThemeTokens::dark();
    let model = sample_model(DockSide::Left);
    for (w, h) in [
        (0.0, 0.0),
        (1.0, 1.0),
        (40.0, 40.0),
        (180.0, 200.0),
        (480.0, 1200.0),
        (f32::NAN, 600.0),
        (-10.0, 400.0),
    ] {
        let dl = build_dock_sidebar(&model, (w, h), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("failed at ({w}, {h}): {e}"));
        let tab = build_dock_collapsed_tab(DockSide::Right, false, (w, h), &theme);
        validate_draw_list(&tab).unwrap_or_else(|e| panic!("tab failed at ({w}, {h}): {e}"));
    }
}

#[test]
fn dock_side_helpers_round_trip() {
    assert_eq!(DockSide::Left.flipped(), DockSide::Right);
    assert_eq!(DockSide::Right.flipped(), DockSide::Left);
    assert_eq!(DockSide::parse("left"), Some(DockSide::Left));
    assert_eq!(DockSide::parse("RIGHT"), Some(DockSide::Right));
    assert_eq!(DockSide::parse("top"), None);
    assert_eq!(DockSide::Left.as_str(), "left");
    assert_eq!(DockSide::Right.as_str(), "right");
}

#[test]
fn dock_sidebar_states_reflect_settings_open_moving_resizing_and_auto_hides_empty_surfaces() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Right);
    model.settings_open = true;
    model.moving = true;
    model.resizing = true;
    model.surfaces.clear();
    model.window_count = 0;

    let dl = build_dock_sidebar(&model, (240.0, 720.0), &theme);
    validate_draw_list(&dl).expect("all visual state toggles valid");
    assert!(dl.texts.iter().any(|t| t.text == "Settings"));
    assert!(dl.texts.iter().any(|t| t.text == "MOVE L / R"));
    // Empty `surfaces` auto-hides the `OTHER WINDOWS` section completely.
    assert!(!dl.texts.iter().any(|t| t.text == "OTHER WINDOWS"));
    assert!(!dl.texts.iter().any(|t| t.text == "No other windows"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:surface_list"));
    assert!(dl.rects.iter().any(|r| r.fill == theme.accent.0));
    // Old 3-row CONTROLS buttons are removed from the streamlined workspace tab.
    assert!(!dl.texts.iter().any(|t| t.text == "CONTROLS"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id == "toggle_projection"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:toggle_minimap"));
}

#[test]
fn single_char_workspace_pill_centers_text_and_reports_exact_surface_capacity() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.workspaces = vec![(1, "1".into(), true, false), (2, "2".into(), false, false)];
    model.surfaces = (0..15)
        .map(|i| DockSurfaceEntry {
            window_id: 200 + i,
            workspace_id: 1,
            workspace_name: "1".into(),
            on_active_workspace: true,
            title: format!("win-{i}"),
            kind_badge: "TERM".into(),
            ..DockSurfaceEntry::default()
        })
        .collect();

    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 560.0), &theme);
    validate_draw_list(&dl).expect("valid dock");
    let rendered_rows = dl
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("dock:win:"))
        .count();
    assert!(bounds.open_surfaces.viewport_height > 0.0);
    assert!(bounds.open_surfaces.content_height > bounds.open_surfaces.viewport_height);
    assert!(rendered_rows > 0 && rendered_rows < 15);

    // Single-char workspace pill label `"1"` is centered horizontally inside its pill.
    let pill = dl.hit_boxes.iter().find(|h| h.id == "ws:1").unwrap();
    let txt = dl.texts.iter().find(|t| t.text == "1").unwrap();
    let pill_center = pill.rect[0] + pill.rect[2] * 0.5;
    let est_w = theme.text_width("1", txt.font_px);
    let text_center = txt.pos[0] + est_w * 0.5;
    assert!(
        (pill_center - text_center).abs() < 1.0,
        "pill center {pill_center} vs text center {text_center}"
    );
}

#[test]
fn dock_hidden_section_and_armed_kill_rows_validate_and_preserve_hit_precedence() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.surfaces[0].kill_armed_progress = 0.72;
    model.hidden_terminals = (0..6)
        .map(|i| DockHiddenTerminalEntry {
            termd_id: format!("stage-99-{i}"),
            title: format!("worker-{i}"),
            subtitle: format!("~/dev/proj-{i}"),
            status_badge: (i == 0).then(|| ("WAIT".into(), [0.95, 0.75, 0.2, 1.0])),
            kill_armed_progress: if i == 1 { 0.55 } else { 0.0 },
            open: i == 0 || i == 2,
            new: i == 3,
            group: (i == 0).then_some(false),
            window: None,
            ..DockHiddenTerminalEntry::default()
        })
        .collect();

    for (w, h) in [
        (240.0, 900.0),
        (180.0, 600.0),
        (180.0, 200.0),
        (480.0, 1200.0),
    ] {
        let (dl, _bounds) = build_dock_sidebar_with_bounds(&model, (w, h), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("hidden dock failed ({w}x{h}): {e}"));
    }

    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 900.0), &theme);
    assert!(bounds.open_surfaces.viewport_height >= bounds.open_surfaces.content_height);
    assert!(bounds.hidden_terminals.viewport_height >= bounds.hidden_terminals.content_height);
    assert!(all_texts(&dl).any(|t| t.text == "GROUPS"));
    assert!(dl.hit_boxes.iter().any(|h| h.id == "dock:group:stage-99-0"));
    assert!(dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:stop_group:stage-99-0"));
    // A group that isn't running has nothing to stop.
    let mut stopped = model.clone();
    stopped.hidden_terminals[0].open = false;
    let (quiet, _) = build_dock_sidebar_with_bounds(&stopped, (240.0, 900.0), &theme);
    assert!(!quiet
        .hit_boxes
        .iter()
        .any(|h| h.id.starts_with("dock:stop_group:")));
    assert!(all_texts(&dl).any(|t| t.text == "KILL"));
    assert!(dl.hit_boxes.iter().any(|h| h.id == "dock:hidden_list"));

    // Clicking left side of hidden row hits `dock:attach:<id>`, while kill button wins on right.
    let row = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:attach:stage-99-1")
        .expect("attach hit box");
    assert_eq!(
        dl.hit_test(row.rect[0] + 14.0, row.rect[1] + row.rect[3] * 0.5),
        Some("dock:attach:stage-99-1")
    );
    let kill_btn = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:kill_hidden:stage-99-1")
        .expect("kill hidden hit box");
    let (kx, ky) = center_of(kill_btn.rect);
    assert_eq!(dl.hit_test(kx, ky), Some("dock:kill_hidden:stage-99-1"));
}

/// A group called `name` and `terminals` of its terminals, as rows of the `GROUPS` list.
fn group_rows(name: &str, terminals: usize) -> Vec<DockHiddenTerminalEntry> {
    let header = DockHiddenTerminalEntry {
        termd_id: name.into(),
        title: name.into(),
        subtitle: terminals.to_string(),
        open: true,
        group: Some(false),
        ..DockHiddenTerminalEntry::default()
    };
    let terminal = |i| DockHiddenTerminalEntry {
        termd_id: format!("{name}/{i}"),
        title: format!("{name}-{i}"),
        ..DockHiddenTerminalEntry::default()
    };
    std::iter::once(header)
        .chain((0..terminals).map(terminal))
        .collect()
}

#[test]
fn groups_header_renders_sort_and_hidden_toggle_pills_and_auto_hides_empty_other_windows() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.surfaces.clear();
    model.hidden_terminals = group_rows("default", 3);
    model.hidden_terminal_count = 4;
    model.show_hidden_terminals = false;
    model.group_sort_label = String::new(); // empty defaults to "Host"

    let (dl_off, bounds_no_win) = build_dock_sidebar_with_bounds(&model, (240.0, 720.0), &theme);
    validate_draw_list(&dl_off).expect("groups header (hidden off) valid");
    assert_eq!(bounds_no_win.open_surfaces.viewport_height, 0.0);
    assert!(!dl_off.texts.iter().any(|t| t.text == "OTHER WINDOWS"));
    assert!(!dl_off.hit_boxes.iter().any(|h| h.id == "dock:surface_list"));
    assert!(dl_off.texts.iter().any(|t| t.text == "GROUPS"));
    assert!(dl_off.texts.iter().any(|t| t.text == "Host"));
    assert!(dl_off.texts.iter().any(|t| t.text == "Hidden 4"));
    assert!(
        !dl_off
            .hit_boxes
            .iter()
            .any(|h| h.id == "dock:cycle_row_style"),
        "GROUPS header must not expose a row-style cycle pill"
    );

    // Both header pills are clickable and non-overlapping (`Host` < `Hidden 4`).
    let sort_hb = dl_off
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:cycle_group_sort")
        .expect("sort cycle hit box");
    let hidden_hb = dl_off
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:toggle_hidden_terminals")
        .expect("hidden toggle hit box");
    assert!(
        sort_hb.rect[0] + sort_hb.rect[2] < hidden_hb.rect[0],
        "sort pill must sit left of hidden toggle pill"
    );
    let (sx, sy) = center_of(sort_hb.rect);
    let (hx, hy) = center_of(hidden_hb.rect);
    assert_eq!(dl_off.hit_test(sx, sy), Some("dock:cycle_group_sort"));
    assert_eq!(
        dl_off.hit_test(hx, hy),
        Some("dock:toggle_hidden_terminals")
    );

    // Deactivated Hidden pill uses quiet muted fill and no left accent pip.
    let off_rect = dl_off
        .rects
        .iter()
        .find(|r| r.rect == hidden_hb.rect)
        .expect("hidden off pill rect");
    assert_eq!(off_rect.fill[..3], theme.bg_panel.0[..3]);

    // Activated Hidden pill switches to soft accent fill + left accent pip; sort pill shows "Active".
    model.show_hidden_terminals = true;
    model.group_sort_label = "Active".into();
    let dl_on = build_dock_sidebar(&model, (240.0, 720.0), &theme);
    validate_draw_list(&dl_on).expect("groups header (hidden on) valid");
    assert!(dl_on.texts.iter().any(|t| t.text == "Active"));
    let on_sort_hb = dl_on
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:cycle_group_sort")
        .unwrap();
    let on_hb = dl_on
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:toggle_hidden_terminals")
        .unwrap();
    // Both pills hold rock-steady horizontal geometry across Hidden toggle and Host/Active/Name
    // sort cycles (at standard and narrow dock widths) so clicks never shift a neighbor pill.
    for width in [180.0_f32, 240.0, 352.0] {
        let mut probe = model.clone();
        probe.show_hidden_terminals = false;
        probe.group_sort_label = "Host".into();
        let base = build_dock_sidebar(&probe, (width, 720.0), &theme);
        let base_sort = base
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:cycle_group_sort")
            .expect("base sort pill")
            .rect;
        let base_hidden = base
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:toggle_hidden_terminals")
            .expect("base hidden pill")
            .rect;
        for (shown, sort_lbl) in [
            (true, "Host"),
            (false, "Active"),
            (true, "Active"),
            (false, "Name"),
            (true, "Name"),
        ] {
            probe.show_hidden_terminals = shown;
            probe.group_sort_label = sort_lbl.into();
            let dl = build_dock_sidebar(&probe, (width, 720.0), &theme);
            let s = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == "dock:cycle_group_sort")
                .expect("sort pill")
                .rect;
            let h = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == "dock:toggle_hidden_terminals")
                .expect("hidden pill")
                .rect;
            assert!(
                (s[0] - base_sort[0]).abs() < 0.01 && (s[2] - base_sort[2]).abs() < 0.01,
                "width {width} ({shown}, {sort_lbl}): sort pill shifted {base_sort:?} -> {s:?}"
            );
            assert!(
                (h[0] - base_hidden[0]).abs() < 0.01 && (h[2] - base_hidden[2]).abs() < 0.01,
                "width {width} ({shown}, {sort_lbl}): hidden pill shifted {base_hidden:?} -> {h:?}"
            );
        }
    }
    assert!((on_sort_hb.rect[0] - sort_hb.rect[0]).abs() < 0.01);
    assert!((on_hb.rect[0] - hidden_hb.rect[0]).abs() < 0.01);

    let on_rect = dl_on
        .rects
        .iter()
        .find(|r| r.rect == on_hb.rect)
        .expect("hidden on pill rect");
    assert_eq!(on_rect.fill[..3], theme.accent.0[..3]);
    assert!(
        dl_on.rects.iter().any(|r| {
            r.fill == theme.accent.0
                && (r.rect[2] - 2.0).abs() < 0.05
                && r.rect[0] >= on_hb.rect[0]
                && r.rect[0] <= on_hb.rect[0] + on_hb.rect[2]
                && r.rect[1] >= on_hb.rect[1]
                && r.rect[1] <= on_hb.rect[1] + on_hb.rect[3]
        }),
        "activated Hidden toggle pill must render a crisp left accent pip"
    );

    // Zero hidden count displays plain "Hidden" without a number.
    model.hidden_terminal_count = 0;
    let dl_zero = build_dock_sidebar(&model, (240.0, 720.0), &theme);
    assert!(dl_zero.texts.iter().any(|t| t.text == "Hidden"));

    // Auto-hiding empty OTHER WINDOWS gives GROUPS more vertical viewport than when windows exist.
    let mut with_win = sample_model(DockSide::Left);
    with_win.hidden_terminals = group_rows("default", 3);
    let (_, bounds_with_win) = build_dock_sidebar_with_bounds(&with_win, (240.0, 720.0), &theme);
    assert!(
        bounds_no_win.hidden_terminals.viewport_height
            > bounds_with_win.hidden_terminals.viewport_height,
        "auto-hiding empty OTHER WINDOWS should reclaim vertical space for GROUPS"
    );
}

#[test]
fn a_terminals_name_comes_before_its_path() {
    // Classic one-line layout: the name's width allowance and the path beside it, on a dock `width` wide.
    let row = |width| {
        let mut model = sample_model(DockSide::Left);
        model.row_style = DockRowStyle::Classic;
        model.hidden_terminals = group_rows("g", 1);
        model.hidden_terminals[1].title = "outside1".into();
        model.hidden_terminals[1].subtitle = "~/dev/a-project/rmuxai".into();
        let dl = build_dock_sidebar(&model, (width, 900.0), &ThemeTokens::dark());
        let name = all_texts(&dl).find(|t| t.text == "outside1").unwrap();
        let path = all_texts(&dl).find(|t| t.text.ends_with("/rmuxai"));
        let allowed = name.max_width.unwrap();
        assert!(allowed > ThemeTokens::dark().text_width("outside1", name.font_px) + 1.0);
        assert!(path.is_none_or(|p| name.pos[0] + allowed < p.pos[0]));
        path.map(|p| p.text.clone())
    };
    for width in 150..480 {
        row(width as f32);
    }
    assert_eq!(row(320.0).as_deref(), Some("~/dev/a-project/rmuxai"));
    assert_eq!(row(240.0).as_deref(), Some("…/a-project/rmuxai"));
    assert_eq!(row(200.0).as_deref(), Some("…/rmuxai"));
    assert_eq!(row(160.0), None);
}

#[test]
fn an_open_terminals_cross_hides_its_window_and_a_hidden_ones_kills() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.hidden_terminals = group_rows("g", 2);
    model.hidden_terminals[1].open = true;
    model.hidden_terminals[1].window = Some(DockSurfaceEntry {
        window_id: 77,
        focused: true,
        status_badge: None,
        ..model.surfaces[0].clone()
    });
    let ids =
        |dl: &UiDrawList| -> Vec<String> { dl.hit_boxes.iter().map(|h| h.id.clone()).collect() };

    // Default (`Cards`): focused open terminal exposes `dock:close:77`; hovering hidden `g/1`
    // reveals `dock:kill_hidden:g/1`; focused card gets a 1 px `border_focused` border.
    let dl_cards = build_dock_sidebar(&model, (240.0, 900.0), &theme);
    let cards_ids = ids(&dl_cards);
    assert!(
        cards_ids.contains(&"dock:close:77".to_owned()),
        "{cards_ids:?}"
    );
    assert!(!cards_ids.contains(&"dock:kill_hidden:g/0".to_owned()));
    assert!(!cards_ids.contains(&"dock:kill_hidden:g/1".to_owned()));
    let card_row = dl_cards
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:attach:g/0")
        .unwrap();
    let card_box = all_rects(&dl_cards)
        .find(|r| r.rect == card_row.rect)
        .expect("focused card box");
    assert_eq!(card_box.border_width, 1.0);
    assert_eq!(card_box.border, theme.border_focused.0);
    assert_eq!(card_box.fill[..3], theme.bg_selected.0[..3]);

    let mut cards_hover = model.clone();
    cards_hover.hovered = Some("dock:attach:g/1".into());
    let dl_cards_hover = build_dock_sidebar(&cards_hover, (240.0, 900.0), &theme);
    assert!(ids(&dl_cards_hover).contains(&"dock:kill_hidden:g/1".to_owned()));

    // Classic: unfocused rows also show kill `×`, and focused row is borderless tonal fill.
    let mut classic = model.clone();
    classic.row_style = DockRowStyle::Classic;
    let dl = build_dock_sidebar(&classic, (240.0, 900.0), &theme);
    let shown = ids(&dl);
    assert!(shown.contains(&"dock:close:77".to_owned()), "{shown:?}");
    assert!(!shown.contains(&"dock:kill_hidden:g/0".to_owned()));
    assert!(shown.contains(&"dock:kill_hidden:g/1".to_owned()));
    let group_hdr = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:group:g")
        .unwrap();
    let row = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:attach:g/0")
        .unwrap();
    assert!(
        row.rect[0] > group_hdr.rect[0],
        "child terminal row should indent under its group header"
    );
    let boxed = all_rects(&dl)
        .find(|r| r.rect == row.rect)
        .expect("its box");
    assert_eq!(boxed.border_width, 0.0);
    assert_eq!(boxed.fill[..3], theme.bg_selected.0[..3]);
    let hdr_box = all_rects(&dl)
        .find(|r| r.rect == group_hdr.rect)
        .expect("group header strip");
    assert_eq!(hdr_box.border_width, 0.0);
    for list_id in ["dock:surface_list", "dock:hidden_list"] {
        let list_hb = dl.hit_boxes.iter().find(|h| h.id == list_id).unwrap();
        assert!(
            !all_rects(&dl).any(|r| r.rect == list_hb.rect && r.border_width > 0.0),
            "{list_id} container must not draw an enclosing border"
        );
    }

    // Armed from its window (Mod+X), the row offers the KILL that confirms it and gets a warning
    // border in both `Cards` and `Classic`.
    for style in [DockRowStyle::Cards, DockRowStyle::Classic] {
        let mut armed_model = model.clone();
        armed_model.row_style = style;
        armed_model.hidden_terminals[1].kill_armed_progress = 0.5;
        let dl_armed = build_dock_sidebar(&armed_model, (240.0, 900.0), &theme);
        let shown = ids(&dl_armed);
        assert!(shown.contains(&"dock:kill_hidden:g/0".to_owned()));
        assert!(!shown.contains(&"dock:close:77".to_owned()));
        let armed_row = dl_armed
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:attach:g/0")
            .unwrap();
        let armed_box = all_rects(&dl_armed)
            .find(|r| r.rect == armed_row.rect)
            .expect("armed row box");
        assert!(armed_box.border_width > 0.0);
    }
}

#[test]
fn dock_tab_helpers_round_trip() {
    assert_eq!(DockTab::default(), DockTab::Workspace);
    assert_eq!(DockTab::Workspace.as_str(), "workspace");
    assert_eq!(DockTab::Apps.as_str(), "apps");
    assert_eq!(DockTab::parse("workspace"), Some(DockTab::Workspace));
    assert_eq!(DockTab::parse("APPS"), Some(DockTab::Apps));
    assert_eq!(DockTab::parse("  Apps  "), Some(DockTab::Apps));
    assert_eq!(DockTab::parse("other"), None);
}

#[test]
fn dock_apps_tab_renders_running_paused_faulted_rows_summary_and_hit_boxes() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.active_tab = DockTab::Apps;
    model.live_summary = DockLiveSummary {
        live_runtime: true,
        running_count: 1,
        total_count: 3,
        world_owner: None,
        arrange_owner: Some("arc_stage".into()),
        boot_errors: Vec::new(),
    };
    model.live_apps = vec![
        DockLiveAppEntry {
            name: "arc_stage".into(),
            enabled: true,
            faulted: false,
            kept: true,
            kept_current: true,
            hooks: vec!["arrange".into(), "hud".into()],
            muted_hooks: Vec::new(),
            world_owner: false,
            arrange_owner: true,
            fuel: 20_400,
            alloc_bytes: 16_384,
            last_error: None,
        },
        DockLiveAppEntry {
            name: "os_launcher".into(),
            enabled: false,
            faulted: false,
            kept: true,
            kept_current: false,
            hooks: vec!["hud".into(), "event".into()],
            muted_hooks: vec!["hud".into()],
            world_owner: false,
            arrange_owner: false,
            fuel: 1_200,
            alloc_bytes: 4096,
            last_error: None,
        },
        DockLiveAppEntry {
            name: "broken_app".into(),
            enabled: true,
            faulted: true,
            kept: false,
            kept_current: false,
            hooks: vec!["world".into()],
            muted_hooks: Vec::new(),
            world_owner: false,
            arrange_owner: false,
            fuel: 500_000,
            alloc_bytes: 0,
            last_error: Some("fuel budget exceeded\nat line 12".into()),
        },
    ];

    for (w, h) in [
        (180.0, 600.0),
        (240.0, 900.0),
        (360.0, 900.0),
        (180.0, 180.0),
    ] {
        let (dl, _) = build_dock_sidebar_with_bounds(&model, (w, h), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("apps tab failed at ({w}x{h}): {e}"));
    }

    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 900.0), &theme);
    assert_eq!(bounds.open_surfaces.viewport_height, 0.0);
    assert_eq!(bounds.hidden_terminals.viewport_height, 0.0);
    assert!(bounds.live_apps.viewport_height >= bounds.live_apps.content_height);

    // Tab bar shows the live count badge and hides Workspace-only sections.
    assert!(all_texts(&dl).any(|t| t.text == "Apps 3"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id == "ws:1"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:surface_list"));

    // Summary strip shows running count and exclusive owners.
    assert!(all_texts(&dl).any(|t| t.text == "1/3 running"));
    assert!(all_texts(&dl).any(|t| t.text.contains("Arrange: arc_stage")));

    // Status labels, fuel, and kept markers appear cleanly.
    assert!(all_texts(&dl).any(|t| t.text == "RUNNING"));
    assert!(all_texts(&dl).any(|t| t.text == "PAUSED"));
    assert!(all_texts(&dl).any(|t| t.text == "FAULTED"));
    assert!(all_texts(&dl).any(|t| t.text.contains("20k")));
    assert!(all_texts(&dl).any(|t| t.text.contains("[ARR]")));
    assert!(all_texts(&dl).any(|t| t.text == "Kept"));
    assert!(all_texts(&dl).any(|t| t.text == "Kept*"));
    assert!(all_texts(&dl).any(|t| t.text == "Keep"));

    // Calm borderless aesthetic: neither dock:app_list nor app cards draw outer borders.
    let list_hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:app_list")
        .expect("dock:app_list hit box");
    assert!(!all_rects(&dl).any(|r| r.rect == list_hb.rect && r.border_width > 0.0));
    for name in ["arc_stage", "os_launcher", "broken_app"] {
        let toggle_id = format!("dock:app:toggle:{name}");
        let keep_id = format!("dock:app:keep:{name}");
        let unload_id = format!("dock:app:unload:{name}");

        let toggle_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == toggle_id)
            .unwrap_or_else(|| panic!("missing {toggle_id}"));
        let row_rect = all_rects(&dl)
            .find(|r| r.rect == toggle_hb.rect)
            .expect("app row box");
        assert_eq!(row_rect.border_width, 0.0, "app row must be borderless");

        // Center of row hits toggle, while inline Keep and Unload buttons win hit precedence.
        let (tcx, tcy) = center_of(toggle_hb.rect);
        assert_eq!(dl.hit_test(tcx, tcy), Some(toggle_id.as_str()));

        let keep_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == keep_id)
            .unwrap_or_else(|| panic!("missing {keep_id}"));
        let (kcx, kcy) = center_of(keep_hb.rect);
        assert_eq!(dl.hit_test(kcx, kcy), Some(keep_id.as_str()));

        let unload_hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == unload_id)
            .unwrap_or_else(|| panic!("missing {unload_id}"));
        let (ucx, ucy) = center_of(unload_hb.rect);
        assert_eq!(dl.hit_test(ucx, ucy), Some(unload_id.as_str()));
    }
}

#[test]
fn dock_apps_tab_empty_static_build_and_boot_errors_validate() {
    let theme = ThemeTokens::dark();

    // 1. Static rustc build (live_runtime == false).
    let mut static_model = sample_model(DockSide::Right);
    static_model.notice = None;
    static_model.active_tab = DockTab::Apps;
    static_model.live_summary = DockLiveSummary {
        live_runtime: false,
        ..DockLiveSummary::default()
    };
    let dl_static = build_dock_sidebar(&static_model, (240.0, 720.0), &theme);
    validate_draw_list(&dl_static).expect("static apps tab valid");
    assert!(dl_static
        .texts
        .iter()
        .any(|t| t.text == "Run cargo glyph live for live apps"));

    // 2. Live build with 0 apps loaded + boot errors.
    let mut live_empty = sample_model(DockSide::Left);
    live_empty.notice = None;
    live_empty.active_tab = DockTab::Apps;
    live_empty.live_summary = DockLiveSummary {
        live_runtime: true,
        running_count: 0,
        total_count: 0,
        world_owner: None,
        arrange_owner: None,
        boot_errors: vec![
            (
                "bad_mod".into(),
                "expected `;` at line 4\nmore context".into(),
            ),
            ("old_mod".into(), "missing export".into()),
        ],
    };
    let dl_empty = build_dock_sidebar(&live_empty, (240.0, 720.0), &theme);
    validate_draw_list(&dl_empty).expect("live empty + boot errors valid");
    assert!(dl_empty
        .texts
        .iter()
        .any(|t| t.text == "No resident apps loaded"));
    assert!(dl_empty.texts.iter().any(|t| t.text == "BOOT ERRORS"));
    assert!(dl_empty
        .texts
        .iter()
        .any(|t| t.text.contains("bad_mod: expected `;` at line 4")));
}

#[test]
fn dock_apps_tab_scroll_slicing_clamps_overshoot_and_reports_capacity() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.active_tab = DockTab::Apps;
    model.live_apps = (0..16)
        .map(|i| DockLiveAppEntry {
            name: format!("app_{i:02}"),
            enabled: i % 2 == 0,
            hooks: vec!["hud".into()],
            fuel: 5_000,
            ..DockLiveAppEntry::default()
        })
        .collect();
    model.live_summary = DockLiveSummary {
        live_runtime: true,
        running_count: 8,
        total_count: 16,
        ..DockLiveSummary::default()
    };
    model.live_app_scroll_px = 99999.0;

    let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 480.0), &theme);
    validate_draw_list(&dl).expect("scrolled apps tab valid");
    assert!(bounds.live_apps.max_scroll_px() > 0.0);
    assert_eq!(dl.clips.len(), 1);
    assert!(dl
        .rects
        .iter()
        .any(|r| (r.rect[2] - crate::scroll::SCROLLBAR_WIDTH_PX).abs() < 0.05));
    assert!(dl.texts.iter().any(|t| t.text == "16"));
    let app_hits: Vec<&str> = dl
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("dock:app:toggle:"))
        .map(|h| h.id.as_str())
        .collect();
    assert!(!app_hits.is_empty() && app_hits.len() < 16);
    assert_eq!(app_hits.last().copied(), Some("dock:app:toggle:app_15"));
}

#[test]
fn dock_streamlined_utility_row_adapts_to_fleet_enabled_and_narrow_widths() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);

    // `!fleet_enabled`: `+ Term` (`dock:spawn_terminal`) · `Cmd` · `Settings` (or `+Term`/`Cmd`/`Cfg`).
    for (w, expected_primary, expected_settings) in
        [(240.0, "+ Term", "Settings"), (170.0, "+Term", "Cfg")]
    {
        let dl = build_dock_sidebar(&model, (w, 900.0), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("non-fleet dock invalid at {w}: {e}"));
        assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:spawn_agent"));
        for id in [
            "dock:spawn_terminal",
            "dock:toggle_palette",
            "dock:toggle_settings",
        ] {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing '{id}' at width {w}"));
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id));
        }
        assert!(dl.texts.iter().any(|t| t.text == expected_primary));
        assert!(dl.texts.iter().any(|t| t.text == "Cmd"));
        assert!(dl.texts.iter().any(|t| t.text == expected_settings));
    }

    // `fleet_enabled`: `+ New` (`dock:spawn_agent`) · `Cmd` · `Settings` (or `+New`/`Cmd`/`Cfg`).
    model.fleet_enabled = true;
    for (w, expected_primary, expected_settings) in
        [(240.0, "+ New", "Settings"), (170.0, "+New", "Cfg")]
    {
        let dl = build_dock_sidebar(&model, (w, 900.0), &theme);
        validate_draw_list(&dl).unwrap_or_else(|e| panic!("fleet dock invalid at {w}: {e}"));
        assert!(!dl.hit_boxes.iter().any(|h| h.id == "dock:spawn_terminal"));
        for id in [
            "dock:spawn_agent",
            "dock:toggle_palette",
            "dock:toggle_settings",
        ] {
            let hb = dl
                .hit_boxes
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing '{id}' at width {w}"));
            let (cx, cy) = center_of(hb.rect);
            assert_eq!(dl.hit_test(cx, cy), Some(id));
        }
        assert!(dl.texts.iter().any(|t| t.text == expected_primary));
        assert!(dl.texts.iter().any(|t| t.text == "Cmd"));
        assert!(dl.texts.iter().any(|t| t.text == expected_settings));
    }
}

#[test]
fn dock_machine_headers_indented_groups_and_dimmed_hidden_only_rows_render_cleanly() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.surfaces.clear();
    model.hidden_terminal_count = 2;
    model.group_sort_label = "Host".into();
    model.hidden_terminals = vec![
        DockHiddenTerminalEntry {
            termd_id: "workstation".into(),
            title: "workstation".into(),
            open: true,
            machine: Some(false),
            is_local: true,
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "default".into(),
            title: "default".into(),
            subtitle: "1".into(),
            open: true,
            group: Some(false),
            indented: true,
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "default/shell-0".into(),
            title: "shell-0".into(),
            open: true,
            indented: true,
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "rmux-bus".into(),
            title: "rmux-bus".into(),
            subtitle: "2 hidden".into(),
            open: true,
            group: Some(false),
            hidden_count: 2,
            indented: true,
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "peer-off".into(),
            title: "peer-off".into(),
            open: false,
            machine: Some(true),
            is_local: false,
            ..DockHiddenTerminalEntry::default()
        },
    ];

    for (w, h) in [(240.0, 800.0), (180.0, 600.0), (320.0, 900.0)] {
        let dl = build_dock_sidebar(&model, (w, h), &theme);
        validate_draw_list(&dl)
            .unwrap_or_else(|e| panic!("machine-first dock invalid at {w}x{h}: {e}"));
    }

    let dl = build_dock_sidebar(&model, (240.0, 800.0), &theme);
    assert!(all_texts(&dl).any(|t| t.text == "WORKSTATION"));
    assert!(all_texts(&dl).any(|t| t.text == "local"));
    assert!(all_texts(&dl).any(|t| t.text == "PEER-OFF"));
    assert!(all_texts(&dl).any(|t| t.text == "offline"));
    assert!(all_texts(&dl).any(|t| t.text == "2 hidden"));

    // Machine header fold hit box + `+` spawn-on-host button hit precedence.
    let m_hb = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:machine:workstation")
        .expect("machine hit box");
    let m_spawn = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:spawn_host:workstation")
        .expect("spawn_host hit box");
    assert_eq!(
        dl.hit_test(m_hb.rect[0] + 12.0, m_hb.rect[1] + m_hb.rect[3] * 0.5),
        Some("dock:machine:workstation")
    );
    let (sx, sy) = center_of(m_spawn.rect);
    assert_eq!(dl.hit_test(sx, sy), Some("dock:spawn_host:workstation"));

    // Indentation hierarchy: in Classic, Machine < Group < Child terminal; hidden-only group
    // (`rmux-bus`) gets softer dimmed background than active `default`, while keeping `+` and `stop`.
    let mut classic = model.clone();
    classic.row_style = DockRowStyle::Classic;
    let dl_classic = build_dock_sidebar(&classic, (240.0, 800.0), &theme);
    let cm_hb = dl_classic
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:machine:workstation")
        .expect("classic machine hit box");
    let grp_hb = dl_classic
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:group:default")
        .expect("indented default group");
    let child_hb = dl_classic
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:attach:default/shell-0")
        .expect("indented child terminal");
    assert!(
        cm_hb.rect[0] < grp_hb.rect[0] && grp_hb.rect[0] < child_hb.rect[0],
        "expected machine ({}) < group ({}) < child ({})",
        cm_hb.rect[0],
        grp_hb.rect[0],
        child_hb.rect[0]
    );

    let bus_hb = dl_classic
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:group:rmux-bus")
        .expect("rmux-bus header");
    let active_box = all_rects(&dl_classic)
        .find(|r| r.rect == grp_hb.rect)
        .unwrap();
    let dimmed_box = all_rects(&dl_classic)
        .find(|r| r.rect == bus_hb.rect)
        .unwrap();
    assert!(
        dimmed_box.fill[3] < active_box.fill[3],
        "hidden-only group fill alpha ({}) should be dimmer than active group ({})",
        dimmed_box.fill[3],
        active_box.fill[3]
    );

    // Folding an active group (open terminals tucked inside, subtitle `"2"` rather than
    // `"N hidden"`) must keep active header brightness instead of dimming like a hidden-only row.
    let mut folded_active = classic.clone();
    folded_active
        .hidden_terminals
        .retain(|e| e.termd_id != "default/shell-0");
    if let Some(def) = folded_active
        .hidden_terminals
        .iter_mut()
        .find(|e| e.termd_id == "default")
    {
        def.group = Some(true);
        def.subtitle = "2".into();
        def.hidden_count = 1;
    }
    let dl_folded_active = build_dock_sidebar(&folded_active, (240.0, 800.0), &theme);
    let folded_grp_hb = dl_folded_active
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:group:default")
        .expect("folded active group");
    let folded_active_box = all_rects(&dl_folded_active)
        .find(|r| r.rect == folded_grp_hb.rect)
        .unwrap();
    assert_eq!(
        folded_active_box.fill[3], active_box.fill[3],
        "folded active group must not be styled as hidden-only"
    );
    assert!(dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:spawn_group:rmux-bus"));
    assert!(dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:stop_group:rmux-bus"));

    // New serde fields default cleanly when deserializing legacy JSON payloads.
    let legacy_entry: DockHiddenTerminalEntry =
        serde_json::from_str(r#"{"termd_id":"t1","title":"shell"}"#).expect("legacy entry");
    assert_eq!(legacy_entry.machine, None);
    assert!(!legacy_entry.is_local);
    assert_eq!(legacy_entry.hidden_count, 0);
    assert!(!legacy_entry.indented);

    let legacy_model: DockSidebarModel = serde_json::from_str(
        r#"{"side":"left","output_name":"DP-1","workspaces":[],"focused_title":"","projection_label":"","overview":false,"minimap_visible":false,"settings_open":false,"window_count":0,"surfaces":[]}"#,
    )
    .expect("legacy dock model");
    assert!(!legacy_model.show_hidden_terminals);
    assert_eq!(legacy_model.hidden_terminal_count, 0);
    assert!(legacy_model.group_sort_label.is_empty());
}

#[test]
fn dock_group_headers_emit_spawn_group_plus_pill_for_local_and_remote_groups() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.hidden_terminals = vec![
        DockHiddenTerminalEntry {
            termd_id: "default".into(),
            title: "default".into(),
            subtitle: "2".into(),
            open: true,
            group: Some(false),
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "work@remote-peer".into(),
            title: "work@remote-peer".into(),
            subtitle: "1".into(),
            open: true,
            group: Some(true),
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "idle@remote-peer".into(),
            title: "idle@remote-peer".into(),
            subtitle: "stopped".into(),
            open: false,
            group: Some(true),
            ..DockHiddenTerminalEntry::default()
        },
    ];

    let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);
    validate_draw_list(&dl).expect("group headers dock valid");

    for group_key in ["default", "work@remote-peer", "idle@remote-peer"] {
        let spawn_id = format!("dock:spawn_group:{group_key}");
        let hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == spawn_id)
            .unwrap_or_else(|| panic!("missing '{spawn_id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(spawn_id.as_str()));

        // Clicking the left side of the header row still folds/toggles the group.
        let grp_id = format!("dock:group:{group_key}");
        let grp = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == grp_id)
            .unwrap_or_else(|| panic!("missing '{grp_id}'"));
        assert_eq!(
            dl.hit_test(grp.rect[0] + 12.0, grp.rect[1] + grp.rect[3] * 0.5),
            Some(grp_id.as_str())
        );
    }

    // Running groups expose both `+` and `stop` without overlapping; stopped group exposes only `+`.
    let plus = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:spawn_group:work@remote-peer")
        .unwrap();
    let stop = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:stop_group:work@remote-peer")
        .unwrap();
    assert!(
        plus.rect[0] + plus.rect[2] < stop.rect[0],
        "`+` pill should sit cleanly to the left of `stop`"
    );
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "dock:stop_group:idle@remote-peer"));
}

#[test]
fn traffic_light_inset_shifts_left_dock_header_and_ignores_right_dock() {
    let theme = ThemeTokens::dark();
    let mut left_model = sample_model(DockSide::Left);
    left_model.traffic_light_inset = 72.0;
    left_model.output_name = "output-1".to_owned();
    let dl = build_dock_sidebar(&left_model, (240.0, 900.0), &theme);
    validate_draw_list(&dl).expect("left dock with traffic light inset valid");

    let grip = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:drag_move")
        .expect("missing dock:drag_move");
    assert!(
        grip.rect[0] >= 72.0,
        "header grip should start clear of traffic lights, got {}",
        grip.rect[0]
    );
    // Traffic-light zone left of the header must remain free of dock hit boxes for native window controls/drag.
    assert_eq!(dl.hit_test(20.0, grip.rect[1] + grip.rect[3] * 0.5), None);
    for id in ["dock:flip_side", "dock:toggle_collapse"] {
        let hb = dl.hit_boxes.iter().find(|h| h.id == id).unwrap();
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id));
    }
    assert!(
        dl.texts.iter().any(|t| t.text == "STAGE output-1"),
        "integrated left dock header should coalesce title to 'STAGE output-1', got {:?}",
        dl.texts.iter().map(|t| &t.text).take(5).collect::<Vec<_>>()
    );

    let mut right_model = sample_model(DockSide::Right);
    right_model.traffic_light_inset = 72.0;
    right_model.output_name = "output-1".to_owned();
    let right_dl = build_dock_sidebar(&right_model, (240.0, 900.0), &theme);
    validate_draw_list(&right_dl).expect("right dock valid");
    let right_grip = right_dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:drag_move")
        .expect("missing right dock:drag_move");
    assert!(
        right_grip.rect[0] < 24.0,
        "right dock should ignore traffic_light_inset, got {}",
        right_grip.rect[0]
    );
}

#[test]
fn remote_online_machine_row_exposes_desk_virt_and_spawn_buttons_without_overlap() {
    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.surfaces.clear();
    model.hidden_terminals = vec![
        DockHiddenTerminalEntry {
            termd_id: "local-box".to_owned(),
            title: "local-box".to_owned(),
            open: true,
            is_local: true,
            machine: Some(false),
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "remote-box".to_owned(),
            title: "remote-box".to_owned(),
            open: true,
            is_local: false,
            machine: Some(false),
            ..DockHiddenTerminalEntry::default()
        },
        DockHiddenTerminalEntry {
            termd_id: "sleepy-box".to_owned(),
            title: "sleepy-box".to_owned(),
            open: false,
            is_local: false,
            machine: Some(false),
            ..DockHiddenTerminalEntry::default()
        },
    ];

    let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);
    validate_draw_list(&dl).expect("machine rows dock valid");

    let desk = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:stream_desk:remote-box")
        .expect("missing dock:stream_desk:remote-box");
    let virt = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:stream_virtual:remote-box")
        .expect("missing dock:stream_virtual:remote-box");
    let plus = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:spawn_host:remote-box")
        .expect("missing dock:spawn_host:remote-box");

    assert!(desk.rect[0] + desk.rect[2] < virt.rect[0]);
    assert!(virt.rect[0] + virt.rect[2] < plus.rect[0]);
    for (id, rect) in [
        ("dock:stream_desk:remote-box", desk.rect),
        ("dock:stream_virtual:remote-box", virt.rect),
        ("dock:spawn_host:remote-box", plus.rect),
    ] {
        let (cx, cy) = center_of(rect);
        assert_eq!(dl.hit_test(cx, cy), Some(id));
    }

    // Left edge of remote machine header still folds/unfolds the machine section.
    let mach = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:machine:remote-box")
        .expect("missing dock:machine:remote-box");
    assert_eq!(
        dl.hit_test(mach.rect[0] + 12.0, mach.rect[1] + mach.rect[3] * 0.5),
        Some("dock:machine:remote-box")
    );

    // Local and offline machines do not expose DESK/VIRT buttons.
    for forbidden in [
        "dock:stream_desk:local-box",
        "dock:stream_virtual:local-box",
        "dock:stream_desk:sleepy-box",
        "dock:stream_virtual:sleepy-box",
    ] {
        assert!(
            !dl.hit_boxes.iter().any(|h| h.id == forbidden),
            "unexpected button {forbidden}"
        );
    }

    // At minimum dock width (180 px), DESK and + still fit cleanly without overlap.
    let narrow = build_dock_sidebar(&model, (180.0, 900.0), &theme);
    validate_draw_list(&narrow).expect("narrow dock valid");
    let n_desk = narrow
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:stream_desk:remote-box")
        .expect("narrow dock should keep DESK");
    let n_plus = narrow
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:spawn_host:remote-box")
        .expect("narrow dock should keep +");
    assert!(n_desk.rect[0] + n_desk.rect[2] < n_plus.rect[0]);
}

#[test]
fn clipped_drawer_reveal_interpolates_height_alpha_and_suppresses_exiting_hits_across_styles() {
    use super::DockRowReveal;

    let theme = ThemeTokens::dark();
    let make_entries = |reveal: Option<DockRowReveal>, include_children: bool| {
        let mut out = vec![
            DockHiddenTerminalEntry {
                termd_id: "local-box".into(),
                title: "local-box".into(),
                subtitle: "local".into(),
                open: true,
                machine: Some(false),
                is_local: true,
                ..DockHiddenTerminalEntry::default()
            },
            DockHiddenTerminalEntry {
                termd_id: "default".into(),
                title: "default".into(),
                subtitle: "3".into(),
                open: true,
                group: Some(false),
                indented: true,
                ..DockHiddenTerminalEntry::default()
            },
        ];
        if include_children {
            for i in 0..3 {
                out.push(DockHiddenTerminalEntry {
                    termd_id: format!("default/term-{i}"),
                    title: format!("term-{i}"),
                    subtitle: "~/dev".into(),
                    open: false,
                    indented: true,
                    reveal,
                    ..DockHiddenTerminalEntry::default()
                });
            }
        }
        out.push(DockHiddenTerminalEntry {
            termd_id: "peer-box".into(),
            title: "peer-box".into(),
            open: true,
            machine: Some(true),
            ..DockHiddenTerminalEntry::default()
        });
        out
    };

    for style in [
        DockRowStyle::Cards,
        DockRowStyle::TwoLine,
        DockRowStyle::Compact,
        DockRowStyle::Classic,
    ] {
        let mut model_full = sample_model(DockSide::Left);
        model_full.notice = None;
        model_full.surfaces.clear();
        model_full.row_style = style;
        model_full.hidden_terminals = make_entries(None, true);
        let (dl_full, b_full) = build_dock_sidebar_with_bounds(&model_full, (260.0, 900.0), &theme);
        validate_draw_list(&dl_full).expect("resting dock valid");

        let mut model_folded = model_full.clone();
        model_folded.hidden_terminals = make_entries(None, false);
        let (dl_folded, b_folded) =
            build_dock_sidebar_with_bounds(&model_folded, (260.0, 900.0), &theme);

        let peer_y = |dl: &UiDrawList| {
            dl.hit_boxes
                .iter()
                .find(|h| h.id == "dock:machine:peer-box")
                .expect("peer-box header")
                .rect[1]
        };
        let y_full = peer_y(&dl_full);
        let y_folded = peer_y(&dl_folded);
        assert!(
            y_full > y_folded + 60.0,
            "{style:?}: children must occupy height"
        );

        // progress = 1.0 matches resting layout identically.
        let mut model_one = model_full.clone();
        model_one.hidden_terminals = make_entries(
            Some(DockRowReveal {
                progress: 1.0,
                group: 7,
                exiting: false,
            }),
            true,
        );
        let (dl_one, b_one) = build_dock_sidebar_with_bounds(&model_one, (260.0, 900.0), &theme);
        assert!(
            (b_one.hidden_terminals.content_height - b_full.hidden_terminals.content_height).abs()
                < 0.01
        );
        assert!((peer_y(&dl_one) - y_full).abs() < 0.01);

        // progress = 0.0 matches folded layout with zero leftover gap.
        let mut model_zero = model_full.clone();
        model_zero.hidden_terminals = make_entries(
            Some(DockRowReveal {
                progress: 0.0,
                group: 7,
                exiting: true,
            }),
            true,
        );
        let (dl_zero, b_zero) = build_dock_sidebar_with_bounds(&model_zero, (260.0, 900.0), &theme);
        validate_draw_list(&dl_zero).expect("progress=0 dock valid");
        assert!(
            (b_zero.hidden_terminals.content_height - b_folded.hidden_terminals.content_height)
                .abs()
                < 0.01,
            "{style:?}: zero reveal must leave 0 px gap ({} vs {})",
            b_zero.hidden_terminals.content_height,
            b_folded.hidden_terminals.content_height
        );
        assert!((peer_y(&dl_zero) - y_folded).abs() < 0.01);

        // progress = 0.5 (exiting): sibling sits halfway, dedicated drawer clip preserves full card
        // height (no squishing), alpha is faded, and exiting child hit boxes are suppressed.
        let mut model_half = model_full.clone();
        model_half.hidden_terminals = make_entries(
            Some(DockRowReveal {
                progress: 0.5,
                group: 7,
                exiting: true,
            }),
            true,
        );
        let (dl_half, b_half) = build_dock_sidebar_with_bounds(&model_half, (260.0, 900.0), &theme);
        validate_draw_list(&dl_half).expect("progress=0.5 dock valid");
        let expected_mid_h = (b_full.hidden_terminals.content_height
            + b_folded.hidden_terminals.content_height)
            * 0.5;
        assert!((b_half.hidden_terminals.content_height - expected_mid_h).abs() < 0.05);
        assert!((peer_y(&dl_half) - (y_full + y_folded) * 0.5).abs() < 0.05);
        assert!(
            dl_half.clips.len() >= 3,
            "{style:?}: expected separate clipped drawer region between headers"
        );
        let drawer_clip = &dl_half.clips[1];
        // U3: drawer clip rect must match half of the animating run's span (strictly < viewport).
        let expected_span =
            b_full.hidden_terminals.content_height - b_folded.hidden_terminals.content_height;
        assert!(
            (drawer_clip.rect[3] - expected_span * 0.5).abs() < 0.5,
            "{style:?}: drawer clip height {} must match half span {}",
            drawer_clip.rect[3],
            expected_span * 0.5
        );
        // U9: rows inside the drawer clip slide up behind the header above (bottom row `term-2`
        // stays visible inside the half-open drawer while top row `term-0` is clipped above it,
        // rather than top-anchoring where `term-0` would stay visible and `term-2` would clip).
        assert!(
            drawer_clip.texts.iter().any(|t| t.text == "term-2"),
            "{style:?}: bottom child term-2 must remain visible inside sliding half-open drawer"
        );
        assert!(
            !drawer_clip.texts.iter().any(|t| t.text == "term-0"),
            "{style:?}: top child term-0 must slide up behind the clip top at progress=0.5"
        );
        assert!(
            drawer_clip.texts.iter().all(|t| t.color[3] <= 0.55),
            "{style:?}: text inside half-revealed drawer must fade alpha"
        );
        if style == DockRowStyle::Cards {
            let max_card_h = drawer_clip
                .rects
                .iter()
                .map(|r| r.rect[3])
                .fold(0.0_f32, f32::max);
            assert!(
                (max_card_h - 48.0).abs() < 0.01,
                "cards inside clipped drawer must keep full 48 px height (got {max_card_h})"
            );
        }
        assert!(
            !dl_half
                .hit_boxes
                .iter()
                .any(|h| h.id.starts_with("dock:attach:default/")),
            "{style:?}: exiting drawer rows must suppress click hit boxes"
        );

        // U5: entering rows below REVEAL_HIT_THRESHOLD (0.35) also suppress click hit boxes.
        let mut model_enter_early = model_full.clone();
        model_enter_early.hidden_terminals = make_entries(
            Some(DockRowReveal {
                progress: 0.2,
                group: 7,
                exiting: false,
            }),
            true,
        );
        let (dl_enter_early, _) =
            build_dock_sidebar_with_bounds(&model_enter_early, (260.0, 900.0), &theme);
        assert!(
            !dl_enter_early
                .hit_boxes
                .iter()
                .any(|h| h.id.starts_with("dock:attach:default/")),
            "{style:?}: nearly-closed entering rows must suppress click hit boxes"
        );

        // progress = 0.6 (entering, !exiting): child hit boxes are active and clipped inside drawer.
        let mut model_enter = model_full.clone();
        model_enter.hidden_terminals = make_entries(
            Some(DockRowReveal {
                progress: 0.6,
                group: 7,
                exiting: false,
            }),
            true,
        );
        let (dl_enter, _) = build_dock_sidebar_with_bounds(&model_enter, (260.0, 900.0), &theme);
        validate_draw_list(&dl_enter).expect("entering dock valid");
        assert!(
            dl_enter
                .hit_boxes
                .iter()
                .any(|h| h.id.starts_with("dock:attach:default/")),
            "{style:?}: entering rows above hit threshold must accept clicks"
        );
    }
}

#[test]
fn single_surface_exiting_collapses_other_windows_and_top_row_leaves_zero_gap() {
    use super::DockRowReveal;

    let theme = ThemeTokens::dark();
    let mut model = sample_model(DockSide::Left);
    model.notice = None;
    model.hidden_terminals = group_rows("g", 1);

    // 1. First surface collapsing to 0.0 moves second surface cleanly to the top (zero dangling gap).
    let mut two = model.clone();
    two.surfaces.truncate(2);
    let mut one_rest = two.clone();
    one_rest.surfaces.remove(0);
    let (dl_one, b_one) = build_dock_sidebar_with_bounds(&one_rest, (260.0, 900.0), &theme);
    let y_second_rest = dl_one
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:win:11")
        .expect("win 11 at rest")
        .rect[1];

    two.surfaces[0].reveal = Some(DockRowReveal {
        progress: 0.0,
        group: 1,
        exiting: true,
    });
    let (dl_zero, b_zero) = build_dock_sidebar_with_bounds(&two, (260.0, 900.0), &theme);
    validate_draw_list(&dl_zero).expect("top exiting row valid");
    let y_second_anim = dl_zero
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:win:11")
        .expect("win 11 after top collapse")
        .rect[1];
    assert!((y_second_anim - y_second_rest).abs() < 0.01);
    assert!(
        (b_zero.open_surfaces.content_height - b_one.open_surfaces.content_height).abs() < 0.01
    );

    // 2. Last remaining surface exiting shrinks OTHER WINDOWS heading & list smoothly toward 0.
    let mut last_full = model.clone();
    last_full.surfaces.truncate(1);
    let (dl_full, _) = build_dock_sidebar_with_bounds(&last_full, (260.0, 900.0), &theme);
    let mut last_empty = model.clone();
    last_empty.surfaces.clear();
    let (dl_empty, _) = build_dock_sidebar_with_bounds(&last_empty, (260.0, 900.0), &theme);

    let groups_y = |dl: &UiDrawList| {
        dl.hit_boxes
            .iter()
            .find(|h| h.id == "dock:group:g")
            .expect("group g")
            .rect[1]
    };
    let mut last_half = last_full.clone();
    last_half.surfaces[0].reveal = Some(DockRowReveal {
        progress: 0.5,
        group: 2,
        exiting: true,
    });
    let (dl_half, b_half) = build_dock_sidebar_with_bounds(&last_half, (260.0, 900.0), &theme);
    validate_draw_list(&dl_half).expect("last exiting surface valid");
    assert!(b_half.open_surfaces.content_height > 0.0);
    assert!(
        groups_y(&dl_half) > groups_y(&dl_empty) && groups_y(&dl_half) < groups_y(&dl_full),
        "GROUPS must glide upward as last OTHER WINDOWS card collapses"
    );
    assert!(
        dl_half.texts.iter().any(|t| t.text == "0"),
        "OTHER WINDOWS count badge drops immediately to live_count=0 while exiting"
    );

    // 3. D2 + U10: first surface ENTERING OTHER WINDOWS glides GROUPS down smoothly (no Frame-0
    //    pop) across Cards and Classic, and OTHER WINDOWS list viewport shrinks below 1 full row.
    for style in [DockRowStyle::Cards, DockRowStyle::Classic] {
        let mut empty = model.clone();
        empty.row_style = style;
        empty.surfaces.clear();
        let (dl_e, _) = build_dock_sidebar_with_bounds(&empty, (260.0, 900.0), &theme);
        let y_empty = dl_e
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:hidden_list")
            .expect("hidden_list empty")
            .rect[1];

        let mut rest = empty.clone();
        rest.surfaces = vec![model.surfaces[0].clone()];
        let (dl_r, _) = build_dock_sidebar_with_bounds(&rest, (260.0, 900.0), &theme);
        let y_rest = dl_r
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:hidden_list")
            .expect("hidden_list rest")
            .rect[1];
        assert!(y_rest > y_empty + 50.0);

        let mut enter0 = rest.clone();
        enter0.surfaces[0].reveal = Some(DockRowReveal {
            progress: 0.0,
            group: 3,
            exiting: false,
        });
        let (dl_e0, _) = build_dock_sidebar_with_bounds(&enter0, (260.0, 900.0), &theme);
        let y_enter0 = dl_e0
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:hidden_list")
            .expect("hidden_list enter0")
            .rect[1];
        assert!(
            (y_enter0 - y_empty).abs() < 0.05,
            "{style:?}: first surface entering at 0.0 must not pop GROUPS ({y_enter0} vs {y_empty})"
        );

        let mut enter_quarter = rest.clone();
        enter_quarter.surfaces[0].reveal = Some(DockRowReveal {
            progress: 0.25,
            group: 3,
            exiting: false,
        });
        let (dl_eq, b_eq) = build_dock_sidebar_with_bounds(&enter_quarter, (260.0, 900.0), &theme);
        validate_draw_list(&dl_eq).expect("quarter entering valid");
        let y_eq = dl_eq
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:hidden_list")
            .expect("hidden_list enter 0.25")
            .rect[1];
        assert!(
            y_eq > y_empty + 5.0 && y_eq < y_rest - 20.0,
            "{style:?}: GROUPS must interpolate smoothly on enter ({y_empty} < {y_eq} < {y_rest})"
        );
        let one_row_h = if style == DockRowStyle::Cards {
            52.0
        } else {
            32.0
        };
        assert!(
            b_eq.open_surfaces.viewport_height < one_row_h - 10.0,
            "{style:?}: OTHER WINDOWS viewport must shrink smoothly below one row ({})",
            b_eq.open_surfaces.viewport_height
        );
    }
}
