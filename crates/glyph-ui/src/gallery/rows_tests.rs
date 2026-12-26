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
    for style in DockRowStyle::ALL {
        assert_eq!(DockRowStyle::parse(style.as_str()), Some(style));
        let json = serde_json::to_string(&style).expect("serializes");
        assert_eq!(json, format!("\"{}\"", style.as_str()));
        assert_eq!(
            serde_json::from_str::<DockRowStyle>(&json).ok(),
            Some(style)
        );
    }
    assert_eq!(
        DockRowStyle::parse(" Two_Line "),
        Some(DockRowStyle::TwoLine)
    );
    assert_eq!(DockRowStyle::parse("ledger"), None);
    assert_eq!(DockRowStyle::default(), DockRowStyle::Classic);
}

#[test]
fn rows_are_as_tall_as_their_style_says() {
    let heights = |style| {
        let rep = rows(style, GalleryScene::DockWorkspace);
        let h = |id: &str| rep.hit_rect("dock", id).expect("a row")[3];
        (
            AGENTS.map(|k| row_rect(&rep, k)[3]),
            PLAIN.map(|k| row_rect(&rep, k)[3]),
            h("dock:group:agents"),
            h("dock:machine:workstation"),
        )
    };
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
    for style in QUIET {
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
    let frame = |scene| build_scene(scene, SIZES[1], &dark());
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
