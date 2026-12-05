//! Fleet Usage tab: builds [`Card`] grids per host and source via `panels::card`.

use wall_core::fleet::{FleetTab, FleetUsageLevel, FleetUsageLine};

use super::super::super::card::{self, Card, CardRow};
use crate::panels::theme::BTN_ON_BG;

use super::super::{AMBER, BRIGHT, DESC_TEXT, ERR_RED, MUTED};
use super::logic::{
    clean_line, clean_text, group_usage, loose_card_title, usage_fold_key, USAGE_CARD_MIN_W,
};
use super::state::{usage_level_color, FleetPanelInput, FleetPanelState, BLUE_ACCENT};
use super::widgets::small_button;

/// A card of usage lines: limits as rows with bars, items as rows, notes as
/// prose. Lines the filter `needle` rejects are left out; `None` when the
/// filter left nothing and the title does not match it either (a made-up
/// title, `title_is_data` false, never matches). The status stripe is the
/// worst of all its limits, filtered out or not.
pub(super) fn usage_card(
    title: &str,
    title_is_data: bool,
    summary: &str,
    lines: &[&FleetUsageLine],
    needle: &str,
) -> Option<Card> {
    let mut card = Card::new(clean_line(title));
    if !summary.is_empty() {
        card = card.subtitle(clean_line(summary));
    }
    let worst = lines
        .iter()
        .filter_map(|l| match l {
            FleetUsageLine::Limit { level, .. } => Some(*level),
            _ => None,
        })
        .max_by_key(|level| match level {
            FleetUsageLevel::Ok => 0,
            FleetUsageLevel::Warn => 1,
            FleetUsageLevel::Over => 2,
        });
    let mut matched =
        needle.is_empty() || (title_is_data && title.to_ascii_lowercase().contains(needle));
    for line in lines {
        match line {
            FleetUsageLine::Limit {
                label,
                value,
                share,
                level,
                resets,
                resets_in,
            } => {
                if !needle.is_empty() && !label.to_ascii_lowercase().contains(needle) {
                    continue;
                }
                matched = true;
                let color = usage_level_color(*level);
                let when = [resets.as_str(), resets_in.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(clean_line)
                    .collect::<Vec<_>>()
                    .join(" · ");
                let mut row = CardRow::new(clean_line(label))
                    .value(clean_line(value))
                    .value_color(color)
                    .bar(*share, color);
                if !when.is_empty() {
                    row = row.detail(format!("resets {when}"));
                }
                card = card.row(row);
            }
            FleetUsageLine::Item {
                name,
                value,
                detail,
            } => {
                if !needle.is_empty()
                    && !name.to_ascii_lowercase().contains(needle)
                    && !detail.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                matched = true;
                card = card.row(
                    CardRow::new(clean_line(name))
                        .value(clean_line(value))
                        .value_color(BLUE_ACCENT)
                        .detail(clean_line(detail)),
                );
            }
            FleetUsageLine::Note { text, bad } => {
                // Notes show under any filter, as the tab's lines did.
                matched = true;
                card = card.note(clean_text(text), if *bad { ERR_RED } else { AMBER });
            }
            FleetUsageLine::Host { .. } | FleetUsageLine::Heading { .. } => {}
        }
    }
    if !matched {
        return None;
    }
    Some(match worst {
        Some(level) => card.status(usage_level_color(level)),
        None => card.status(MUTED),
    })
}

pub(super) fn show_usage_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
) {
    if !input.data.is_tab_loaded(FleetTab::Usage) && input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("Loading usage…")
                .font(egui::FontId::proportional(12.0))
                .color(MUTED),
        );
        return;
    }
    if input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("No usage data reported.")
                .font(egui::FontId::proportional(12.0))
                .color(MUTED),
        );
        return;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    for host in group_usage(&input.data.usage) {
        let key = usage_fold_key(&host);
        let collapsed = state.collapsed_hosts.contains(&key);
        if !host.headless {
            let arrow = if collapsed { "▸" } else { "▾" };
            let fg = if !host.reachable {
                ERR_RED
            } else if host.warn {
                AMBER
            } else {
                BRIGHT
            };
            ui.push_id(("usage_host", host.name, host.idx), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if small_button(
                        ui,
                        &format!("{arrow} {}", clean_line(host.name)),
                        fg,
                        BTN_ON_BG,
                    ) {
                        if collapsed {
                            state.collapsed_hosts.remove(&key);
                        } else {
                            state.collapsed_hosts.insert(key.clone());
                        }
                    }
                    if !host.note.is_empty() {
                        ui.label(
                            egui::RichText::new(clean_line(host.note))
                                .font(egui::FontId::proportional(11.5))
                                .color(if host.warn { AMBER } else { DESC_TEXT }),
                        );
                    }
                });
            });
        }
        if collapsed {
            continue;
        }
        let mut cards = Vec::new();
        if !host.loose.is_empty() {
            let title = loose_card_title(&host.loose);
            if let Some(c) = usage_card(title, false, "", &host.loose, &needle) {
                cards.push(c);
            }
        }
        for source in &host.sources {
            if let Some(c) = usage_card(source.title, true, source.summary, &source.lines, &needle)
            {
                cards.push(c);
            }
        }
        if cards.is_empty() {
            continue;
        }
        ui.add_space(4.0);
        ui.push_id(("usage_cards", host.name, host.idx), |ui| {
            card::grid(ui, inner_w, USAGE_CARD_MIN_W, cards);
        });
        ui.add_space(6.0);
    }
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::{FleetTab, FleetUsageLevel, FleetUsageLine};
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use super::super::super::AMBER;
    use super::super::logic::{group_usage, loose_card_title, usage_fold_key};
    use super::super::test_fixtures::sample_work_and_data;
    use crate::test_support::run_headless;

    use super::super::test_support::{make_ctx, raw_viewport};
    use super::super::{show, FleetPanelInput, FleetPanelState};
    use super::usage_card;

    fn usage_lines() -> Vec<FleetUsageLine> {
        let limit = |label: &str, share: f32, level| FleetUsageLine::Limit {
            label: label.to_string(),
            value: format!("{}%", (share * 100.0) as u32),
            share,
            level,
            resets: "2:13pm".to_string(),
            resets_in: "in 2h 13m".to_string(),
        };
        vec![
            FleetUsageLine::Host {
                name: "hub".to_string(),
                note: "llm-exp fetched 11:58am".to_string(),
                warn: false,
                reachable: true,
            },
            FleetUsageLine::Note {
                text: "figures from llm-exp".to_string(),
                bad: false,
            },
            FleetUsageLine::Heading {
                title: "claude · max".to_string(),
                summary: "peak 94%".to_string(),
            },
            limit("session", 0.37, FleetUsageLevel::Ok),
            limit("week · all models", 0.94, FleetUsageLevel::Warn),
            FleetUsageLine::Item {
                name: "extra-usage credits for the shared organisation pool".to_string(),
                value: "$0.00 / $200.00".to_string(),
                detail: "off".to_string(),
            },
            FleetUsageLine::Heading {
                title: "glm · pro".to_string(),
                summary: "peak 103%".to_string(),
            },
            limit("weekly", 1.03, FleetUsageLevel::Over),
            FleetUsageLine::Host {
                name: "far".to_string(),
                note: "unreachable: didn't answer".to_string(),
                warn: false,
                reachable: false,
            },
        ]
    }

    #[test]
    fn usage_lines_group_into_hosts_and_their_sources() {
        let lines = usage_lines();
        let hosts = group_usage(&lines);
        // Each host as "name loose: source=lines, ...".
        let shape: Vec<String> = hosts
            .iter()
            .map(|h| {
                let sources: Vec<String> = h
                    .sources
                    .iter()
                    .map(|s| format!("{}={}", s.title, s.lines.len()))
                    .collect();
                format!("{} {}: {}", h.name, h.loose.len(), sources.join(", "))
            })
            .collect();
        assert_eq!(shape, ["hub 1: claude · max=3, glm · pro=1", "far 0: "]);
        assert_eq!(hosts[1].idx, 8);
        assert!(!hosts[1].reachable);
    }

    #[test]
    fn a_usage_cards_stripe_counts_the_limits_the_filter_hides() {
        let lines = usage_lines();
        let hosts = group_usage(&lines);
        let claude = &hosts[0].sources[0];
        let card = |needle: &str| {
            usage_card(claude.title, true, claude.summary, &claude.lines, needle)
                .expect("a row matches")
        };
        assert_eq!(card("").status_color(), Some(AMBER));
        // Only the Ok "session" row is left, but the hidden week limit is Warn.
        assert_eq!(card("session").status_color(), Some(AMBER));
    }

    #[test]
    fn a_hosts_loose_lines_card_is_named_for_them_and_its_name_is_no_match() {
        let note = FleetUsageLine::Note {
            text: "figures from llm-exp".to_string(),
            bad: false,
        };
        let item = FleetUsageLine::Item {
            name: "tokens".to_string(),
            value: "1,204".to_string(),
            detail: String::new(),
        };
        assert_eq!(loose_card_title(&[&note]), "notes");
        let mixed = [&note, &item];
        assert_eq!(loose_card_title(&mixed), "general");
        let items = [&item];
        assert!(usage_card("general", false, "", &items, "").is_some());
        assert!(usage_card("general", false, "", &items, "tokens").is_some());
        assert!(usage_card("general", false, "", &items, "general").is_none());
        // A source's own title is data and matches.
        assert!(usage_card("general", true, "", &items, "general").is_some());
    }

    #[test]
    fn a_host_with_an_empty_name_keeps_its_header() {
        let lines = vec![
            FleetUsageLine::Note {
                text: "before any host".to_string(),
                bad: false,
            },
            FleetUsageLine::Host {
                name: String::new(),
                note: "unreachable: didn't answer".to_string(),
                warn: false,
                reachable: false,
            },
        ];
        let hosts = group_usage(&lines);
        assert_eq!(
            hosts.iter().map(|h| h.headless).collect::<Vec<_>>(),
            [true, false]
        );
        // Folding one never folds the other.
        assert_ne!(usage_fold_key(&hosts[0]), usage_fold_key(&hosts[1]));

        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.usage = lines;
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Usage,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: None,
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let shown: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        for want in ["▾ ", "unreachable: didn't answer", "before any host"] {
            assert!(shown.iter().any(|t| t == want), "no {want:?} in {shown:?}");
        }
    }

    #[test]
    fn the_usage_tab_shows_one_card_per_source_with_every_datum() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.usage = usage_lines();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Usage,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(380.0, 0.0),
                egui::vec2(900.0, 800.0),
            )),
            platform: Platform::Mac,
        };
        // Each text drawn: its whole text, where its ink lands, and whether it was elided.
        let texts = |state: &mut FleetPanelState| -> Vec<(String, egui::Rect, bool)> {
            let mut verbs = Vec::new();
            let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, state, &input, &mut verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        t.visual_bounding_rect(),
                        t.galley.elided,
                    )),
                    _ => None,
                })
                .collect()
        };
        let mut state = FleetPanelState::default();
        let shown = texts(&mut state);
        let has = |t: &str| shown.iter().find(|(s, _, _)| s == t).map(|(_, r, _)| *r);
        let elided = |t: &str| shown.iter().any(|(s, _, e)| s == t && *e);
        for want in [
            "▾ hub",
            "llm-exp fetched 11:58am",
            "notes",
            "figures from llm-exp",
            "claude · max",
            "peak 94%",
            "session",
            "37%",
            "resets 2:13pm · in 2h 13m",
            "week · all models",
            "extra-usage credits for the shared organisation pool",
            "$0.00 / $200.00",
            "off",
            "glm · pro",
            "peak 103%",
            "weekly",
            "103%",
            "▾ far",
            "unreachable: didn't answer",
        ] {
            assert!(has(want).is_some(), "no {want:?} in {shown:#?}");
        }
        // A 900 px panel fits three columns: the cards side by side, in order.
        let notes = has("notes").unwrap();
        let claude = has("claude · max").unwrap();
        let glm = has("glm · pro").unwrap();
        for (a, b) in [(notes, claude), (claude, glm)] {
            assert!((a.min.y - b.min.y).abs() < 3.0, "{a:?} {b:?}");
            assert!(b.min.x > a.max.x, "{a:?} {b:?}");
        }
        // Every value and subtitle is whole and inside its card (left of the next card):
        // right of its key or title on that line, or, when the two do not fit side by
        // side (a long key), on the lines under it.
        for (key, value) in [
            ("claude · max", "peak 94%"),
            ("session", "37%"),
            (
                "extra-usage credits for the shared organisation pool",
                "$0.00 / $200.00",
            ),
        ] {
            let (k, v) = (has(key).unwrap(), has(value).unwrap());
            assert!(!elided(value), "{value} elided beside {key}");
            let beside = v.min.x > k.max.x && (v.center().y - k.center().y).abs() < 6.0;
            let under = v.min.y >= k.max.y - 1.0;
            assert!(beside || under, "{key} {k:?} {value} {v:?}");
            assert!(v.max.x < glm.min.x, "{value} {v:?} past its card");
        }

        // The filter keeps a card with a matching row and drops the rest.
        state.filter = "weekly".to_string();
        let shown = texts(&mut state);
        let names: Vec<&str> = shown.iter().map(|(s, _, _)| s.as_str()).collect();
        assert!(names.contains(&"glm · pro"), "{names:?}");
        assert!(!names.contains(&"claude · max"), "{names:?}");
        // The notes card keeps its prose, as the tab did before cards.
        assert!(names.contains(&"figures from llm-exp"), "{names:?}");
    }
}
