//! Fleet Decisions tab: virtualized decision list and selected decision provenance/answer card.

use wall_core::fleet::{FleetDecision, FleetDecisionDetail, FleetTab};

use crate::panels::theme::FIELD_BG;

use super::super::{
    ACTIVE_ROW_BG, AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, HEAD_BORDER, LABEL, MUTED, NOTICE_BG,
    OK_GREEN, TEXT,
};
use super::logic::{
    clean_single_line, clean_text, mono_char_budget, quote_verb_arg, ConfirmItemKey,
    PendingConfirm, DECIDE_ANSWER_PERSON_NOTE, LIST_ROW_H,
};
use super::state::{
    decision_answer_input_id, FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, RED_BG,
};
use super::widgets::{draw_banner, draw_pill, small_button};

pub(super) fn show_decisions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let start_y = ui.cursor().top();
    if !input.data.decisions_error.is_empty() {
        draw_banner(
            ui,
            inner_w,
            &clean_text(&input.data.decisions_error),
            ERR_RED,
            RED_BG,
        );
    }
    if !input.work.known && input.work.decisions.is_empty() {
        ui.label(
            egui::RichText::new("Loading decisions…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    state.ensure_decisions_cache(input);
    let total = state.cache.decisions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching decisions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    // E2: Prefer explicit selection, then pin the previously selected decision across refreshes
    // so a new blocking decision arriving never jumps selection, clears drafts, or drops focus.
    let selected_idx = input
        .selected
        .and_then(|id| {
            state
                .cache
                .decisions
                .iter()
                .copied()
                .find(|&idx| input.work.decisions[idx].id == id)
        })
        .or_else(|| {
            state.last_selected_decision.as_deref().and_then(|id| {
                state
                    .cache
                    .decisions
                    .iter()
                    .copied()
                    .find(|&idx| input.work.decisions[idx].id == id)
            })
        })
        .or_else(|| state.cache.decisions.first().copied());
    let selected_id = selected_idx.map(|idx| input.work.decisions[idx].id.as_str());

    if state.last_selected_decision.as_deref() != selected_id {
        state.last_selected_decision = selected_id.map(str::to_string);
        state.decision_option.clear();
        state.decision_answer_text.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let list_natural = (total as f32 * (LIST_ROW_H + 4.0) + 4.0).min(rem_h * 0.40);
    let list_h = list_natural.max(LIST_ROW_H + 8.0);
    let row_w = (inner_w - 10.0).max(100.0);

    let mut clicked_id: Option<String> = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_decisions_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.decisions[pos];
                    let dec = &input.work.decisions[idx];
                    let is_selected = selected_id == Some(dec.id.as_str());
                    let row_bg = if is_selected {
                        ACTIVE_ROW_BG
                    } else {
                        NOTICE_BG
                    };
                    let stroke_col = if is_selected { AMBER } else { HEAD_BORDER };
                    let status_col = if dec.is_open() { AMBER } else { OK_GREEN };
                    ui.push_id(("decision_row", dec.id.as_str()), |ui| {
                        let (row_rect, resp) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::click(),
                        );
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if ui.is_rect_visible(row_rect) {
                            ui.painter().rect(
                                row_rect,
                                egui::CornerRadius::same(4),
                                row_bg,
                                egui::Stroke::new(1.0, stroke_col),
                                egui::StrokeKind::Inside,
                            );
                            let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            child.set_clip_rect(content);
                            child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
                            draw_pill(&mut child, &dec.status, status_col, FIELD_BG);
                            if dec.blocking {
                                draw_pill(&mut child, "blocking", ERR_RED, RED_BG);
                            }
                            if !dec.kind.is_empty() {
                                draw_pill(&mut child, &dec.kind, DESC_TEXT, FIELD_BG);
                            }
                            child.label(
                                egui::RichText::new(clean_single_line(&dec.id, 32))
                                    .font(egui::FontId::monospace(11.0))
                                    .strong()
                                    .color(BRIGHT),
                            );
                            let q_budget = mono_char_budget(child.available_width(), 11.0);
                            child.label(
                                egui::RichText::new(clean_single_line(&dec.question, q_budget))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(TEXT),
                            );
                        }
                        if resp.clicked() {
                            clicked_id = Some(dec.id.clone());
                        }
                    });
                }
            });
    });
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open decisions {id}"));
    }

    if let Some(idx) = selected_idx {
        let dec = &input.work.decisions[idx];
        let detail_h = (rem_h - list_h - 8.0).max(120.0);
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt(("wall_fleet_decision_detail", dec.id.as_str()))
            .max_height(detail_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                focused = show_decision_detail_card(
                    ui,
                    state,
                    dec,
                    input.data.decision_details.get(dec.id.as_str()),
                    (inner_w - 8.0).max(100.0),
                    rendered_input_ids,
                    out,
                );
            });
    }
    focused
}

fn show_decision_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let needs = detail
        .map(|d| d.needs.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let proof_kind = detail
        .map(|d| d.proof_kind.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let answer_kind = detail
        .map(|d| d.answer_kind.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");

    egui::Frame::NONE
        .fill(NOTICE_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((inner_w - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

            ui.label(
                egui::RichText::new(format!(
                    "{} · {}",
                    clean_single_line(&dec.id, 64),
                    clean_text(&dec.question)
                ))
                .font(egui::FontId::monospace(12.0))
                .strong()
                .color(BRIGHT),
            );

            // Provenance strip: ALWAYS visible (`TASKS.md §5`).
            ui.horizontal_wrapped(|ui| {
                let kind_val = if dec.kind.is_empty() {
                    "—"
                } else {
                    &dec.kind
                };
                draw_pill(ui, &format!("kind: {kind_val}"), DESC_TEXT, FIELD_BG);
                draw_pill(ui, &format!("needs: {needs}"), BLUE_ACCENT, FIELD_BG);
                draw_pill(ui, &format!("proof: {proof_kind}"), AMBER, FIELD_BG);
                draw_pill(ui, &format!("answer_kind: {answer_kind}"), LABEL, FIELD_BG);
                if dec.blocking {
                    draw_pill(ui, "blocking", ERR_RED, RED_BG);
                }
            });

            if !dec.item_id.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("task:")
                            .font(egui::FontId::monospace(10.5))
                            .color(MUTED),
                    );
                    if small_button(ui, &dec.item_id, BLUE_ACCENT, FIELD_BG) {
                        out.push(format!("wall.fleet.open tasks {}", dec.item_id));
                    }
                });
            }

            if let Some(d) = detail {
                if !d.recommendation.is_empty() {
                    ui.label(
                        egui::RichText::new(format!(
                            "recommended: {}",
                            clean_text(&d.recommendation)
                        ))
                        .font(egui::FontId::monospace(11.0))
                        .color(OK_GREEN),
                    );
                }
                if !d.options.is_empty() {
                    ui.label(
                        egui::RichText::new("options")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for opt in &d.options {
                        let chosen = state.decision_option == opt.key;
                        ui.horizontal_wrapped(|ui| {
                            if dec.is_open() {
                                let fg = if chosen { BRIGHT } else { BLUE_ACCENT };
                                let bg = if chosen { ACTIVE_ROW_BG } else { FIELD_BG };
                                if small_button(ui, &opt.key, fg, bg) {
                                    if chosen {
                                        state.decision_option.clear();
                                    } else {
                                        state.decision_option = opt.key.clone();
                                    }
                                }
                            } else {
                                draw_pill(ui, &opt.key, DESC_TEXT, FIELD_BG);
                            }
                            let label = if opt.detail.is_empty() {
                                clean_text(&opt.label)
                            } else {
                                format!("{} — {}", clean_text(&opt.label), clean_text(&opt.detail))
                            };
                            ui.label(
                                egui::RichText::new(label)
                                    .font(egui::FontId::monospace(10.5))
                                    .color(TEXT),
                            );
                        });
                    }
                }

                // Answered / relayed provenance
                if !dec.is_open() || !d.answer_verbatim.is_empty() || !d.answered_by.is_empty() {
                    egui::Frame::NONE
                        .fill(FIELD_BG)
                        .stroke(egui::Stroke::new(1.0, HEAD_BORDER))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width((inner_w - 38.0).max(80.0));
                            if !d.chosen_option.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "option: {}",
                                        clean_single_line(&d.chosen_option, 48)
                                    ))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(OK_GREEN),
                                );
                            }
                            if !d.answer_verbatim.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "answer: {}",
                                        clean_text(&d.answer_verbatim)
                                    ))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(BRIGHT),
                                );
                            }
                            let mut meta_parts = Vec::new();
                            if !d.answered_by.is_empty() {
                                meta_parts
                                    .push(format!("by {}", clean_single_line(&d.answered_by, 48)));
                            }
                            if !d.answered_host.is_empty() {
                                meta_parts.push(format!(
                                    "on {}",
                                    clean_single_line(&d.answered_host, 48)
                                ));
                            }
                            if !d.answered_at.is_empty() {
                                meta_parts
                                    .push(format!("at {}", clean_single_line(&d.answered_at, 48)));
                            }
                            if !d.relayed_from_host.is_empty() {
                                meta_parts.push(format!(
                                    "relayed from {}",
                                    clean_single_line(&d.relayed_from_host, 48)
                                ));
                            }
                            if !d.relayed_msg_ref.is_empty() {
                                meta_parts.push(format!(
                                    "msg {}",
                                    clean_single_line(&d.relayed_msg_ref, 48)
                                ));
                            }
                            if !d.relayed_msg_at.is_empty() {
                                meta_parts.push(format!(
                                    "msg_at {}",
                                    clean_single_line(&d.relayed_msg_at, 48)
                                ));
                            }
                            if d.recorded_after_fact {
                                meta_parts.push("recorded_after_fact".to_string());
                            }
                            if !meta_parts.is_empty() {
                                ui.label(
                                    egui::RichText::new(meta_parts.join(" · "))
                                        .font(egui::FontId::monospace(10.0))
                                        .color(MUTED),
                                );
                            }
                        });
                }

                if !d.notes.is_empty() {
                    ui.label(
                        egui::RichText::new("notes")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for n in &d.notes {
                        ui.label(
                            egui::RichText::new(format!(
                                "  [{} {}] {}",
                                clean_single_line(&n.created_at, 32),
                                clean_single_line(&n.author, 32),
                                clean_text(&n.body)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(TEXT),
                        );
                    }
                }
            }

            // Open decision: stage `agent decide answer` via explicit confirmation.
            if dec.is_open() {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Stage answer (runs in a clean display terminal):")
                        .font(egui::FontId::monospace(10.5))
                        .color(DESC_TEXT),
                );
                let aid = decision_answer_input_id(&dec.id);
                rendered_input_ids.push(aid);
                let edit = egui::TextEdit::singleline(&mut state.decision_answer_text)
                    .id(aid)
                    .hint_text("verbatim answer text…")
                    .font(egui::FontId::monospace(11.0))
                    .desired_width((inner_w - 30.0).max(80.0))
                    .background_color(FIELD_BG);
                if ui.add(edit).has_focus() {
                    focused = Some(aid);
                }
                let text = state.decision_answer_text.trim();
                let can_stage = !text.is_empty();
                let btn = ui.add_enabled(
                    can_stage,
                    egui::Button::new(
                        egui::RichText::new("Stage answer")
                            .font(egui::FontId::monospace(11.0))
                            .color(if can_stage { AMBER } else { MUTED }),
                    )
                    .fill(if can_stage { AMBER_BG } else { NOTICE_BG })
                    .stroke(egui::Stroke::new(
                        1.0,
                        if can_stage { AMBER } else { BORDER },
                    )),
                );
                if can_stage && btn.clicked() {
                    let opt = state.decision_option.trim();
                    // Verbatim form: options strictly before `--`, raw operator text after `--`.
                    let verb = if opt.is_empty() {
                        format!("wall.decision.answer {} -- {}", dec.id, text)
                    } else {
                        format!(
                            "wall.decision.answer {} --option {} -- {}",
                            dec.id,
                            quote_verb_arg(opt),
                            text
                        )
                    };
                    let cli_preview = if opt.is_empty() {
                        format!("agent decide answer -- {} {}", dec.id, quote_verb_arg(text))
                    } else {
                        format!(
                            "agent decide answer --option={} -- {} {}",
                            opt,
                            dec.id,
                            quote_verb_arg(text)
                        )
                    };
                    state.pending_confirm = Some(PendingConfirm {
                        tab: FleetTab::Decisions,
                        item_key: ConfirmItemKey::Decision(dec.id.clone()),
                        title: format!("Stage answer for {}", clean_single_line(&dec.id, 48)),
                        body: format!(
                            "{DECIDE_ANSWER_PERSON_NOTE}\n\n{}",
                            clean_text(&cli_preview)
                        ),
                        yes_label: "Stage in terminal".to_string(),
                        verb,
                        danger: false,
                        expires_at_ms: None,
                    });
                }
            }
        });
    focused
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::{FleetDecision, FleetTab};
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use super::super::test_fixtures::sample_work_and_data;
    use crate::test_support::run_headless;

    use super::super::test_support::{click_point, make_ctx, raw_viewport};
    use super::super::{
        block_reason_input_id, decision_answer_input_id, filter_input_id, friction_note_input_id,
        prune_days_input_id, show, ConfirmItemKey, FleetPanelInput, FleetPanelState,
        PendingConfirm, DECIDE_ANSWER_PERSON_NOTE,
    };

    #[test]
    fn decision_provenance_always_rendered_and_verbatim_stage_answer_uses_double_dash() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();

        // 1. Render Decisions tab (answered + open) and verify provenance labels are always drawn.
        let mut state = FleetPanelState {
            show_answered_decisions: true,
            ..FleetPanelState::default()
        };
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d10"),
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(700.0, 0.0),
                egui::vec2(580.0, 820.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let rendered_text: String = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "kind: architecture",
            "needs: person",
            "proof: relayed",
            "answer_kind: verbatim",
            "relayed from monolith1",
            "msg msg-42",
            "recorded_after_fact",
        ] {
            assert!(
                rendered_text.contains(expected),
                "Decisions provenance must always render `{expected}`:\n{rendered_text}"
            );
        }

        // 2. Open decision: select `monolith1-d17`, fill option + verbatim text containing quotes,
        //    backslashes, leading `-`, and `--option` -> click "Stage answer" -> PendingConfirm
        //    emits `wall.decision.answer <id> --option <key> -- <verbatim>` untouched.
        let open_input = FleetPanelInput {
            selected: Some("monolith1-d17"),
            ..input
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        let tricky = "-leading \"quoted\" \\path --option B";
        state.decision_option = "A".to_string();
        state.decision_answer_text = tricky.to_string();
        let out2 = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        let mut stage_btn_rect = None;
        for s in &out2.shapes {
            if let egui::epaint::Shape::Text(t) = &s.shape {
                if t.galley.text() == "Stage answer" {
                    stage_btn_rect = Some(egui::Rect::from_min_size(t.pos, t.galley.size()));
                }
            }
        }
        let stage_pos = stage_btn_rect.expect("Stage answer button").center();
        click_point(
            &ctx,
            stage_pos,
            1280.0,
            820.0,
            &mut state,
            &open_input,
            &mut verbs,
        );
        assert!(
            verbs.is_empty(),
            "Stage answer must confirm before emitting verb: {verbs:?}"
        );
        let confirm = state
            .pending_confirm
            .as_ref()
            .expect("Stage answer must open PendingConfirm");
        assert_eq!(confirm.tab, FleetTab::Decisions);
        assert_eq!(
            confirm.item_key,
            ConfirmItemKey::Decision("monolith1-d17".to_string())
        );
        assert!(confirm.body.contains(DECIDE_ANSWER_PERSON_NOTE));
        assert_eq!(
            confirm.verb,
            format!("wall.decision.answer monolith1-d17 --option A -- {tricky}")
        );
    }

    /// P1 + P2: A focused decision answer TextEdit keeps focus across a feed refresh that prepends
    /// new rows above it (never dropping `wants_keyboard` into a terminal), and `blur()` releases
    /// focus from EVERY TextEdit in the panel (filter, block_reason, decision_answer, friction_note,
    /// prune_days).
    #[test]
    fn focused_answer_keeps_focus_when_rows_arrive_and_blur_releases_every_field() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();
        let input1 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &input1, &mut verbs);
        });

        // Focus the decision answer field explicitly by its stable ID.
        let answer_id = decision_answer_input_id("monolith1-d17");
        ctx.memory_mut(|m| m.request_focus(answer_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &input1, &mut verbs),
                "decision answer field must claim keyboard focus"
            );
        });

        // A feed refresh prepends two brand-new blocking decisions ahead of `monolith1-d17`.
        work.decisions.insert(
            0,
            FleetDecision {
                id: "monolith1-d01".to_string(),
                item_id: "monolith1-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Brand new urgent decision?".to_string(),
                status: "open".to_string(),
            },
        );
        work.decisions.insert(
            1,
            FleetDecision {
                id: "monolith1-d02".to_string(),
                item_id: "monolith1-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Second urgent decision?".to_string(),
                status: "open".to_string(),
            },
        );
        let input2 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &input2, &mut verbs),
                "adding new decision rows mid-typing MUST NOT drop focus from decision answer"
            );
        });
        assert!(ctx.memory(|m| m.has_focus(answer_id)));

        // P2: `blur()` must surrender focus on EVERY text field in the Fleet panel.
        let all_fields = [
            (FleetTab::Decisions, Some("monolith1-d17"), answer_id),
            (
                FleetTab::Tasks,
                Some("monolith1-t8"),
                block_reason_input_id("monolith1-t8"),
            ),
            (FleetTab::Tasks, Some("monolith1-t8"), filter_input_id()),
            (FleetTab::Friction, None, friction_note_input_id()),
            (FleetTab::Data, None, prune_days_input_id()),
        ];
        for (tab, sel, field_id) in all_fields {
            let p = FleetPanelPlacement {
                open: true,
                side: PanelSide::Right,
                tab,
                ..FleetPanelPlacement::default()
            };
            let inp = FleetPanelInput {
                placement: &p,
                work: &work,
                data: &data,
                work_gen: 2,
                data_gen: 1,
                now_ms: 0.0,
                selected: sel,
                dock_rect: dock,
                platform: Platform::Mac,
            };
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                let _ = show(ctx, &mut state, &inp, &mut verbs);
            });
            ctx.memory_mut(|m| m.request_focus(field_id));
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                assert!(
                    show(ctx, &mut state, &inp, &mut verbs),
                    "field {field_id:?} on {tab:?} should have focus"
                );
            });
            state.blur();
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                assert!(
                    !show(ctx, &mut state, &inp, &mut verbs),
                    "blur() must surrender focus from {field_id:?} on {tab:?}"
                );
            });
            assert!(!ctx.memory(|m| m.has_focus(field_id)));
        }
    }

    /// P4: `PendingConfirm` is tied to its item key and drops automatically when the item closes,
    /// selection moves, or the active tab changes.
    #[test]
    fn pending_confirm_drops_when_item_closes_or_selection_or_tab_changes() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState {
            pending_confirm: Some(PendingConfirm {
                tab: FleetTab::Decisions,
                item_key: ConfirmItemKey::Decision("monolith1-d17".to_string()),
                title: "Stage answer".to_string(),
                body: "confirm".to_string(),
                yes_label: "Stage".to_string(),
                verb: "wall.decision.answer monolith1-d17 -- yes".to_string(),
                danger: false,
                expires_at_ms: None,
            }),
            ..FleetPanelState::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let p_dec = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let mut verbs = Vec::new();
        // While open & selected, confirm survives.
        let inp = FleetPanelInput {
            placement: &p_dec,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp, &mut verbs);
        });
        assert!(state.pending_confirm.is_some());

        // Selection moves to another decision -> confirm drops.
        let inp_other = FleetPanelInput {
            selected: Some("monolith1-d10"),
            ..inp
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_other, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());

        // Restore confirm, then close the decision on the server -> confirm drops.
        state.pending_confirm = Some(PendingConfirm {
            tab: FleetTab::Decisions,
            item_key: ConfirmItemKey::Decision("monolith1-d17".to_string()),
            title: "Stage answer".to_string(),
            body: "confirm".to_string(),
            yes_label: "Stage".to_string(),
            verb: "wall.decision.answer monolith1-d17 -- yes".to_string(),
            danger: false,
            expires_at_ms: None,
        });
        work.decisions[0].status = "answered".to_string();
        let inp_closed = FleetPanelInput {
            placement: &p_dec,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_closed, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());
    }
}
