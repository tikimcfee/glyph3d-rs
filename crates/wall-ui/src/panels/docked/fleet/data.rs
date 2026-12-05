//! Fleet Data tab: storage usage breakdown and backup/prune controls.

use wall_core::fleet::{FleetDataLine, FleetTab};

use crate::panels::card::draw_bar;
use crate::panels::theme::{BTN_ON_BG, FIELD_BG};

use super::super::{AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, LABEL, MUTED, OK_GREEN, TEXT};
use super::logic::{clean_single_line, clean_text};
use super::state::{
    prune_days_input_id, FleetPanelInput, FleetPanelState, BLUE_ACCENT, GREEN_BG, RED_BG,
};
use super::widgets::{draw_pill, small_button};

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
                .font(egui::FontId::monospace(10.5))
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
                    .font(egui::FontId::monospace(11.0))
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
                    .font(egui::FontId::monospace(10.5))
                    .color(AMBER),
            );
        } else if state.prune_preview_expired {
            ui.label(
                egui::RichText::new("preview expired, run again")
                    .font(egui::FontId::monospace(10.5))
                    .color(AMBER),
            );
        }
    });

    if !input.data.is_tab_loaded(FleetTab::Data) && input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("Loading storage data…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }
    if input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("No storage data reported.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    let mut current_collapsed = false;
    for (idx, line) in input.data.data.iter().enumerate() {
        match line {
            FleetDataLine::Host {
                name,
                note,
                reachable,
                local,
            } => {
                let key = format!("data:{name}");
                let collapsed = state.collapsed_hosts.contains(&key);
                current_collapsed = collapsed;
                let arrow = if collapsed { "▸" } else { "▾" };
                let suffix = if *local { " (local)" } else { "" };
                let fg = if *reachable { BRIGHT } else { ERR_RED };
                ui.push_id(("data_host", name.as_str(), idx), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if small_button(
                            ui,
                            &format!("{arrow} {}{suffix}", clean_single_line(name, 40)),
                            fg,
                            BTN_ON_BG,
                        ) {
                            if collapsed {
                                state.collapsed_hosts.remove(&key);
                            } else {
                                state.collapsed_hosts.insert(key);
                            }
                        }
                        if !note.is_empty() {
                            ui.label(
                                egui::RichText::new(clean_single_line(note, 80))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(DESC_TEXT),
                            );
                        }
                    });
                });
            }
            FleetDataLine::Heading { title, summary } => {
                if current_collapsed {
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(clean_single_line(title, 64))
                            .font(egui::FontId::monospace(11.0))
                            .strong()
                            .color(LABEL),
                    );
                    if !summary.is_empty() {
                        draw_pill(ui, summary, MUTED, FIELD_BG);
                    }
                });
            }
            FleetDataLine::Item {
                name,
                value,
                detail,
                share,
                top,
            } => {
                if current_collapsed {
                    continue;
                }
                if !needle.is_empty()
                    && !name.to_ascii_lowercase().contains(&needle)
                    && !detail.to_ascii_lowercase().contains(&needle)
                {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(clean_single_line(name, 64))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(if *top { BRIGHT } else { TEXT }),
                            );
                            if !value.is_empty() {
                                draw_pill(ui, value, BLUE_ACCENT, FIELD_BG);
                            }
                            if !detail.is_empty() {
                                ui.label(
                                    egui::RichText::new(clean_single_line(detail, 96))
                                        .font(egui::FontId::monospace(10.0))
                                        .color(DESC_TEXT),
                                );
                            }
                        });
                        if let Some(frac) = share {
                            draw_bar(ui, (inner_w - 36.0).max(60.0), *frac, BLUE_ACCENT);
                        }
                    });
                });
            }
            FleetDataLine::Note { text } => {
                if current_collapsed {
                    continue;
                }
                ui.label(
                    egui::RichText::new(format!("  {}", clean_text(text)))
                        .font(egui::FontId::monospace(10.5))
                        .color(AMBER),
                );
            }
        }
    }
    focused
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
            title: "Prune data older than 30 days on IL-Air-M2?".to_string(),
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

        // inner_w = 136.0 -> bar width = (136.0 - 36.0).max(60.0) = 100.0 px.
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

        let mut bar_fills = Vec::new();
        fn collect(shape: &egui::epaint::Shape, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::epaint::Shape::Rect(r)
                    if r.fill == super::BLUE_ACCENT && (r.rect.height() - 5.0).abs() < 1e-4 =>
                {
                    out.push(r.rect);
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect(s, out);
                    }
                }
                _ => {}
            }
        }
        for cs in &full.shapes {
            collect(&cs.shape, &mut bar_fills);
        }
        assert_eq!(bar_fills.len(), 1, "expected 1 progress fill rect");
        assert!(
            (bar_fills[0].width() - 1.0).abs() < 1e-4,
            "1% of 100 px bar must paint a 1.0 px fill, got {} px",
            bar_fills[0].width()
        );
    }
}
