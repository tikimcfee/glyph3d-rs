//! Fleet Data tab: storage usage as cards (a card per section of each host) and the
//! backup/prune controls.

use wall_core::fleet::{FleetDataLine, FleetTab};

use crate::panels::card::{self, Card, CardRow};
use crate::panels::theme::{BTN_ON_BG, FIELD_BG};

use super::super::{AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, MUTED, OK_GREEN};
use super::logic::USAGE_CARD_MIN_W;
use super::logic::{clean_line, clean_text};
use super::state::{
    prune_days_input_id, FleetPanelInput, FleetPanelState, BLUE_ACCENT, GREEN_BG, RED_BG,
};
use super::widgets::small_button;

pub(super) fn show_data_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    // Local maintenance actions bar
    ui.horizontal_wrapped(|ui| {
        if small_button(ui, "Back up", OK_GREEN, GREEN_BG) {
            out.push("wall.fleet.backup".to_string());
        }
        ui.label(
            egui::RichText::new("prune days:")
                .font(egui::FontId::proportional(10.5))
                .color(DESC_TEXT),
        );
        let pid = prune_days_input_id();
        rendered_input_ids.push(pid);
        let edit = egui::TextEdit::singleline(&mut state.prune_days)
            .id(pid)
            .font(egui::FontId::monospace(11.0))
            .desired_width(44.0)
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(pid);
        }
        let days = state
            .prune_days
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&d| d > 0);
        let resp = ui.add_enabled(
            days.is_some(),
            egui::Button::new(
                egui::RichText::new("Prune")
                    .font(egui::FontId::proportional(11.0))
                    .color(if days.is_some() { ERR_RED } else { MUTED }),
            )
            .fill(if days.is_some() { RED_BG } else { FIELD_BG })
            .stroke(egui::Stroke::new(1.0, BORDER)),
        );
        if let Some(d) = days {
            if resp.clicked() {
                // Run a UI-preview dry-run first so confirmation quotes what will be deleted.
                state.waiting_prune_dry_run = Some(d);
                state.prune_preview_expired = false;
                state.pending_confirm = None;
                out.push(format!("wall.fleet.prune {d} --dry-run --preview"));
            }
        }
        if let Some(d) = state.waiting_prune_dry_run {
            ui.label(
                egui::RichText::new(format!("running prune >{d}d dry-run…"))
                    .font(egui::FontId::proportional(10.5))
                    .color(AMBER),
            );
        } else if state.prune_preview_expired {
            ui.label(
                egui::RichText::new("preview expired, run again")
                    .font(egui::FontId::proportional(10.5))
                    .color(AMBER),
            );
        }
    });

    if !input.data.is_tab_loaded(FleetTab::Data) && input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("Loading storage data…")
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return focused;
    }
    if input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("No storage data reported.")
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return focused;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    for (h, host) in group_data(&input.data.data).into_iter().enumerate() {
        let collapsed = match host.head {
            Some((name, note, reachable, local)) => {
                let key = format!("data:{name}");
                let collapsed = state.collapsed_hosts.contains(&key);
                let arrow = if collapsed { "▸" } else { "▾" };
                let suffix = if local { " (local)" } else { "" };
                let fg = if reachable { BRIGHT } else { ERR_RED };
                ui.push_id(("data_host", name, h), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if small_button(
                            ui,
                            &format!("{arrow} {}{suffix}", clean_line(name)),
                            fg,
                            BTN_ON_BG,
                        ) {
                            if collapsed {
                                state.collapsed_hosts.remove(&key);
                            } else {
                                state.collapsed_hosts.insert(key.clone());
                            }
                        }
                        if !note.is_empty() {
                            ui.label(
                                egui::RichText::new(clean_line(note))
                                    .font(egui::FontId::proportional(11.5))
                                    .color(DESC_TEXT),
                            );
                        }
                    });
                });
                collapsed
            }
            None => false,
        };
        if collapsed {
            continue;
        }
        let cards: Vec<Card> = host
            .sections
            .iter()
            .filter_map(|section| data_card(section, &needle))
            .collect();
        if cards.is_empty() {
            continue;
        }
        ui.add_space(4.0);
        ui.push_id(("data_cards", h), |ui| {
            card::grid(ui, inner_w, USAGE_CARD_MIN_W, cards);
        });
        ui.add_space(6.0);
    }
    focused
}

/// One host of the Data tab: its header line (none for lines before any host), and its
/// sections: a heading and the items and notes under it (those before any heading in a
/// section of their own).
struct DataHost<'a> {
    head: Option<(&'a str, &'a str, bool, bool)>,
    sections: Vec<DataSection<'a>>,
}

struct DataSection<'a> {
    title: Option<&'a str>,
    summary: &'a str,
    lines: Vec<&'a FleetDataLine>,
}

/// The Data tab's flat lines, grouped into hosts and their sections.
fn group_data(lines: &[FleetDataLine]) -> Vec<DataHost<'_>> {
    let mut hosts: Vec<DataHost<'_>> = Vec::new();
    for line in lines {
        match line {
            FleetDataLine::Host {
                name,
                note,
                reachable,
                local,
            } => {
                hosts.push(DataHost {
                    head: Some((name, note, *reachable, *local)),
                    sections: Vec::new(),
                });
                continue;
            }
            FleetDataLine::Heading { title, summary } => {
                if hosts.is_empty() {
                    hosts.push(DataHost {
                        head: None,
                        sections: Vec::new(),
                    });
                }
                let host = hosts.last_mut().expect("a host was pushed above");
                host.sections.push(DataSection {
                    title: Some(title),
                    summary,
                    lines: Vec::new(),
                });
            }
            FleetDataLine::Item { .. } | FleetDataLine::Note { .. } => {
                if hosts.is_empty() {
                    hosts.push(DataHost {
                        head: None,
                        sections: Vec::new(),
                    });
                }
                let host = hosts.last_mut().expect("a host was pushed above");
                if host.sections.is_empty() {
                    host.sections.push(DataSection {
                        title: None,
                        summary: "",
                        lines: Vec::new(),
                    });
                }
                host.sections
                    .last_mut()
                    .expect("a section was pushed above")
                    .lines
                    .push(line);
            }
        }
    }
    hosts
}

/// A Data section's card: its heading and summary, a row per item (its value, detail and
/// share of the whole as a bar), its notes. Under a filter, only the items that match; a
/// card with none (and no notes) is left out.
fn data_card(section: &DataSection<'_>, needle: &str) -> Option<Card> {
    let title = section.title.unwrap_or("general");
    let mut card = Card::new(clean_line(title));
    if !section.summary.is_empty() {
        card = card.subtitle(clean_line(section.summary));
    }
    // A section whose title matches keeps all its items, as the tab kept a matching heading.
    let title_matches = !needle.is_empty() && title.to_ascii_lowercase().contains(needle);
    let needle = if title_matches { "" } else { needle };
    let mut matched = needle.is_empty();
    for line in &section.lines {
        match line {
            FleetDataLine::Item {
                name,
                value,
                detail,
                share,
                top,
            } => {
                if !needle.is_empty()
                    && !name.to_ascii_lowercase().contains(needle)
                    && !detail.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                matched = true;
                let mut row = CardRow::new(clean_line(name))
                    .value(clean_line(value))
                    .value_color(if *top { BRIGHT } else { BLUE_ACCENT })
                    .detail(clean_line(detail));
                if let Some(share) = share {
                    row = row.bar(*share, BLUE_ACCENT);
                }
                card = card.row(row);
            }
            FleetDataLine::Note { text } => {
                matched = true;
                card = card.note(clean_text(text), AMBER);
            }
            FleetDataLine::Host { .. } | FleetDataLine::Heading { .. } => {}
        }
    }
    (matched && !card.is_empty()).then_some(card)
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::{FleetPrunePreview, FleetTab};
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use crate::test_support::run_headless;

    use super::super::test_fixtures::sample_work_and_data;
    use super::super::test_support::{click_point, make_ctx, raw_viewport};
    use super::super::{show, FleetPanelInput, FleetPanelState};

    /// F2 + V3 (Data tab): clicking Prune emits `wall.fleet.prune <days> --dry-run --preview`
    /// first, promotes `data.prune_preview` to `PendingConfirm`, and expires stale previews past
    /// `PRUNE_PREVIEW_TTL_MS` (re-running the dry-run instead of executing stale delete).
    #[test]
    fn data_tab_prune_runs_dry_run_first_and_promotes_preview_to_confirm() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let p_data = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Data,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();
        let inp = FleetPanelInput {
            placement: &p_data,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 1_000.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp, &mut verbs);
        });
        let prune_pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == "Prune" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                _ => None,
            })
            .expect("Prune button");
        click_point(&ctx, prune_pos, 1280.0, 820.0, &mut state, &inp, &mut verbs);
        assert_eq!(
            verbs,
            vec!["wall.fleet.prune 30 --dry-run --preview".to_string()]
        );
        assert_eq!(state.waiting_prune_dry_run, Some(30));
        assert!(state.pending_confirm.is_none());

        // Dry-run completes and populates `data.prune_preview` -> opens PendingConfirm with output.
        data.prune_preview = Some(FleetPrunePreview {
            days: 30,
            title: "Prune data older than 30 days on host-a?".to_string(),
            body: "The dry run says this would be deleted:\n\n3 old logs (14 MB)\n".to_string(),
            created_at_ms: 1_000.0,
        });
        let inp2 = FleetPanelInput {
            placement: &p_data,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 2,
            now_ms: 5_000.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp2, &mut verbs);
        });
        assert!(state.waiting_prune_dry_run.is_none());
        let c = state
            .pending_confirm
            .as_ref()
            .expect("prune preview must promote to PendingConfirm");
        assert_eq!(c.verb, "wall.fleet.prune 30");
        assert!(c.body.contains("3 old logs (14 MB)"));
        assert!(c.expires_at_ms.is_some());

        // V3 + A3: Advancing past `PRUNE_PREVIEW_TTL_MS` drops the confirm and shows
        // "preview expired, run again" with NO automatic re-run!
        verbs.clear();
        let inp_expired = FleetPanelInput {
            now_ms: 1_000.0 + wall_core::fleet::PRUNE_PREVIEW_TTL_MS + 1.0,
            ..inp2
        };
        let out_expired = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_expired, &mut verbs);
        });
        assert!(
            state.pending_confirm.is_none(),
            "expired prune confirm must drop"
        );
        assert!(
            state.waiting_prune_dry_run.is_none(),
            "expired prune confirm must not start an automatic dry-run"
        );
        assert!(
            state.prune_preview_expired,
            "expired prune confirm must latch prune_preview_expired notice"
        );
        assert!(
            verbs.is_empty(),
            "expired prune confirm must NOT auto-re-run dry-run every 2 minutes: {verbs:?}"
        );
        let expired_text: String = out_expired
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            expired_text.contains("preview expired, run again"),
            "expected expiry notice in Data tab, got:\n{expired_text}"
        );
    }

    #[test]
    fn data_tab_share_bar_paints_exact_proportional_width_without_two_px_floor() {
        use wall_core::fleet::FleetDataLine;

        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.data = vec![FleetDataLine::Item {
            name: "tiny".to_string(),
            value: "1%".to_string(),
            detail: String::new(),
            share: Some(0.01),
            top: false,
        }];
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Data,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 1_000.0,
            selected: None,
            dock_rect: None,
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let mut rendered_input_ids = Vec::new();

        let full = crate::ui::headless_pass(&ctx, raw_viewport(400.0, 400.0), |ui| {
            let _ = super::show_data_tab(
                ui,
                &mut state,
                &input,
                136.0,
                &mut rendered_input_ids,
                &mut verbs,
            );
        });

        // The bar's track (the card's width) and its fill: exactly track × share, no floor.
        let mut tracks = Vec::new();
        let mut bar_fills = Vec::new();
        fn collect(
            shape: &egui::epaint::Shape,
            tracks: &mut Vec<egui::Rect>,
            fills: &mut Vec<egui::Rect>,
        ) {
            match shape {
                egui::epaint::Shape::Rect(r) if (r.rect.height() - 5.0).abs() < 1e-4 => {
                    if r.fill == super::BLUE_ACCENT {
                        fills.push(r.rect);
                    } else if r.fill == crate::panels::docked::BAR_TRACK_BG {
                        tracks.push(r.rect);
                    }
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect(s, tracks, fills);
                    }
                }
                _ => {}
            }
        }
        for cs in &full.shapes {
            collect(&cs.shape, &mut tracks, &mut bar_fills);
        }
        assert_eq!(bar_fills.len(), 1, "expected 1 progress fill rect");
        assert_eq!(tracks.len(), 1, "expected 1 bar track");
        let want = tracks[0].width() * 0.01;
        assert!(
            (bar_fills[0].width() - want).abs() < 1e-3,
            "1% of a {} px bar must paint a {want} px fill, got {} px",
            tracks[0].width(),
            bar_fills[0].width()
        );
    }

    /// t97 cut 3: the Data tab is a card per section of each host: its heading and summary,
    /// a row per item, its notes; the filter keeps the cards with a matching item.
    #[test]
    fn the_data_tab_is_a_card_per_section() {
        use wall_core::fleet::FleetDataLine;
        let item = |name: &str, value: &str| FleetDataLine::Item {
            name: name.to_string(),
            value: value.to_string(),
            detail: String::new(),
            share: Some(0.5),
            top: false,
        };
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.data = vec![
            FleetDataLine::Host {
                name: "host-a".to_string(),
                note: String::new(),
                reachable: true,
                local: true,
            },
            FleetDataLine::Heading {
                title: "transcripts".to_string(),
                summary: "2.1 GB".to_string(),
            },
            item("claude-sessions", "1.4 GB"),
            item("agy-sessions", "0.7 GB"),
            FleetDataLine::Note {
                text: "NOTE_ON_TRANSCRIPTS".to_string(),
            },
            FleetDataLine::Heading {
                title: "caches".to_string(),
                summary: "300 MB".to_string(),
            },
            item("build-cache", "300 MB"),
        ];
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Data,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 1_000.0,
            selected: None,
            dock_rect: None,
            platform: Platform::Mac,
        };
        let shown = |state: &mut FleetPanelState| -> Vec<String> {
            let mut verbs = Vec::new();
            let mut ids = Vec::new();
            let full = crate::ui::headless_pass(&ctx, raw_viewport(800.0, 600.0), |ui| {
                let _ = super::show_data_tab(ui, state, &input, 600.0, &mut ids, &mut verbs);
            });
            crate::test_support::collect_shape_texts(&full.shapes)
        };
        let mut state = FleetPanelState::default();
        let texts = shown(&mut state);
        for want in [
            "transcripts",
            "2.1 GB",
            "claude-sessions",
            "1.4 GB",
            "NOTE_ON_TRANSCRIPTS",
            "caches",
            "build-cache",
        ] {
            assert!(texts.iter().any(|t| t == want), "no {want:?}: {texts:#?}");
        }
        state.filter = "build".to_string();
        let texts = shown(&mut state);
        assert!(texts.iter().any(|t| t == "build-cache"), "{texts:#?}");
        // The transcripts card keeps its note under any filter, as the tab did; its
        // items that do not match are gone.
        assert!(!texts.iter().any(|t| t == "claude-sessions"), "{texts:#?}");
        // A section whose title matches keeps all its items.
        state.filter = "transcripts".to_string();
        let texts = shown(&mut state);
        assert!(texts.iter().any(|t| t == "claude-sessions"), "{texts:#?}");
        assert!(texts.iter().any(|t| t == "agy-sessions"), "{texts:#?}");
        assert!(!texts.iter().any(|t| t == "build-cache"), "{texts:#?}");
    }
}
