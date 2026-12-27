use std::collections::BTreeSet;

use super::*;
use crate::dock::DockRowStyle;
use crate::draw::UiHitBox;
use crate::palette::palette_list_metrics;
use crate::plugin_wire::validate_draw_list;
use crate::theme::{theme_preset_by_name, Color, THEME_PRESETS};

/// A small laptop, the gallery's default and a large desktop, in logical pixels.
pub(super) const SIZES: [(f32, f32); 3] = [(1024.0, 640.0), (1440.0, 900.0), (2560.0, 1440.0)];

/// Every preset in every dock row style.
fn presets_and_row_styles(
) -> impl Iterator<Item = (&'static crate::theme::ThemePresetSpec, DockRowStyle)> {
    THEME_PRESETS.iter().flat_map(|preset| {
        DockRowStyle::ALL
            .into_iter()
            .map(move |style| (preset, style))
    })
}

pub(super) fn dark() -> GalleryLook {
    GalleryLook::from_preset(theme_preset_by_name("dark").expect("the dark preset"))
}

/// Every text a frame draws, clipped ones included.
fn frame_texts(frame: &GalleryFrame) -> Vec<String> {
    report(frame, &AuditConfig::default())
        .layers
        .into_iter()
        .flat_map(|l| l.texts)
        .map(|t| t.text)
        .collect()
}

pub(super) fn contains(outer: [f32; 4], inner: [f32; 4]) -> bool {
    inner[0] >= outer[0] - 0.01
        && inner[1] >= outer[1] - 0.01
        && inner[0] + inner[2] <= outer[0] + outer[2] + 0.01
        && inner[1] + inner[3] <= outer[1] + outer[3] + 0.01
}

#[test]
fn scene_names_are_unique_and_parse_back() {
    let names: BTreeSet<&str> = GalleryScene::ALL.iter().map(|s| s.name()).collect();
    assert_eq!(names.len(), GalleryScene::ALL.len());
    for scene in GalleryScene::ALL {
        assert_eq!(GalleryScene::parse(scene.name()), Some(scene));
        assert!(!scene.description().is_empty());
    }
    assert_eq!(GalleryScene::parse("dock"), None);
}

#[test]
fn every_scene_passes_the_default_audit_for_every_preset_at_three_sizes() {
    let mut frames = 0;
    let mut layers = 0;
    for (preset, style) in presets_and_row_styles() {
        let look = GalleryLook::from_preset(preset).with_dock_rows(style);
        for viewport in SIZES {
            for scene in GalleryScene::ALL {
                let at = format!(
                    "{} {} {} {viewport:?}",
                    scene.name(),
                    style.as_str(),
                    preset.name
                );
                let frame = build_scene(scene, viewport, &look);
                assert!(frame.layers.iter().any(|l| l.main), "{at}: no main layer");
                for layer in &frame.layers {
                    let dl = &layer.draw_list;
                    validate_draw_list(dl).unwrap_or_else(|e| panic!("{at} {}: {e}", layer.name));
                    assert!(!dl.rects.is_empty(), "{at} {}: no rects", layer.name);
                    let texts =
                        dl.texts.len() + dl.clips.iter().map(|c| c.texts.len()).sum::<usize>();
                    assert!(texts > 0, "{at} {}: no text", layer.name);
                    assert!(
                        !dl.hit_boxes.is_empty(),
                        "{at} {}: no hit boxes",
                        layer.name
                    );
                    assert!(
                        contains([0.0, 0.0, viewport.0, viewport.1], layer.rect),
                        "{at} {}: outside the viewport at {:?}",
                        layer.name,
                        layer.rect
                    );
                    layers += 1;
                }
                let found = audit(&frame, &AuditConfig::default());
                assert_eq!(found.total, 0, "{at}: {:#?}", found.findings);
                assert!(
                    frame.crop[2] > 0.0 && frame.crop[3] > 0.0,
                    "{at}: empty crop"
                );
                assert!(
                    contains([0.0, 0.0, viewport.0, viewport.1], frame.crop),
                    "{at}: crop {:?} outside the viewport",
                    frame.crop
                );
                frames += 1;
            }
        }
    }
    // 12 presets in each of the 5 row styles, 3 sizes, 9 scenes; 17 layers a (preset, style,
    // size): 3 dock scenes of one layer, 5 of a dock under one more, and the title bars' dock
    // and three bars.
    assert_eq!(frames, 12 * DockRowStyle::ALL.len() * 3 * 9);
    assert_eq!(layers, 12 * DockRowStyle::ALL.len() * 3 * (3 + 5 * 2 + 4));
}

/// The strict audit adds two checks to the default one: no text is wider than the room it is
/// given (a builder fits what it does not control, `ThemeTokens::fit`), and no two hit boxes
/// overlap unless one holds the other.
#[test]
fn every_scene_passes_the_strict_audit_for_every_preset_at_three_sizes() {
    let mut texts = 0;
    for (preset, style) in presets_and_row_styles() {
        let look = GalleryLook::from_preset(preset).with_dock_rows(style);
        for viewport in SIZES {
            for scene in GalleryScene::ALL {
                let frame = build_scene(scene, viewport, &look);
                let found = audit(&frame, &AuditConfig::strict());
                assert_eq!(
                    found.total,
                    0,
                    "{} {} {} {viewport:?}: {:#?}",
                    scene.name(),
                    style.as_str(),
                    preset.name,
                    found.findings
                );
                texts += frame_texts(&frame).len();
            }
        }
    }
    assert!(texts > 12 * 4 * 3 * 600, "only {texts} texts audited");
}

#[test]
fn text_that_does_not_fit_ends_in_an_ellipsis_inside_its_room() {
    // (scene, layer, what the fixture says, how the text it is shown as starts).
    let long: [(GalleryScene, &str, &str, &str); 7] = [
        (
            GalleryScene::DockWorkspace,
            "dock",
            "cargo watch -x 'nextest run -p glyph-ui'",
            "cargo watch -x",
        ),
        (
            GalleryScene::DockApps,
            "dock",
            "· fuel exhausted in on_event after 2000000 steps",
            "· fuel exhausted",
        ),
        (
            GalleryScene::DockApps,
            "dock",
            "sketchbook: line 12: unknown function `stage::pin_window`",
            "sketchbook: line 12",
        ),
        (
            GalleryScene::TitleBars,
            "titlebar:11",
            "nvim src/dock/lists.rs",
            "nvim src/dock",
        ),
        (
            GalleryScene::TitleBars,
            "titlebar:11",
            "cargo watch -x 'nextest run -p glyph-ui'",
            "cargo watch",
        ),
        (
            GalleryScene::TitleBars,
            "titlebar:21",
            "atlas: refactor the api-gateway retry middleware and its tests",
            "atlas: refactor the api-gateway",
        ),
        (
            GalleryScene::TitleBars,
            "dock",
            "cargo watch -x 'nextest run -p glyph-ui'",
            "cargo watch -x",
        ),
    ];
    for (scene, name, whole, start) in long {
        let rep = scene_report(scene);
        let layer = layer(&rep, name);
        assert!(
            !layer.texts.iter().any(|t| t.text == whole),
            "{} {name}: {whole:?} is drawn whole",
            scene.name()
        );
        let shown = layer
            .texts
            .iter()
            .find(|t| t.text.starts_with(start) && t.text.ends_with('…'))
            .unwrap_or_else(|| panic!("{} {name}: nothing starts {start:?}", scene.name()));
        // What is kept is the text's own beginning, with no space left before the ellipsis.
        let kept = shown.text.trim_end_matches('…');
        assert!(whole.starts_with(kept), "{kept:?} of {whole:?}");
        assert!(!kept.ends_with(' '), "{:?}", shown.text);
        // It fits its room, and one more column would not.
        let room = shown.max_width.expect("a fitted text has a room");
        let width = drawn_width(shown);
        let advance = shown.font_px * NEON_ADVANCE_EM;
        assert!(width <= room + 0.02, "{:?}: {width} in {room}", shown.text);
        let dropped_space = whole[kept.len()..].starts_with(' ');
        assert!(
            width + advance > room || dropped_space,
            "{:?}: {width} leaves a column of {room}",
            shown.text
        );
    }
    // A text that fits is left alone.
    let rep = scene_report(GalleryScene::TitleBars);
    assert!(layer(&rep, "titlebar:22")
        .texts
        .iter()
        .any(|t| t.text == "birch"));
}

#[test]
fn an_audit_finding_names_its_layer_and_its_text() {
    let mut frame = build_scene(GalleryScene::PaletteSearch, SIZES[1], &dark());
    assert_eq!(audit(&frame, &AuditConfig::default()).total, 0);

    // A second hit box under an id the palette already uses, and a text run pushed off it.
    let palette = &mut frame.layers[1];
    assert_eq!(palette.name, "palette");
    let taken = palette.draw_list.hit_boxes[0].clone();
    palette.draw_list.hit_boxes.push(UiHitBox {
        id: taken.id.clone(),
        rect: taken.rect,
    });
    palette.draw_list.texts[0].pos = [-40.0, 10.0];
    let moved = palette.draw_list.texts[0].text.clone();

    let found = audit(&frame, &AuditConfig::default());
    assert_eq!(found.total, 2, "{:#?}", found.findings);
    assert_eq!(found.by_kind.get("duplicate_hit_id"), Some(&1));
    assert_eq!(found.by_kind.get("clip_violation"), Some(&1));
    assert!(found.findings.iter().all(|f| f.layer == "palette"));
    let clip = found
        .findings
        .iter()
        .find(|f| f.kind == "clip_violation")
        .expect("the clip finding");
    assert_eq!(clip.target, "text:0");
    assert_eq!(clip.text.as_deref(), Some(moved.as_str()));
}

#[test]
fn scenes_are_deterministic() {
    for scene in GalleryScene::ALL {
        let a = build_scene(scene, SIZES[1], &dark());
        let b = build_scene(scene, SIZES[1], &dark());
        assert_eq!(a, b, "{}", scene.name());
    }
}

#[test]
fn the_dock_is_a_full_height_rail_of_its_default_width_at_the_left_edge() {
    for viewport in SIZES {
        for scene in GalleryScene::ALL {
            let frame = build_scene(scene, viewport, &dark());
            let dock = &frame.layers[0];
            assert_eq!(dock.name, "dock");
            assert_eq!(dock.rect, [0.0, 0.0, DOCK_DEFAULT_WIDTH, viewport.1]);
            let is_dock_scene = matches!(
                scene,
                GalleryScene::DockWorkspace
                    | GalleryScene::DockWorkspaceHover
                    | GalleryScene::DockApps
            );
            assert_eq!(dock.main, is_dock_scene, "{}", scene.name());
            if is_dock_scene {
                assert_eq!(frame.layers.len(), 1);
                assert_eq!(frame.crop, dock.rect);
            }
        }
    }
    // On a narrow viewport the dock takes 45% at most, and never less than its minimum.
    assert_eq!(dock_width_for(480.0), 216.0);
    assert_eq!(dock_width_for(300.0), DOCK_MIN_WIDTH);
    assert_eq!(dock_width_for(1024.0), DOCK_DEFAULT_WIDTH);
    // Narrower than the narrowest dock allows: four fifths of the viewport, as Stage gives.
    assert_eq!(dock_width_for(200.0), 160.0);
    assert_eq!(dock_width_for(1.0), 1.0);
}

#[test]
fn a_modal_covers_the_viewport_and_its_crop_is_its_card() {
    let look = dark();
    for viewport in SIZES {
        for (scene, model) in [
            (
                GalleryScene::PaletteBrowse,
                fixtures::palette_browse_model(),
            ),
            (
                GalleryScene::PaletteSearch,
                fixtures::palette_search_model(),
            ),
            (
                GalleryScene::PaletteRename,
                fixtures::palette_rename_model(),
            ),
        ] {
            let frame = build_scene(scene, viewport, &look);
            let palette = &frame.layers[1];
            assert_eq!(palette.rect, [0.0, 0.0, viewport.0, viewport.1]);
            // The card, by the palette's own metrics, with the crop's 12 px around it.
            let card = palette_list_metrics(&model, viewport, &look.theme).card_rect;
            assert_eq!(
                frame.crop,
                [
                    card[0] - 12.0,
                    card[1] - 12.0,
                    card[2] + 24.0,
                    card[3] + 24.0
                ],
                "{} {viewport:?}",
                scene.name()
            );
            // Centered across, and whole.
            assert!((card[0] + card[2] * 0.5 - viewport.0 * 0.5).abs() <= 1.0);
            assert!(contains([0.0, 0.0, viewport.0, viewport.1], card));
        }

        let frame = build_scene(GalleryScene::SpawnAgent, viewport, &look);
        let modal = &frame.layers[1];
        assert_eq!(modal.name, "spawn-modal");
        assert_eq!(modal.rect, [0.0, 0.0, viewport.0, viewport.1]);
        // The spawn card is centered both ways, and every control is on it.
        let crop = frame.crop;
        assert!((crop[0] + crop[2] * 0.5 - viewport.0 * 0.5).abs() <= 1.0);
        assert!((crop[1] + crop[3] * 0.5 - viewport.1 * 0.5).abs() <= 1.0);
        assert!(crop[2] < viewport.0 && crop[3] < viewport.1);
        let rep = report(&frame, &AuditConfig::default());
        let submit = rep
            .hit_rect("spawn-modal", "spawn:submit")
            .expect("the submit button");
        assert!(contains(crop, submit), "{submit:?} outside {crop:?}");
    }
}

#[test]
fn the_context_menu_opens_at_the_row_it_is_for() {
    for viewport in SIZES {
        let frame = build_scene(GalleryScene::ContextMenu, viewport, &dark());
        let rep = report(&frame, &AuditConfig::default());
        let row = rep
            .hit_rect(
                "dock",
                &format!("dock:attach:{}", fixtures::CONTEXT_MENU_TERMINAL),
            )
            .expect("the agent's dock row is visible at every gallery size");
        let menu = frame.layers[1].rect;
        // The pointer is on the row and the menu hangs from it: down where there is room below
        // (the two larger sizes), up where there is not.
        let corner_y = if viewport.1 > 640.0 {
            menu[1]
        } else {
            menu[1] + menu[3]
        };
        assert!(
            contains(row, [menu[0], corner_y, 0.0, 0.0]),
            "{menu:?} not on {row:?}"
        );
        assert!(contains([0.0, 0.0, viewport.0, viewport.1], menu));
        // The selected row and the kill row are addressable, the disabled Copy row is not.
        assert!(rep.hit_rect("context-menu", "ctx:2").is_some());
        assert!(rep.hit_rect("context-menu", "ctx:7").is_some());
        assert!(rep.hit_rect("context-menu", "ctx:0").is_none());
    }
}

#[test]
fn title_bars_sit_on_three_windows_right_of_the_dock() {
    for viewport in SIZES {
        let frame = build_scene(GalleryScene::TitleBars, viewport, &dark());
        let rep = report(&frame, &AuditConfig::default());
        let bars: Vec<&GalleryLayer> = frame.layers.iter().filter(|l| l.window.is_some()).collect();
        assert_eq!(bars.len(), 3);
        let work = [
            DOCK_DEFAULT_WIDTH + WM_GAP,
            WM_GAP,
            viewport.0 - DOCK_DEFAULT_WIDTH - WM_GAP * 2.0,
            viewport.1 - WM_GAP * 2.0,
        ];
        for bar in &bars {
            let window = bar.window.as_ref().expect("a window");
            assert!(
                contains(work, window.rect),
                "{:?} outside {work:?}",
                window.rect
            );
            // The bar spans the window's top edge.
            assert_eq!(bar.rect[..3], window.rect[..3]);
            assert_eq!(bar.rect[3], dark().theme.titlebar_height);
            // Its close button is addressable, in viewport coordinates, on the bar.
            let close = rep
                .hit_rect(&bar.name, &format!("close:{}", window.id))
                .expect("a close button");
            assert!(
                contains(bar.rect, close),
                "{close:?} outside {:?}",
                bar.rect
            );
        }
        // No two windows overlap: they are a gap apart.
        for (i, a) in bars.iter().enumerate() {
            for b in &bars[i + 1..] {
                let (a, b) = (
                    a.window.as_ref().unwrap().rect,
                    b.window.as_ref().unwrap().rect,
                );
                let apart_x =
                    a[0] + a[2] + WM_GAP <= b[0] + 0.01 || b[0] + b[2] + WM_GAP <= a[0] + 0.01;
                let apart_y =
                    a[1] + a[3] + WM_GAP <= b[1] + 0.01 || b[1] + b[3] + WM_GAP <= a[1] + 0.01;
                assert!(apart_x || apart_y, "{a:?} and {b:?}");
            }
        }
        assert_eq!(
            bars.iter()
                .filter(|b| b.window.as_ref().unwrap().focused)
                .count(),
            1
        );
        assert_eq!(
            bars.iter()
                .filter(|b| b.window.as_ref().unwrap().urgent)
                .count(),
            1
        );
        // Two of them are tabbed columns.
        assert!(rep.hit_rect("titlebar:11", "tab:12").is_some());
        assert!(rep.hit_rect("titlebar:22", "tab:24").is_some());
        assert!(rep.hit_rect("titlebar:21", "tab:21").is_none());
    }
}

#[test]
fn a_report_places_every_element_in_the_viewport_and_serializes() {
    let viewport = SIZES[1];
    let frame = build_scene(GalleryScene::ContextMenu, viewport, &dark());
    let rep = report(&frame, &AuditConfig::strict());
    assert_eq!(rep.scene, "context-menu");
    assert_eq!(rep.viewport, [viewport.0, viewport.1]);
    assert_eq!(rep.layers.len(), 2);

    // An element's place is its layer's origin plus its place in the draw list.
    let menu = &frame.layers[1];
    let local = menu
        .draw_list
        .hit_boxes
        .iter()
        .find(|hb| hb.id == "ctx:2")
        .expect("the Rename row")
        .rect;
    assert!(menu.rect[0] > 0.0 && menu.rect[1] > 0.0);
    assert_eq!(
        rep.hit_rect("context-menu", "ctx:2"),
        Some([
            menu.rect[0] + local[0],
            menu.rect[1] + local[1],
            local[2],
            local[3]
        ])
    );
    let title = &rep.layers[1].texts[0];
    assert_eq!(title.text, "atlas · agents/4");
    assert_eq!(
        title.pos,
        [
            menu.rect[0] + menu.draw_list.texts[0].pos[0],
            menu.rect[1] + menu.draw_list.texts[0].pos[1]
        ]
    );
    assert!(title.color.starts_with('#') && title.clip.is_none());

    // The dock's list rows are clipped to their scroll viewport, and say so.
    let dock = &rep.layers[0];
    let row = dock
        .texts
        .iter()
        .find(|t| t.text == "atlas")
        .expect("the agent's row");
    let clip = row.clip.expect("a list row's clip");
    assert!(contains(frame.layers[0].rect, clip));
    assert!(row.pos[1] >= clip[1] && row.pos[1] <= clip[1] + clip[3]);
    let counted = dock.boxes.len();
    let dl = &frame.layers[0].draw_list;
    assert_eq!(
        counted,
        dl.rects.len() + dl.clips.iter().map(|c| c.rects.len()).sum::<usize>()
    );
    assert!(dl.clips.iter().any(|c| !c.rects.is_empty()));

    let json = serde_json::to_value(&rep).expect("a report serializes");
    assert_eq!(json["layers"][1]["name"], "context-menu");
    assert_eq!(json["audit"]["total"], rep.audit.total);
    assert_eq!(
        json["audit"]["findings"].as_array().map(Vec::len),
        Some(rep.audit.total)
    );
    assert_eq!(
        json["layers"][1]["hit_boxes"].as_array().map(Vec::len),
        Some(7)
    );
    // Unclipped text has no `clip` key at all.
    assert!(json["layers"][1]["texts"][0].get("clip").is_none());
}

#[test]
fn the_busy_day_is_what_the_fixtures_say_it_is() {
    let dock = fixtures::dock_workspace_model();
    assert_eq!(dock.workspaces.len(), 4);
    assert_eq!(dock.workspaces.iter().filter(|w| w.2).count(), 1);

    let windows: Vec<_> = dock
        .surfaces
        .iter()
        .chain(
            dock.hidden_terminals
                .iter()
                .filter_map(|e| e.window.as_ref()),
        )
        .collect();
    assert_eq!(windows.len(), dock.window_count);
    let ids: BTreeSet<u64> = windows.iter().map(|w| w.window_id).collect();
    assert_eq!(ids.len(), windows.len(), "window ids repeat");
    assert_eq!(windows.iter().filter(|w| w.focused).count(), 1);
    assert_eq!(windows.iter().filter(|w| w.urgent).count(), 1);
    assert_eq!(windows.iter().filter(|w| w.floating).count(), 1);
    assert!(windows.iter().any(|w| !w.on_active_workspace));
    // The urgent window's workspace is the one drawn urgent.
    let urgent = windows.iter().find(|w| w.urgent).expect("an urgent window");
    assert!(dock
        .workspaces
        .iter()
        .any(|w| w.0 == urgent.workspace_id && w.3));
    let focused = windows
        .iter()
        .find(|w| w.focused)
        .expect("a focused window");
    assert_eq!(dock.focused_title, focused.title);

    let machines: Vec<_> = dock
        .hidden_terminals
        .iter()
        .filter(|e| e.machine.is_some())
        .collect();
    assert_eq!(
        machines
            .iter()
            .map(|m| (m.is_local, m.open))
            .collect::<Vec<_>>(),
        [(true, true), (false, true), (false, false)]
    );
    let pills: BTreeSet<&str> = dock
        .hidden_terminals
        .iter()
        .filter_map(|e| e.status_badge.as_ref())
        .map(|(label, _)| label.rsplit(' ').next().unwrap_or(label))
        .collect();
    assert_eq!(pills, BTreeSet::from(["ERROR", "IDLE", "RUN", "WAIT"]));
    let tucked: usize = dock.hidden_terminals.iter().map(|e| e.hidden_count).sum();
    assert_eq!(tucked, dock.hidden_terminal_count);
    assert_eq!(tucked, 7);
    // Dock keys are unique: they become hit ids.
    let keys: BTreeSet<&str> = dock
        .hidden_terminals
        .iter()
        .map(|e| e.termd_id.as_str())
        .collect();
    assert_eq!(keys.len(), dock.hidden_terminals.len());

    let apps = fixtures::dock_apps_model();
    let state = |a: &crate::dock::DockLiveAppEntry| (a.enabled, a.faulted);
    let states: Vec<_> = apps.live_apps.iter().map(state).collect();
    assert_eq!(
        states,
        [(true, false), (true, false), (false, false), (true, true)]
    );
    assert_eq!(apps.live_summary.total_count, apps.live_apps.len());
    assert_eq!(
        apps.live_summary.running_count,
        apps.live_apps
            .iter()
            .filter(|a| a.enabled && !a.faulted)
            .count()
    );

    let items = |m: &PaletteModel| {
        m.entries
            .iter()
            .filter(|e| matches!(e, crate::palette::PaletteEntry::Item { .. }))
            .count()
    };
    let browse = fixtures::palette_browse_model();
    assert!(browse.query.is_empty() && !browse.show_category_tags);
    assert_eq!(
        browse.entries.len() - items(&browse),
        4,
        "four section headers"
    );
    let search = fixtures::palette_search_model();
    assert_eq!((items(&search), search.filtered_count), (8, 8));
    assert!(search.show_category_tags && !search.query.is_empty());
    assert!(search.entries.iter().all(|e| matches!(
        e,
        crate::palette::PaletteEntry::Item { category, shortcut, glyph, .. }
            if !category.is_empty() && !shortcut.is_empty() && !glyph.is_empty()
    )));
    // Both show Stage's seven scopes, every scope chosen; every browsed item has a glyph.
    for model in [&browse, &search] {
        let ids: Vec<&str> = model.scopes.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["all", "recent", "fleet", "layout", "view", "repos", "run"]
        );
        let active: Vec<&str> = model
            .scopes
            .iter()
            .filter(|c| c.active)
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(active, ["all"]);
        assert!(model.footer_hint.is_empty(), "the keycap footer");
    }
    assert!(browse.entries.iter().all(|e| match e {
        crate::palette::PaletteEntry::Item { glyph, .. } => !glyph.is_empty(),
        crate::palette::PaletteEntry::Header(_) => true,
    }));
    assert!(fixtures::palette_rename_model().rename_mode);

    let spawn = fixtures::spawn_agent_model();
    assert_eq!(spawn.mode, crate::spawn_modal::SpawnMode::Agent);
    assert_eq!(spawn.hosts.len(), 3);
    assert!(spawn.selected_host_is_local());
    assert!(!spawn.harnesses.is_empty() && !spawn.models.is_empty());
    assert!(!spawn.roster_loading && spawn.roster_error.is_none());

    let bars = fixtures::window_fixtures();
    assert_eq!(bars.len(), 3);
    assert_eq!(
        bars.iter().filter(|b| b.title_bar.tabs.len() > 1).count(),
        2
    );
}

#[test]
fn no_scene_shows_a_home_directory_or_an_address() {
    // The home prefixes are put together here, so this file holds no such path itself.
    let homes = ["home", "Users"].map(|dir| format!("/{dir}/"));
    let mut seen = 0;
    for scene in GalleryScene::ALL {
        for text in frame_texts(&build_scene(scene, SIZES[1], &dark())) {
            for home in &homes {
                assert!(!text.contains(home.as_str()), "{}: {text:?}", scene.name());
            }
            // An address is `user@host`: an `@` right after a name. One that starts a word
            // (`@build`, the palette's `@agents`) is not.
            let address = text.char_indices().any(|(i, c)| {
                c == '@' && text[..i].chars().last().is_some_and(char::is_alphanumeric)
            });
            assert!(!address, "{}: {text:?}", scene.name());
            seen += 1;
        }
    }
    assert!(seen > 300, "only {seen} texts checked");
}

/// Monaspace Neon's advance in em, as `glyph-compose` reads it off the font
/// (`fonts::tests::glyph_ui_measures_text_with_the_default_familys_advance` holds the two
/// together): what a text of `cols` columns is as wide as when drawn.
const NEON_ADVANCE_EM: f32 = 0.541_484_7;

/// The drawn width of a text element.
pub(super) fn drawn_width(t: &TextElement) -> f32 {
    crate::display_width::display_width(&t.text) as f32 * t.font_px * NEON_ADVANCE_EM
}

pub(super) fn layer<'a>(rep: &'a SceneReport, name: &str) -> &'a LayerReport {
    rep.layers
        .iter()
        .find(|l| l.name == name)
        .unwrap_or_else(|| panic!("no layer {name}"))
}

fn text<'a>(layer: &'a LayerReport, text: &str) -> &'a TextElement {
    layer
        .texts
        .iter()
        .find(|t| t.text == text)
        .unwrap_or_else(|| panic!("{}: no text {text:?}", layer.name))
}

fn scene_report(scene: GalleryScene) -> SceneReport {
    report(
        &build_scene(scene, SIZES[1], &dark()),
        &AuditConfig::default(),
    )
}

#[test]
fn a_caret_sits_on_the_text_it_follows() {
    // (scene, layer, the text before the caret): the caret is the layer's one 1.5 px box.
    for (scene, name, before) in [
        (GalleryScene::PaletteSearch, "palette", "tog"),
        (GalleryScene::PaletteRename, "palette", "api gateway logs"),
        (GalleryScene::SpawnAgent, "spawn-modal", "api-refactor"),
    ] {
        let rep = scene_report(scene);
        let layer = layer(&rep, name);
        let carets: Vec<_> = layer
            .boxes
            .iter()
            .filter(|b| (b.rect[2] - 1.5).abs() < 0.01)
            .collect();
        assert_eq!(carets.len(), 1, "{}: {carets:?}", scene.name());
        let t = text(layer, before);
        let end = t.pos[0] + drawn_width(t);
        let off = carets[0].rect[0] - end;
        assert!(
            off.abs() <= 0.5,
            "{}: the caret is {off} px from the end of {before:?}",
            scene.name()
        );
    }
}

#[test]
fn a_label_is_centred_in_its_pill() {
    // (scene, layer, labels that sit alone in a pill, a keycap or a button).
    let pills: [(GalleryScene, &str, &[&str]); 6] = [
        (
            GalleryScene::DockWorkspace,
            "dock",
            &[
                "Workspace",
                "Apps",
                "main",
                "build",
                "review",
                "scratch",
                "+ New",
                "Cmd",
                "Settings",
                "Host",
                "Hidden 7",
                "APP",
                "REPO",
                "@build",
                "RUN",
                "WAIT",
                "ERROR",
                "DESK",
                "VIRT",
                "stop",
                "+",
                "×",
                "->",
                "<<",
            ],
        ),
        (
            GalleryScene::DockApps,
            "dock",
            &["On", "Off", "Err", "Kept", "Kept*", "Keep", "×"],
        ),
        (
            GalleryScene::PaletteBrowse,
            "palette",
            &[
                "Super", "T", "Shift", "D", "Enter", "All", "Recent", "Layout", "↑↓", "↵", "⇥",
                "esc",
            ],
        ),
        (
            GalleryScene::PaletteSearch,
            "palette",
            &["Super", "O", "Shift", "F", "Enter", "F1", "All", "Recent"],
        ),
        (
            GalleryScene::SpawnAgent,
            "spawn-modal",
            &[
                "Agent",
                "Shell",
                "×",
                "buildbox · 2",
                "Codex · 4",
                "+ custom",
                "Refresh",
                "medium",
                "large-preview",
                "high",
                "xhigh",
                "~/dev/stage",
            ],
        ),
        (
            GalleryScene::TitleBars,
            "titlebar:22",
            &["glyph.terminal", "WAIT", "×"],
        ),
    ];
    let mut checked = 0;
    for (scene, name, labels) in pills {
        let rep = if scene == GalleryScene::DockWorkspace {
            report(
                &build_scene(
                    scene,
                    SIZES[1],
                    &dark().with_dock_rows(DockRowStyle::Classic),
                ),
                &AuditConfig::default(),
            )
        } else {
            scene_report(scene)
        };
        let layer = layer(&rep, name);
        for label in labels {
            for t in layer.texts.iter().filter(|t| t.text == *label) {
                let w = drawn_width(t);
                let middle = [t.pos[0] + w * 0.5, t.pos[1] + t.font_px * 0.5];
                // What it sits in: the smallest box or hit box under it (a quiet button is
                // drawn without a box).
                let holds = |r: &[f32; 4]| {
                    middle[0] >= r[0]
                        && middle[0] <= r[0] + r[2]
                        && middle[1] >= r[1]
                        && middle[1] <= r[1] + r[3]
                };
                let pill = layer
                    .boxes
                    .iter()
                    .map(|b| b.rect)
                    .chain(layer.hit_boxes.iter().map(|h| h.rect))
                    .filter(holds)
                    .min_by(|a, b| (a[2] * a[3]).total_cmp(&(b[2] * b[3])))
                    .expect("something under the label");
                let left = t.pos[0] - pill[0];
                let right = pill[0] + pill[2] - (t.pos[0] + w);
                assert!(
                    left > 0.0 && (left - right).abs() <= 1.0,
                    "{} {label:?}: {left} px left of it, {right} px right, in {pill:?}",
                    scene.name()
                );
                checked += 1;
            }
            assert!(
                layer.texts.iter().any(|t| t.text == *label),
                "{}: no {label:?}",
                scene.name()
            );
        }
    }
    assert!(checked >= 70, "only {checked} labels checked");
}

#[test]
fn right_aligned_text_reaches_its_edge() {
    let ends = |t: &TextElement| t.pos[0] + drawn_width(t);

    // The palette's count ends where the keycaps under it end.
    let rep = scene_report(GalleryScene::PaletteSearch);
    let palette = layer(&rep, "palette");
    let keycap = text(palette, "O");
    let keycap_box = palette
        .box_at([keycap.pos[0] + 1.0, keycap.pos[1] + 1.0])
        .expect("the keycap")
        .rect;
    let count_end = ends(text(palette, "8 / 41"));
    assert!(
        (count_end - (keycap_box[0] + keycap_box[2])).abs() <= 1.0,
        "{count_end}"
    );

    // The dock's section counts end at its column's right edge, where the header ends.
    let rep = report(
        &build_scene(
            GalleryScene::DockWorkspace,
            SIZES[1],
            &dark().with_dock_rows(DockRowStyle::Classic),
        ),
        &AuditConfig::default(),
    );
    let dock = layer(&rep, "dock");
    let header = rep.hit_rect("dock", "dock:drag_move").expect("the header");
    let column_end = header[0] + header[2];
    for meta in ["10 win", "2"] {
        let end = ends(text(dock, meta));
        assert!(
            (end - column_end).abs() <= 1.0,
            "{meta:?} ends at {end}, the column at {column_end}"
        );
    }
    // A cwd ends 4 px before what follows it at the row's end.
    let cwd_end = ends(text(dock, "…/release"));
    let close = rep
        .hit_rect("dock", "dock:close:31")
        .expect("its close button");
    assert!(
        (close[0] - cwd_end - 4.0).abs() <= 1.0,
        "{cwd_end} then {close:?}"
    );

    // The context menu's hint ends at the same inset its labels start at.
    let rep = scene_report(GalleryScene::ContextMenu);
    let menu = layer(&rep, "context-menu");
    let label = text(menu, "Kill Terminal");
    let hint_end = ends(text(menu, "click 2×"));
    let inset = label.pos[0] - menu.rect[0];
    assert!(
        (menu.rect[0] + menu.rect[2] - hint_end - inset).abs() <= 1.0,
        "{hint_end}"
    );
}

#[test]
fn a_card_over_other_chrome_is_opaque() {
    // (scene, layer, a hit box on the card): the card is the largest box under that point
    // that is not the layer's scrim.
    for (scene, name, on_card) in [
        (GalleryScene::DockWorkspace, "dock", "dock:drag_move"),
        (GalleryScene::PaletteBrowse, "palette", "palette:0"),
        (GalleryScene::SpawnAgent, "spawn-modal", "spawn:submit"),
        (GalleryScene::ContextMenu, "context-menu", "ctx:2"),
    ] {
        for preset in &THEME_PRESETS {
            let frame = build_scene(scene, SIZES[1], &GalleryLook::from_preset(preset));
            let rep = report(&frame, &AuditConfig::default());
            let layer = layer(&rep, name);
            let at = rep.hit_rect(name, on_card).expect("a hit box on the card");
            let at = [at[0] + 1.0, at[1] + 1.0];
            let scrimmed = matches!(
                scene,
                GalleryScene::PaletteBrowse | GalleryScene::SpawnAgent
            );
            let card = layer
                .boxes
                .iter()
                .filter(|b| {
                    let [x, y, w, h] = b.rect;
                    at[0] >= x && at[0] <= x + w && at[1] >= y && at[1] <= y + h
                })
                .filter(|b| !scrimmed || b.rect[2] < layer.rect[2] - 1.0)
                .max_by(|a, b| (a.rect[2] * a.rect[3]).total_cmp(&(b.rect[2] * b.rect[3])))
                .expect("a card");
            // `#rrggbb`: an opaque fill has no alpha pair.
            assert_eq!(
                card.fill.len(),
                7,
                "{} {}: the card is filled {}",
                scene.name(),
                preset.name,
                card.fill
            );
        }
    }
}

#[test]
fn a_status_pill_is_never_cut_and_an_error_is_urgent() {
    use crate::dock::build_dock_sidebar;
    let statuses = ["RUN", "WAIT", "IDLE", "ERROR"];
    for preset in &THEME_PRESETS {
        let theme = (preset.build_tokens)();
        let urgent = theme.border_urgent.with_alpha(0.95).to_hex();
        for width in [180.0, 200.0, 240.0, 320.0, 480.0] {
            let mut model = fixtures::dock_workspace_model();
            model.row_style = DockRowStyle::Classic;
            let dl = build_dock_sidebar(&model, (width, 900.0), &theme);
            let pills: Vec<_> = dl
                .clips
                .iter()
                .flat_map(|c| &c.texts)
                .filter(|t| statuses.iter().any(|s| t.text.ends_with(s)))
                .collect();
            // Every agent's status is there, whole: alone, or after its agent's name.
            let shown: BTreeSet<&str> = pills.iter().map(|t| t.text.as_str()).collect();
            for status in statuses {
                let named = format!("cedar: {status}");
                assert!(
                    shown.contains(status) || shown.contains(named.as_str()),
                    "{} at {width}: no {status} in {shown:?}",
                    preset.name
                );
            }
            assert_eq!(pills.len(), 4, "{} at {width}: {shown:?}", preset.name);
            // The name goes when the row is short of room, and comes back when it is not.
            assert_eq!(
                shown.contains("cedar: IDLE"),
                width >= 240.0,
                "at {width}: {shown:?}"
            );
            let error = pills
                .iter()
                .find(|t| t.text == "ERROR")
                .expect("the error pill");
            assert_eq!(Color(error.color).to_hex(), urgent, "{}", preset.name);
        }
    }
}

#[test]
fn an_urgent_row_is_tinted_and_railed_and_its_pill_keeps_its_colour() {
    let rep = report(
        &build_scene(
            GalleryScene::DockWorkspace,
            SIZES[1],
            &dark().with_dock_rows(DockRowStyle::Classic),
        ),
        &AuditConfig::default(),
    );
    let dock = layer(&rep, "dock");
    let row = rep
        .hit_rect("dock", "dock:attach:agents/5")
        .expect("the urgent agent's row");
    let on_row: Vec<_> = dock
        .boxes
        .iter()
        .filter(|b| contains(row, b.rect))
        .collect();
    // The row itself: the urgent colour at a few percent, where a pill is at 16.
    let fill = on_row
        .iter()
        .find(|b| b.rect == row)
        .expect("the row's box");
    let alpha = u8::from_str_radix(&fill.fill[7..], 16).expect("a translucent fill");
    assert!((6..=16).contains(&alpha), "the row is filled {}", fill.fill);
    assert!(fill
        .fill
        .starts_with(&dark().theme.border_urgent.to_hex()[..7]));
    // Its rail: 2 px wide at its left edge, in the urgent colour at full strength.
    let rail = on_row.iter().find(|b| b.rect[2] == 2.0).expect("a rail");
    assert!(rail.rect[0] - row[0] <= 3.0);
    assert_eq!(rail.fill, dark().theme.border_urgent.to_hex());
    // Its pill is the waiting amber, not the row's red.
    let pill = dock
        .texts
        .iter()
        .find(|t| t.text == "WAIT" && t.pos[1] > row[1] && t.pos[1] < row[1] + row[3])
        .expect("the row's pill");
    assert_eq!(pill.color, "#f2ad2ef2");
}

#[test]
fn a_title_bars_status_pill_drops_the_name_before_the_status() {
    let mut model = fixtures::window_fixtures().remove(1).title_bar;
    model.status_badge = Some(("cedar: WAIT".to_owned(), [0.95, 0.68, 0.18, 1.0]));
    let theme = dark().theme;
    let shown = |width: f32| {
        let dl = build_title_bar(&model, width, &theme);
        dl.texts
            .iter()
            .find(|t| t.text.ends_with("WAIT"))
            .map(|t| {
                (
                    t.text.clone(),
                    t.max_width.unwrap_or(0.0),
                    theme.text_width(&t.text, t.font_px),
                )
            })
            .expect("a status pill")
    };
    assert_eq!(shown(640.0).0, "cedar: WAIT");
    for narrow in [240.0, 160.0, 120.0] {
        let (text, room, width) = shown(narrow);
        assert_eq!(text, "WAIT", "at {narrow}");
        assert!(width <= room, "at {narrow}: {width} in {room}");
    }
}

#[test]
fn the_groups_tree_indents_with_depth_and_each_depth_has_one_left_edge() {
    let rep = report(
        &build_scene(
            GalleryScene::DockWorkspace,
            SIZES[1],
            &dark().with_dock_rows(DockRowStyle::Classic),
        ),
        &AuditConfig::default(),
    );
    let dock = layer(&rep, "dock");
    // Where a row's own text starts: the leftmost text on the row that is not a chevron.
    let starts = |prefix: &str| -> Vec<(f32, f32, f32)> {
        dock.hit_boxes
            .iter()
            .filter(|h| h.id.starts_with(prefix))
            .map(|h| {
                let on_row = dock
                    .texts
                    .iter()
                    .filter(|t| t.pos[1] >= h.rect[1] && t.pos[1] <= h.rect[1] + h.rect[3]);
                let chevron = on_row
                    .clone()
                    .filter(|t| t.text == "▾" || t.text == "▸")
                    .map(|t| t.pos[0])
                    .fold(f32::NAN, f32::min);
                let label = on_row
                    .filter(|t| t.text != "▾" && t.text != "▸")
                    .min_by(|a, b| a.pos[0].total_cmp(&b.pos[0]))
                    .expect("a label on the row");
                (chevron, label.pos[0], label.font_px)
            })
            .collect()
    };
    let machines = starts("dock:machine:");
    let groups = starts("dock:group:");
    let terminals = starts("dock:attach:");
    assert_eq!((machines.len(), groups.len(), terminals.len()), (3, 5, 8));
    // One edge per depth.
    for rows in [&machines, &groups, &terminals] {
        for row in rows.iter() {
            assert_eq!(row.1, rows[0].1, "{rows:?}");
            assert!(row.0.is_nan() || row.0 == rows[0].0, "{rows:?}");
        }
    }
    let (machine, group, terminal) = (machines[0], groups[0], terminals[0]);
    // Each level is a step further in: a group's chevron is under its machine's name, and a
    // terminal's title under its group's name.
    assert!(machine.0 < machine.1, "{machine:?}");
    assert_eq!(group.0, machine.1);
    assert!(group.0 < group.1);
    assert_eq!(terminal.1, group.1);
    assert!(terminal.0.is_nan(), "a terminal has no chevron");
    // The machine's name is not the smallest line of the tree.
    assert!(
        machine.2 >= group.2 && machine.2 >= terminal.2,
        "{machine:?} {group:?}"
    );
}

#[test]
fn the_palettes_keycaps_share_an_edge_and_its_glyphs_a_column() {
    let rep = scene_report(GalleryScene::PaletteSearch);
    let palette = layer(&rep, "palette");
    // A scope row says what a category tag would: there are none.
    for category in ["View & Workspaces", "Windows & Layout", "Apps & Stage"] {
        assert!(
            !palette.texts.iter().any(|t| t.text == category),
            "{category}"
        );
    }
    let row_of = |t: &TextElement| {
        rep.layers
            .iter()
            .find(|l| l.name == "palette")
            .and_then(|l| {
                l.hit_boxes.iter().find(|h| {
                    h.id.strip_prefix("palette:")
                        .is_some_and(|i| i.chars().all(|c| c.is_ascii_digit()))
                        && t.pos[1] >= h.rect[1]
                        && t.pos[1] <= h.rect[1] + h.rect[3]
                })
            })
            .map(|h| h.rect)
    };
    let pill = |t: &TextElement| {
        palette
            .box_at([t.pos[0] + 1.0, t.pos[1] + 1.0])
            .expect("a keycap")
            .rect
    };
    // Each row's last keycap (`O`, `Enter`, `F`, `E`, `3`, `B`, `M`, `F1`) ends at one edge.
    let last_keys = ["O", "Enter", "F", "E", "3", "B", "M", "F1"];
    let ends: Vec<f32> = last_keys
        .iter()
        .map(|k| {
            let t = text(palette, k);
            assert!(row_of(t).is_some(), "{k} is on a row");
            let r = pill(t);
            r[0] + r[2]
        })
        .collect();
    for (k, end) in last_keys.iter().zip(&ends) {
        assert!(
            (end - ends[0]).abs() <= 0.01,
            "{k} ends at {end}, not {}",
            ends[0]
        );
    }
    // The glyphs share a centre, and the labels one left edge after them.
    let glyphs = ["▦", "▢", "❐", "▤", "◐", "▥", "◫", "◔"];
    let centre = |t: &TextElement| t.pos[0] + drawn_width(t) * 0.5;
    let c0 = centre(text(palette, glyphs[0]));
    for g in glyphs {
        assert!((centre(text(palette, g)) - c0).abs() <= 0.01, "{g}");
    }
    let labels = ["Toggle Overview", "Toggle Fullscreen", "Toggle Perf HUD"];
    let x0 = text(palette, labels[0]).pos[0];
    for l in labels {
        assert_eq!(text(palette, l).pos[0], x0, "{l}");
    }
    assert!(x0 > c0 + 9.0);
    // And the query starts where the labels do.
    assert_eq!(text(palette, "tog").pos[0], x0);
}

#[test]
fn the_palettes_card_is_as_tall_as_what_it_lists() {
    use crate::palette::{PALETTE_DEFAULT_HEIGHT, PALETTE_MIN_HEIGHT};
    let theme = dark().theme;
    let card = |model: &PaletteModel| palette_list_metrics(model, SIZES[1], &theme);

    // Browsing, the list is longer than the card: the card is its configured height.
    let browse = card(&fixtures::palette_browse_model());
    assert_eq!(browse.card_rect[3], PALETTE_DEFAULT_HEIGHT);
    assert!(browse.max_scroll_px > 0.0);

    // Eight hits: the card ends right under them, with nothing to scroll.
    let model = fixtures::palette_search_model();
    let search = card(&model);
    assert!(
        search.card_rect[3] < PALETTE_DEFAULT_HEIGHT - 120.0,
        "{:?}",
        search.card_rect
    );
    assert!(search.card_rect[3] >= PALETTE_MIN_HEIGHT);
    assert_eq!(search.max_scroll_px, 0.0);
    assert_eq!(search.viewport_rect[3], search.content_height);
    let rep = scene_report(GalleryScene::PaletteSearch);
    let last = rep.hit_rect("palette", "palette:7").expect("the last hit");
    let list_end = search.viewport_rect[1] + search.viewport_rect[3];
    assert!(
        (list_end - (last[1] + last[3]) - 6.0).abs() <= 0.5,
        "{last:?} in {list_end}"
    );

    // One hit: its minimum height, not a sliver. Many: its configured height again.
    let mut one = model.clone();
    one.entries.truncate(1);
    assert_eq!(card(&one).card_rect[3], PALETTE_MIN_HEIGHT);
    let mut many = model.clone();
    let row = many.entries[0].clone();
    many.entries = (0..40)
        .map(|index| match &row {
            crate::palette::PaletteEntry::Item {
                label,
                category,
                shortcut,
                glyph,
                ..
            } => crate::palette::PaletteEntry::Item {
                index,
                label: label.clone(),
                category: category.clone(),
                shortcut: shortcut.clone(),
                glyph: glyph.clone(),
            },
            header => header.clone(),
        })
        .collect();
    assert_eq!(card(&many).card_rect[3], PALETTE_DEFAULT_HEIGHT);

    // The rename prompt stays as compact as it was: shorter than the minimum.
    assert!(card(&fixtures::palette_rename_model()).card_rect[3] < PALETTE_MIN_HEIGHT);
}

#[test]
fn the_palettes_placeholder_starts_after_its_caret() {
    let rep = scene_report(GalleryScene::PaletteBrowse);
    let palette = layer(&rep, "palette");
    let caret = palette
        .boxes
        .iter()
        .find(|b| (b.rect[2] - 1.5).abs() < 0.01)
        .expect("the caret")
        .rect;
    let placeholder = palette
        .texts
        .iter()
        .find(|t| t.text.starts_with("Search commands, @agents"))
        .expect("the placeholder");
    let gap = placeholder.pos[0] - (caret[0] + caret[2]);
    assert!(
        (3.0..=6.0).contains(&gap),
        "the placeholder starts {gap} px after the caret"
    );
}

#[test]
fn window_rows_share_a_title_edge_whatever_their_kind() {
    let rep = report(
        &build_scene(
            GalleryScene::DockWorkspace,
            SIZES[1],
            &dark().with_dock_rows(DockRowStyle::Classic),
        ),
        &AuditConfig::default(),
    );
    let dock = layer(&rep, "dock");
    let (app, repo) = (text(dock, "APP"), text(dock, "REPO"));
    let pill = |t: &TextElement| {
        dock.box_at([t.pos[0] + 1.0, t.pos[1] + 1.0])
            .expect("a badge")
            .rect
    };
    // The badges are one column, and the titles after them start together.
    assert_eq!((pill(app)[0], pill(app)[2]), (pill(repo)[0], pill(repo)[2]));
    let titles = [
        text(dock, "[F] mpv - demo-reel.mkv"),
        text(dock, "stage (3D repo)"),
    ];
    assert_eq!(titles[0].pos[0], titles[1].pos[0]);
    assert!((titles[0].pos[0] - (pill(app)[0] + pill(app)[2]) - 5.0).abs() <= 0.01);
}
