//! The dock's quiet row styles, read off the element table of the gallery's dock scenes.

use std::collections::BTreeSet;

use super::tests::{contains, dark, drawn_width, layer, SIZES};
use super::*;
use crate::dock::{build_dock_sidebar, DockAgentState};
use crate::theme::{Color, ThemeTokens, THEME_PRESETS};

const QUIET: [DockRowStyle; 3] = [
    DockRowStyle::Compact,
    DockRowStyle::TwoLine,
    DockRowStyle::Adaptive,
];

/// The fixture's terminals by dock key: the agents and the plain ones.
const AGENTS: [&str; 4] = ["agents/4", "agents/5", "agents/6", "agents/7"];
const PLAIN: [&str; 4] = ["default/1", "default/2", "default/3", "default@buildbox/1"];

fn rows(style: DockRowStyle, scene: GalleryScene) -> SceneReport {
    report(
        &build_scene(scene, SIZES[1], &dark().with_dock_rows(style)),
        &AuditConfig::strict(),
    )
}

fn row_rect(rep: &SceneReport, key: &str) -> [f32; 4] {
    rep.hit_rect("dock", &format!("dock:attach:{key}"))
        .unwrap_or_else(|| panic!("no row {key}"))
}

/// The boxes drawn on a row: inside its rect, the rect itself included.
fn boxes_on(dock: &LayerReport, row: [f32; 4]) -> Vec<&BoxElement> {
    dock.boxes
        .iter()
        .filter(|b| contains(row, b.rect))
        .collect()
}

fn texts_on(dock: &LayerReport, row: [f32; 4]) -> Vec<&TextElement> {
    dock.texts
        .iter()
        .filter(|t| t.pos[1] >= row[1] && t.pos[1] < row[1] + row[3])
        .collect()
}

fn hex(color: Color) -> String {
    color.to_hex()
}

#[test]
fn row_style_names_parse_back_and_serialize_as_they_are_named() {
    assert_eq!(DockRowStyle::default(), DockRowStyle::Cards);
    assert_eq!(
        DockRowStyle::ALL,
        [
            DockRowStyle::Cards,
            DockRowStyle::TwoLine,
            DockRowStyle::Adaptive,
            DockRowStyle::Compact,
            DockRowStyle::Classic,
        ]
    );
    for style in DockRowStyle::ALL {
        assert_eq!(DockRowStyle::parse(style.as_str()), Some(style));
        let json = serde_json::to_string(&style).expect("serializes");
        assert_eq!(json, format!("\"{}\"", style.as_str()));
        assert_eq!(
            serde_json::from_str::<DockRowStyle>(&json).ok(),
            Some(style)
        );
        assert!(!style.short_label().is_empty());
    }
    assert_eq!(DockRowStyle::parse("CARDS"), Some(DockRowStyle::Cards));
    assert_eq!(
        DockRowStyle::parse(" Two_Line "),
        Some(DockRowStyle::TwoLine)
    );
    assert_eq!(DockRowStyle::parse("ledger"), None);

    // 1-click density cycle visits every style in order and wraps back to `Cards`.
    let mut cur = DockRowStyle::Cards;
    let mut visited = Vec::new();
    for _ in 0..DockRowStyle::ALL.len() {
        visited.push((cur, cur.short_label()));
        cur = cur.next();
    }
    assert_eq!(cur, DockRowStyle::Cards);
    assert_eq!(
        visited,
        [
            (DockRowStyle::Cards, "Cards"),
            (DockRowStyle::TwoLine, "2-line"),
            (DockRowStyle::Adaptive, "Adapt"),
            (DockRowStyle::Compact, "Compact"),
            (DockRowStyle::Classic, "Classic"),
        ]
    );
}

#[test]
fn rows_are_as_tall_as_their_style_says() {
    let heights = |style| {
        // Tall viewport so even 48 px `Cards` show all 8 fixture terminals without scrolling.
        let rep = report(
            &build_scene(
                GalleryScene::DockWorkspace,
                (1440.0, 1400.0),
                &dark().with_dock_rows(style),
            ),
            &AuditConfig::strict(),
        );
        let h = |id: &str| rep.hit_rect("dock", id).expect("a row")[3];
        (
            AGENTS.map(|k| row_rect(&rep, k)[3]),
            PLAIN.map(|k| row_rect(&rep, k)[3]),
            h("dock:group:agents"),
            h("dock:machine:workstation"),
        )
    };
    assert_eq!(
        heights(DockRowStyle::Cards),
        ([48.0; 4], [48.0; 4], 24.0, 26.0)
    );
    assert_eq!(
        heights(DockRowStyle::Compact),
        ([26.0; 4], [26.0; 4], 24.0, 26.0)
    );
    assert_eq!(
        heights(DockRowStyle::TwoLine),
        ([40.0; 4], [40.0; 4], 24.0, 26.0)
    );
    // Adaptive: an agent gets the two lines, a plain terminal the one.
    assert_eq!(
        heights(DockRowStyle::Adaptive),
        ([40.0; 4], [26.0; 4], 24.0, 26.0)
    );
    assert_eq!(
        heights(DockRowStyle::Classic),
        ([24.0; 4], [24.0; 4], 24.0, 24.0)
    );
    // `OTHER WINDOWS` rows are also 48 px cards in `Cards` mode.
    let cards_rep = rows(DockRowStyle::Cards, GalleryScene::DockWorkspace);
    assert_eq!(cards_rep.hit_rect("dock", "dock:win:41").unwrap()[3], 48.0);
    assert_eq!(cards_rep.hit_rect("dock", "dock:win:42").unwrap()[3], 48.0);
}

#[test]
fn rows_follow_each_other_at_even_gaps_and_never_overlap() {
    for style in QUIET {
        let rep = rows(style, GalleryScene::DockWorkspace);
        let dock = layer(&rep, "dock");
        let mut list: Vec<[f32; 4]> = dock
            .hit_boxes
            .iter()
            .filter(|h| {
                ["dock:machine:", "dock:group:", "dock:attach:"]
                    .iter()
                    .any(|p| h.id.starts_with(p))
            })
            .map(|h| h.rect)
            .collect();
        list.sort_by(|a, b| a[1].total_cmp(&b[1]));
        assert_eq!(list.len(), 16);
        let machines: BTreeSet<u32> = dock
            .hit_boxes
            .iter()
            .filter(|h| h.id.starts_with("dock:machine:"))
            .map(|h| h.rect[1] as u32)
            .collect();
        for pair in list.windows(2) {
            let gap = pair[1][1] - (pair[0][1] + pair[0][3]);
            // 2 px between rows, and a section's 9 more above a machine after the first.
            let wanted = if machines.contains(&(pair[1][1] as u32)) {
                11.0
            } else {
                2.0
            };
            assert!(
                (gap - wanted).abs() < 0.01,
                "{}: a gap of {gap}",
                style.as_str()
            );
        }
    }
}

#[test]
fn a_quiet_row_has_no_pill_and_says_its_state_in_a_coloured_word() {
    let theme = dark().theme;
    let pills = ["RUN", "WAIT", "IDLE", "ERROR", "cedar: IDLE"];
    for style in QUIET {
        let rep = rows(style, GalleryScene::DockWorkspace);
        let dock = layer(&rep, "dock");
        assert!(
            !dock.texts.iter().any(|t| pills.contains(&t.text.as_str())),
            "{}: a pill",
            style.as_str()
        );
        for (key, state) in AGENTS.into_iter().zip([
            DockAgentState::Running,
            DockAgentState::Waiting,
            DockAgentState::Idle,
            DockAgentState::Error,
        ]) {
            let row = row_rect(&rep, key);
            let word = texts_on(dock, row)
                .into_iter()
                .find(|t| t.text == state.word());
            // A compact row says the state only while it is busy; a two-line row always.
            let two_line = row[3] == 40.0;
            assert_eq!(
                word.is_some(),
                two_line || state.is_busy(),
                "{key} in {}",
                style.as_str()
            );
            if let Some(word) = word {
                assert_eq!(word.color, hex(state.color(&theme)), "{key}");
            }
        }
    }
    // The error word is the theme's urgent colour, in every preset.
    for preset in &THEME_PRESETS {
        let theme: ThemeTokens = (preset.build_tokens)();
        assert_eq!(
            DockAgentState::Error.color(&theme).0[..3],
            theme.border_urgent.0[..3]
        );
        assert_eq!(DockAgentState::Idle.color(&theme), theme.text_muted);
    }
}

#[test]
fn a_row_is_filled_only_when_selected_urgent_or_hovered_and_railed_only_for_a_reason() {
    let theme = dark().theme;
    for style in QUIET {
        let rep = rows(style, GalleryScene::DockWorkspaceHover);
        let dock = layer(&rep, "dock");
        // What a row is drawn on, widest first: its fill if it has one.
        let ground = |key: &str| {
            let row = row_rect(&rep, key);
            let on = boxes_on(dock, row);
            let fill = on
                .iter()
                .find(|b| b.rect[2] > 100.0 && b.rect[3] == row[3])
                .map(|b| b.fill.clone());
            let rail = on.iter().find(|b| b.rect[2] == 2.0).map(|b| b.fill.clone());
            (fill, rail)
        };
        let rgb = |c: Color| hex(c.with_alpha(1.0));
        let tinted = |fill: &Option<String>, of: Color| {
            fill.as_ref()
                .is_some_and(|f| f.len() == 9 && f.starts_with(&rgb(of)))
        };

        // Selected: `bg_selected` at 0.70 and the accent rail.
        let (fill, rail) = ground("default/1");
        assert_eq!(
            fill,
            Some(hex(theme.bg_selected.with_alpha(0.70))),
            "{}",
            style.as_str()
        );
        assert_eq!(rail, Some(hex(theme.accent)));
        // Urgent: a tint of the urgent colour and its rail.
        let (fill, rail) = ground("agents/5");
        assert!(tinted(&fill, theme.border_urgent), "{fill:?}");
        assert_eq!(rail, Some(hex(theme.border_urgent)));
        // Hovered (the fixture's pointer is on the idle agent): a tint of the text colour,
        // and no rail, for idle is not worth one.
        let (fill, rail) = ground(fixtures::HOVERED_TERMINAL);
        assert!(tinted(&fill, theme.text_primary), "{fill:?}");
        assert_eq!(rail, None);
        // Running and in error: no fill, a rail in the state's colour.
        for (key, state) in [
            ("agents/4", DockAgentState::Running),
            ("agents/7", DockAgentState::Error),
        ] {
            let (fill, rail) = ground(key);
            assert_eq!(fill, None, "{key}");
            assert_eq!(rail, Some(hex(state.color(&theme))), "{key}");
        }
        // A plain terminal that is none of these: nothing under it at all.
        for key in ["default/2", "default/3", "default@buildbox/1"] {
            assert_eq!(ground(key), (None, None), "{key} in {}", style.as_str());
        }
    }
}

#[test]
fn a_rows_button_is_there_only_while_it_is_hovered_or_selected() {
    for style in QUIET {
        let closes = |scene| -> BTreeSet<String> {
            let rep = rows(style, scene);
            layer(&rep, "dock")
                .hit_boxes
                .iter()
                .filter(|h| {
                    h.id.starts_with("dock:close:") || h.id.starts_with("dock:kill_hidden:")
                })
                .map(|h| h.id.clone())
                .collect()
        };
        // The focused window's (11) only; with the pointer on the idle agent's row, its (23) too.
        assert_eq!(
            closes(GalleryScene::DockWorkspace),
            BTreeSet::from(["dock:close:11".to_owned()])
        );
        assert_eq!(
            closes(GalleryScene::DockWorkspaceHover),
            BTreeSet::from(["dock:close:11".to_owned(), "dock:close:23".to_owned()])
        );
        // Headers keep theirs.
        let rep = rows(style, GalleryScene::DockWorkspace);
        for id in [
            "dock:spawn_host:workstation",
            "dock:spawn_group:agents",
            "dock:stop_group:agents",
        ] {
            assert!(
                rep.hit_rect("dock", id).is_some(),
                "{id} in {}",
                style.as_str()
            );
        }
    }
    // The classic rows have every window's.
    let rep = rows(DockRowStyle::Classic, GalleryScene::DockWorkspace);
    let n = layer(&rep, "dock")
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("dock:close:"))
        .count();
    assert_eq!(n, 10);
}

#[test]
fn hovering_a_row_changes_that_row_and_no_title() {
    for style in [
        DockRowStyle::Cards,
        DockRowStyle::Compact,
        DockRowStyle::TwoLine,
        DockRowStyle::Adaptive,
    ] {
        let still = rows(style, GalleryScene::DockWorkspace);
        let hover = rows(style, GalleryScene::DockWorkspaceHover);
        let (a, b) = (layer(&still, "dock"), layer(&hover, "dock"));
        let row = row_rect(&still, fixtures::HOVERED_TERMINAL);
        assert_eq!(row, row_rect(&hover, fixtures::HOVERED_TERMINAL));
        // Off the row: the same boxes and texts, in the same places.
        let off = |l: &LayerReport| -> (Vec<BoxElement>, Vec<TextElement>) {
            (
                l.boxes
                    .iter()
                    .filter(|x| !contains(row, x.rect))
                    .cloned()
                    .collect(),
                l.texts
                    .iter()
                    .filter(|t| t.pos[1] < row[1] || t.pos[1] >= row[1] + row[3])
                    .cloned()
                    .collect(),
            )
        };
        assert_eq!(off(a), off(b), "{}", style.as_str());
        // On it: the title is the same text at the same place; a button's glyph is new.
        let title = |l: &LayerReport| {
            let t = texts_on(l, row)
                .into_iter()
                .find(|t| t.text.starts_with("docs"))
                .expect("title");
            (t.text.clone(), t.pos, t.max_width)
        };
        assert_eq!(title(a), title(b));
        assert!(texts_on(b, row).iter().any(|t| t.text == "×"));
        assert!(!texts_on(a, row).iter().any(|t| t.text == "×"));
    }
    // The classic rows do not draw hover: the two scenes are one picture.
    let frame = |scene| {
        build_scene(
            scene,
            SIZES[1],
            &dark().with_dock_rows(DockRowStyle::Classic),
        )
    };
    assert_eq!(
        frame(GalleryScene::DockWorkspace).layers[0].draw_list,
        frame(GalleryScene::DockWorkspaceHover).layers[0].draw_list
    );
}

#[test]
fn each_depth_has_one_left_edge_and_the_list_one_right_edge() {
    for style in QUIET {
        let rep = rows(style, GalleryScene::DockWorkspace);
        let dock = layer(&rep, "dock");
        // Titles: the first text of each terminal row that is not in its gutter.
        let titles: BTreeSet<u32> = AGENTS
            .iter()
            .chain(&PLAIN)
            .map(|key| {
                let row = row_rect(&rep, key);
                let first = texts_on(dock, row)
                    .into_iter()
                    .map(|t| t.pos[0])
                    .fold(f32::MAX, f32::min);
                (first * 100.0) as u32
            })
            .collect();
        assert_eq!(
            titles.len(),
            1,
            "{}: titles start at {titles:?}",
            style.as_str()
        );
        // A terminal's title is under its group's name, a group's chevron under its machine's.
        let name_x = |name: &str| {
            dock.texts
                .iter()
                .find(|t| t.text == name)
                .expect("a name")
                .pos[0]
        };
        assert_eq!(titles, BTreeSet::from([(name_x("agents") * 100.0) as u32]));
        let chevrons: Vec<f32> = dock
            .texts
            .iter()
            .filter(|t| t.text == "▾")
            .map(|t| t.pos[0])
            .collect();
        assert_eq!(
            chevrons
                .iter()
                .map(|x| *x as u32)
                .collect::<BTreeSet<_>>()
                .len(),
            2
        );
        assert!(chevrons.contains(&name_x("WORKSTATION")));

        // What ends a row ends on one edge: a caption, a meta line's room, a header's button.
        let edge = dock.rect[0] + dock.rect[2] - 15.0;
        let ends: Vec<(String, f32)> = dock
            .texts
            .iter()
            .filter(|t| ["running", "waiting", "error", "stop"].contains(&t.text.as_str()))
            .filter(|t| t.pos[0] > 150.0)
            .map(|t| (t.text.clone(), t.pos[0] + drawn_width(t)))
            .collect();
        for (text, end) in &ends {
            assert!(
                (end - edge).abs() <= 0.5,
                "{}: {text:?} ends at {end}, not {edge}",
                style.as_str()
            );
        }
        let wanted = if style == DockRowStyle::Compact {
            3 + 4
        } else {
            4
        };
        assert_eq!(ends.len(), wanted, "{}: {ends:?}", style.as_str());
    }
}

#[test]
fn a_compact_row_has_its_state_dot_in_the_gutter() {
    let rep = rows(DockRowStyle::Compact, GalleryScene::DockWorkspace);
    let dock = layer(&rep, "dock");
    let theme = dark().theme;
    let mut xs = BTreeSet::new();
    for key in AGENTS.iter().chain(&PLAIN) {
        let row = row_rect(&rep, key);
        let dots: Vec<_> = boxes_on(dock, row)
            .into_iter()
            .filter(|b| b.rect[2] == 6.0 && b.rect[3] == 6.0)
            .collect();
        assert_eq!(dots.len(), 1, "{key}");
        let title_x = texts_on(dock, row)
            .into_iter()
            .map(|t| t.pos[0])
            .fold(f32::MAX, f32::min);
        // 4 px clear of the title, and vertically in the middle of the row.
        assert!(
            (title_x - (dots[0].rect[0] + 6.0) - 4.0).abs() < 0.01,
            "{key}"
        );
        assert!(
            (dots[0].rect[1] + 3.0 - (row[1] + 13.0)).abs() < 0.01,
            "{key}"
        );
        xs.insert((dots[0].rect[0] * 100.0) as u32);
    }
    assert_eq!(xs.len(), 1, "one dot column");
    let dot = |key: &str| {
        boxes_on(dock, row_rect(&rep, key))
            .into_iter()
            .find(|b| b.rect[2] == 6.0)
            .expect("a dot")
            .fill
            .clone()
    };
    assert_eq!(dot("agents/4"), hex(DockAgentState::Running.color(&theme)));
    assert_eq!(dot("agents/5"), hex(DockAgentState::Waiting.color(&theme)));
    assert_eq!(dot("agents/7"), hex(DockAgentState::Error.color(&theme)));
    // No two-line row has one.
    let rep = rows(DockRowStyle::TwoLine, GalleryScene::DockWorkspace);
    let dock = layer(&rep, "dock");
    for key in AGENTS {
        assert!(!boxes_on(dock, row_rect(&rep, key))
            .iter()
            .any(|b| b.rect[2] == 6.0));
    }
}

/// The words of the running agent's meta line in a two-line dock `width` wide, its agent's
/// harness named `harness`; every one of them inside the row.
fn meta_words(width: f32, harness: &str) -> Vec<String> {
    let theme = ThemeTokens::dark();
    let mut model = DockSidebarModel {
        row_style: DockRowStyle::TwoLine,
        ..fixtures::dock_workspace_model()
    };
    for entry in &mut model.hidden_terminals {
        if let Some(agent) = entry.agent.as_mut().filter(|a| a.name == "atlas") {
            agent.harness = harness.to_owned();
        }
    }
    let dl = build_dock_sidebar(&model, (width, 900.0), &theme);
    let row = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "dock:attach:agents/4")
        .expect("the row")
        .rect;
    let line: Vec<_> = dl
        .clips
        .iter()
        .flat_map(|c| &c.texts)
        .filter(|t| t.pos[1] > row[1] + 20.0 && t.pos[1] < row[1] + row[3])
        .collect();
    for t in &line {
        let end = t.pos[0] + theme.text_width(&t.text, t.font_px);
        assert!(
            end <= row[0] + row[2] + 0.01,
            "at {width}: {:?} ends at {end}",
            t.text
        );
    }
    line.iter()
        .map(|t| t.text.clone())
        .filter(|t| t.trim() != "·")
        .collect()
}

#[test]
fn a_meta_line_keeps_the_state_and_gives_up_the_cwd_then_the_harness() {
    // `running · claude · …/services/api-gateway`, from the dock's narrowest to its widest.
    let mut seen = BTreeSet::new();
    for width in (180..=480).step_by(4) {
        let meta = meta_words(width as f32, "claude");
        assert_eq!(
            meta.first().map(String::as_str),
            Some("running"),
            "at {width}: {meta:?}"
        );
        let harness = meta.iter().any(|t| t == "claude");
        let cwd = meta.iter().find(|t| t.contains('/')).cloned();
        // The cwd is there only while the harness is, whole or as its tail behind an ellipsis.
        assert!(cwd.is_none() || harness, "at {width}: {meta:?}");
        assert_eq!(
            meta.len(),
            1 + usize::from(harness) + usize::from(cwd.is_some())
        );
        seen.insert(cwd);
    }
    assert_eq!(
        seen,
        BTreeSet::from([
            None,
            Some("…/api-gateway".to_owned()),
            Some("…/services/api-gateway".to_owned()),
        ])
    );
    // A harness too long for a narrow dock goes too, after the cwd; the state stays.
    let long = "a-harness-with-a-long-name";
    assert_eq!(meta_words(180.0, long), ["running"]);
    assert_eq!(meta_words(300.0, long), ["running", long]);
    assert_eq!(
        meta_words(480.0, long),
        ["running", long, "…/services/api-gateway"]
    );
}

#[test]
fn cards_render_raised_boxes_kind_tiles_inline_status_chips_and_no_rail_or_pills() {
    let theme = dark().theme;
    // Use a tall viewport so every fixture card (including buildbox) is visible unclipped.
    let frame = build_scene(
        GalleryScene::DockWorkspaceHover,
        (1440.0, 1400.0),
        &dark().with_dock_rows(DockRowStyle::Cards),
    );
    let rep = report(&frame, &AuditConfig::strict());
    assert_eq!(rep.audit.total, 0, "{:#?}", rep.audit.findings);
    let dock = layer(&rep, "dock");

    // Zero legacy status pills anywhere in `Cards` mode.
    for pill in ["RUN", "WAIT", "IDLE", "ERROR", "cedar: IDLE"] {
        assert!(
            !dock.texts.iter().any(|t| t.text == pill),
            "unexpected pill {pill}"
        );
    }

    // Check 6 px card gap in `OTHER WINDOWS` and `GROUPS`.
    let w1 = rep.hit_rect("dock", "dock:win:41").expect("app card");
    let w2 = rep.hit_rect("dock", "dock:win:42").expect("repo card");
    assert!((w2[1] - (w1[1] + w1[3]) - 6.0).abs() < 0.01);

    let mut list: Vec<[f32; 4]> = dock
        .hit_boxes
        .iter()
        .filter(|h| {
            ["dock:machine:", "dock:group:", "dock:attach:"]
                .iter()
                .any(|p| h.id.starts_with(p))
        })
        .map(|h| h.rect)
        .collect();
    list.sort_by(|a, b| a[1].total_cmp(&b[1]));
    let machines: BTreeSet<u32> = dock
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("dock:machine:"))
        .map(|h| h.rect[1] as u32)
        .collect();
    for pair in list.windows(2) {
        let gap = pair[1][1] - (pair[0][1] + pair[0][3]);
        let wanted = if machines.contains(&(pair[1][1] as u32)) {
            15.0
        } else {
            6.0
        };
        assert!((gap - wanted).abs() < 0.01, "cards gap {gap} != {wanted}");
    }

    // Every card has a 26×26 left kind tile with the right glyph and ZERO 2 px left rail.
    for (id, expected_glyph) in [
        ("dock:win:41", "▣"),
        ("dock:win:42", "⎇"),
        ("dock:attach:default/1", ">_"),
        ("dock:attach:default/2", ">_"),
        ("dock:attach:agents/4", "◆"),
        ("dock:attach:agents/5", "◆"),
        ("dock:attach:agents/6", "◆"),
        ("dock:attach:agents/7", "◆"),
    ] {
        let card = rep
            .hit_rect("dock", id)
            .unwrap_or_else(|| panic!("missing {id}"));
        let on = boxes_on(dock, card);
        assert!(
            !on.iter().any(|b| (b.rect[2] - 2.0).abs() < 0.01),
            "{id} must not have a left rail in Cards mode"
        );
        let tile = on
            .iter()
            .find(|b| (b.rect[2] - 26.0).abs() < 0.01 && (b.rect[3] - 26.0).abs() < 0.01)
            .unwrap_or_else(|| panic!("{id} missing 26x26 kind tile"));
        assert!((tile.rect[0] - (card[0] + 8.0)).abs() < 0.01, "{id} tile x");
        assert!(
            texts_on(dock, card)
                .iter()
                .any(|t| t.text == expected_glyph),
            "{id} missing glyph {expected_glyph}"
        );
    }

    // Card fill states: default (`bg_raised @ 0.42`), hovered (`bg_raised @ 0.75`),
    // selected (`bg_selected @ 0.60`), urgent (`border_urgent` tint).
    let card_fill = |id: &str| {
        let r = rep.hit_rect("dock", id).unwrap();
        boxes_on(dock, r)
            .into_iter()
            .find(|b| b.rect == r)
            .expect("card box")
            .fill
            .clone()
    };
    assert_eq!(
        card_fill("dock:attach:default/2"),
        hex(theme.bg_raised.with_alpha(0.42))
    );
    assert_eq!(
        card_fill("dock:attach:agents/6"),
        hex(theme.bg_raised.with_alpha(0.75))
    );
    assert_eq!(
        card_fill("dock:attach:default/1"),
        hex(theme.bg_selected.with_alpha(0.60))
    );
    assert!(
        card_fill("dock:attach:agents/5").starts_with(&hex(theme.border_urgent.with_alpha(1.0)))
    );

    // Agent cards render an inline tinted status chip (`running`, `waiting`, `idle`, `error`).
    for (key, state) in AGENTS.into_iter().zip([
        DockAgentState::Running,
        DockAgentState::Waiting,
        DockAgentState::Idle,
        DockAgentState::Error,
    ]) {
        let card = row_rect(&rep, key);
        let word = texts_on(dock, card)
            .into_iter()
            .find(|t| t.text == state.word())
            .unwrap_or_else(|| panic!("{key} missing inline status chip {}", state.word()));
        assert_eq!(word.color, hex(state.color(&theme)), "{key} chip color");
        let chip_bg = hex(state.color(&theme).with_alpha(0.18));
        assert!(
            boxes_on(dock, card).iter().any(|b| b.fill == chip_bg),
            "{key} missing tinted chip background {chip_bg}"
        );
    }
}

#[test]
fn cards_pass_strict_audit_across_all_theme_presets_sizes_and_dock_widths() {
    for preset in &THEME_PRESETS {
        let look = GalleryLook::from_preset(preset).with_dock_rows(DockRowStyle::Cards);
        for viewport in SIZES {
            for scene in [
                GalleryScene::DockWorkspace,
                GalleryScene::DockWorkspaceHover,
                GalleryScene::DockApps,
            ] {
                let frame = build_scene(scene, viewport, &look);
                let found = audit(&frame, &AuditConfig::strict());
                assert_eq!(
                    found.total,
                    0,
                    "{} {} {viewport:?}: {:#?}",
                    scene.name(),
                    preset.name,
                    found.findings
                );
            }
        }
        // Sweep dock widths from minimum (180 px) to maximum (480 px) for all 5 row styles.
        let theme = (preset.build_tokens)();
        let cfg = AuditConfig::strict().for_theme(&theme);
        let mut warnings = Vec::new();
        for style in DockRowStyle::ALL {
            let model = DockSidebarModel {
                row_style: style,
                ..fixtures::dock_workspace_hover_model()
            };
            for width in [180.0, 200.0, 240.0, 320.0, 480.0] {
                let dl = build_dock_sidebar(&model, (width, 640.0), &theme);
                warnings.clear();
                crate::audit::audit_draw_list(&dl, &cfg, &mut warnings);
                assert!(
                    warnings.is_empty(),
                    "{} {} width {width}: {warnings:#?}",
                    preset.name,
                    style.as_str()
                );
                assert!(
                    !dl.hit_boxes.iter().any(|h| h.id == "dock:cycle_row_style"),
                    "{} {} width {width}: unexpected dock:cycle_row_style pill",
                    preset.name,
                    style.as_str()
                );
                if width >= 180.0 {
                    assert!(
                        dl.hit_boxes.iter().any(|h| h.id == "dock:cycle_group_sort"),
                        "{} {} width {width}: missing dock:cycle_group_sort",
                        preset.name,
                        style.as_str()
                    );
                    assert!(
                        dl.hit_boxes
                            .iter()
                            .any(|h| h.id == "dock:toggle_hidden_terminals"),
                        "{} {} width {width}: missing dock:toggle_hidden_terminals",
                        preset.name,
                        style.as_str()
                    );
                }
            }
        }
    }
}
