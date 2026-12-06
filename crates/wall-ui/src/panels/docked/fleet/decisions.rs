//! Fleet Decisions tab: the decision list (rows wrap; only those in view are laid out) and
//! the selected decision's provenance/answer card.

use wall_core::fleet::{FleetDecision, FleetDecisionDetail, FleetTab};

use crate::panels::theme::FIELD_BG;

use super::super::{
    ACTIVE_ROW_BG, AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, MUTED, NOTICE_BG, OK_GREEN, TEXT,
};
use super::logic::{
    clean_line, clean_text, folds_of, quote_verb_arg, ConfirmItemKey, PendingConfirm,
    DECIDE_ANSWER_PERSON_NOTE, LIST_ROW_H,
};
use super::state::{
    decision_answer_input_id, FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, RED_BG,
};
use super::widgets::{draw_banner, small_button};
use crate::panels::card::Card;
use crate::panels::text::{content_key, row_key, show_wrapped_rows, WrapText};
use std::collections::BTreeSet;
use wall_core::router::quote_verb_token;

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
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return None;
    }

    state.ensure_decisions_cache(input);
    let total = state.cache.decisions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching decisions.")
                .font(egui::FontId::proportional(11.5))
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
    // The selected card (explicitly, or the first when none is: E2 keeps a draft typed for it)
    // is outlined and shows the actions; the bar under the list is for it.
    let acting_id = selected_id;

    if state.last_selected_decision.as_deref() != selected_id {
        state.last_selected_decision = selected_id.map(str::to_string);
        state.decision_option.clear();
        state.decision_answer_text.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let n = state.cache.decisions.len();
    // Rows keep their heights while their content (the record, its detail, its open folds)
    // is unchanged, however often the data refreshes.
    let generation = content_key(&(
        state.cache.epoch,
        input.data_gen,
        &state.open_folds,
        acting_id,
    ));
    {
        let cache = &mut state.cache;
        let folds = &state.open_folds;
        cache.decisions_rows.sync(generation, n, row_w, |i| {
            let d = &input.work.decisions[cache.decisions[i]];
            let selected = acting_id == Some(d.id.as_str());
            decision_row_key(
                d,
                input.data.decision_details.get(d.id.as_str()),
                folds,
                selected,
            )
        });
    }
    // The cards take the room; the selected open decision's answer bar sits under them.
    let selected_dec = acting_id.and_then(|id| input.work.decisions.iter().find(|d| d.id == id));
    let answerable = selected_dec.filter(|d| d.is_open());
    let has_options = answerable.is_some_and(|d| {
        input
            .data
            .decision_details
            .get(d.id.as_str())
            .is_some_and(|det| !det.options.is_empty())
    });
    let bar_h = match (answerable.is_some(), has_options) {
        (false, _) => 0.0,
        (true, false) => state.cache.answer_bar_h.unwrap_or(40.0),
        (true, true) => state.cache.answer_bar_h.unwrap_or(68.0),
    };
    let list_h = (rem_h - bar_h - 4.0).max(LIST_ROW_H + 8.0);

    let mut clicked_id: Option<String> = None;
    let mut toggled: Option<(String, String)> = None;
    let mut open_task: Option<String> = None;
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_decisions_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    let folds = &state.open_folds;
    let card = |dec: &FleetDecision, selected: bool| {
        decision_card(
            dec,
            input.data.decision_details.get(dec.id.as_str()),
            folds,
            selected,
        )
    };
    show_wrapped_rows(
        ui,
        area,
        &mut cache.decisions_rows,
        LIST_ROW_H,
        6.0,
        |ui, pos| {
            let dec = &input.work.decisions[cache.decisions[pos]];
            card(dec, acting_id == Some(dec.id.as_str())).height(ui, row_w)
        },
        |ui, pos| {
            let dec = &input.work.decisions[cache.decisions[pos]];
            let selected = acting_id == Some(dec.id.as_str());
            let resp = ui
                .push_id(("decision_card", dec.id.as_str()), |ui| {
                    card(dec, selected).show(ui, row_w)
                })
                .inner;
            if resp.title_clicked {
                clicked_id = Some(dec.id.clone());
            }
            if let Some(key) = resp.toggled {
                toggled = Some((dec.id.clone(), key));
            }
            if resp.clicked == Some(0) && !dec.item_id.is_empty() {
                open_task = Some(dec.item_id.clone());
            }
            resp.response.rect.height()
        },
    );
    if let Some((id, key)) = toggled {
        if !state.open_folds.remove(&key) {
            state.open_folds.insert(key);
            // A decision's options and context come with its detail, read when it is opened.
            if !input.data.decision_details.contains_key(id.as_str()) {
                state.pending_confirm = None;
                out.push(format!(
                    "wall.fleet.open decisions {}",
                    quote_verb_token(&id)
                ));
            }
        }
    }
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!(
            "wall.fleet.open decisions {}",
            quote_verb_token(&id)
        ));
    }

    if let Some(id) = open_task {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open tasks {}", quote_verb_token(&id)));
    }

    if let Some(dec) = answerable {
        let bar_top = ui.cursor().top();
        ui.add_space(4.0);
        focused = answer_bar(
            ui,
            state,
            dec,
            input.data.decision_details.get(dec.id.as_str()),
            inner_w,
            rendered_input_ids,
        );
        let drawn = ui.cursor().top() - bar_top;
        if state
            .cache
            .answer_bar_h
            .is_none_or(|h| (h - drawn).abs() > 0.5)
        {
            // The list was sized for the old height: one more frame sizes it for this one.
            ui.ctx().request_repaint();
        }
        state.cache.answer_bar_h = Some(drawn);
    }
    focused
}

/// The selected open decision's answer: an option (when it has any), the operator's
/// verbatim words, and Stage answer, which confirms first and stages `agent decide answer`
/// in a display terminal (never runs it here).
fn answer_bar(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
) -> Option<egui::Id> {
    let mut focused = None;
    if let Some(d) = detail.filter(|d| !d.options.is_empty()) {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!("answer {} with:", clean_line(&dec.id)))
                    .font(egui::FontId::proportional(11.0))
                    .color(DESC_TEXT),
            );
            for opt in &d.options {
                let chosen = state.decision_option == opt.key;
                let fg = if chosen { BRIGHT } else { BLUE_ACCENT };
                let bg = if chosen { ACTIVE_ROW_BG } else { FIELD_BG };
                if small_button(ui, &opt.key, fg, bg) {
                    if chosen {
                        state.decision_option.clear();
                    } else {
                        state.decision_option = opt.key.clone();
                    }
                }
            }
        });
    }
    ui.horizontal(|ui| {
        let aid = decision_answer_input_id(&dec.id);
        rendered_input_ids.push(aid);
        let edit = egui::TextEdit::singleline(&mut state.decision_answer_text)
            .id(aid)
            .hint_text(format!("verbatim answer to {}…", clean_line(&dec.id)))
            .font(egui::FontId::proportional(11.0))
            .desired_width((inner_w - 130.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(aid);
        }
        let text = state.decision_answer_text.trim().to_string();
        let can_stage = !text.is_empty();
        let btn = ui.add_enabled(
            can_stage,
            egui::Button::new(
                egui::RichText::new("Stage answer")
                    .font(egui::FontId::proportional(11.0))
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
                format!(
                    "wall.decision.answer {} -- {}",
                    quote_verb_token(&dec.id),
                    text
                )
            } else {
                format!(
                    "wall.decision.answer {} --option {} -- {}",
                    quote_verb_token(&dec.id),
                    quote_verb_arg(opt),
                    text
                )
            };
            let cli_preview = if opt.is_empty() {
                format!(
                    "agent decide answer -- {} {}",
                    quote_verb_token(&dec.id),
                    quote_verb_arg(&text)
                )
            } else {
                format!(
                    "agent decide answer --option={} -- {} {}",
                    quote_verb_token(opt),
                    quote_verb_token(&dec.id),
                    quote_verb_arg(&text)
                )
            };
            state.pending_confirm = Some(PendingConfirm {
                tab: FleetTab::Decisions,
                item_key: ConfirmItemKey::Decision(dec.id.clone()),
                title: format!("Stage answer for {}", clean_line(&dec.id)),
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
    });
    focused
}

/// A decision card's row key: what its card draws: the decision's fields, its detail's
/// options, context and notes once loaded, its open folds.
fn decision_row_key(
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    folds: &BTreeSet<String>,
    selected: bool,
) -> u64 {
    use std::hash::Hash as _;
    row_key(|h| {
        (
            &dec.id,
            &dec.item_id,
            &dec.kind,
            dec.blocking,
            &dec.question,
            &dec.status,
        )
            .hash(h);
        if let Some(d) = detail {
            for o in &d.options {
                (&o.key, &o.label, &o.detail).hash(h);
            }
            (
                &d.chosen_option,
                &d.recommendation,
                &d.needs,
                &d.asked_by,
                &d.asked_at,
            )
                .hash(h);
            d.answer_verbatim.hash(h);
            for n in &d.notes {
                (&n.author, &n.created_at, &n.body).hash(h);
            }
        }
        if let Some(d) = detail {
            (
                &d.answered_by,
                &d.answered_host,
                &d.answered_at,
                &d.relayed_from_host,
            )
                .hash(h);
            (&d.relayed_msg_ref, &d.relayed_msg_at, d.recorded_after_fact).hash(h);
            (&d.proof_kind, &d.answer_kind).hash(h);
        }
        folds_of(folds, &format!("decision:{}:", dec.id)).hash(h);
        // A selected card shows its action (the task it is for).
        (selected && !dec.item_id.is_empty()).hash(h);
    })
}

/// A decision's card: its status, whether it blocks, its kind, its id and the task it is
/// for at the top, its question, then its options, context and notes, each closed until
/// "answered: <option> <label> — <words> · <when>" for an answered decision, `None` for one
/// not answered.
fn answered_line(d: &FleetDecisionDetail) -> Option<WrapText> {
    if d.chosen_option.is_empty() && d.answer_verbatim.is_empty() && d.answered_by.is_empty() {
        return None;
    }
    let mut line = WrapText::new().sans("answered: ", 11.5, DESC_TEXT);
    if !d.chosen_option.is_empty() {
        line = line.mono(format!("{} ", clean_line(&d.chosen_option)), 11.0, OK_GREEN);
        if let Some(o) = d.options.iter().find(|o| o.key == d.chosen_option) {
            line = line.sans(format!("{} ", clean_line(&o.label)), 11.5, OK_GREEN);
        }
    }
    if !d.answer_verbatim.is_empty() {
        let lead = if d.chosen_option.is_empty() {
            ""
        } else {
            "— "
        };
        line = line.sans(
            format!("{lead}{} ", clean_text(&d.answer_verbatim)),
            11.5,
            OK_GREEN,
        );
    }
    if !d.answered_at.is_empty() {
        line = line.mono(format!("· {}", clean_line(&d.answered_at)), 10.5, MUTED);
    }
    Some(line)
}

/// opened.
fn decision_card(
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    open_folds: &BTreeSet<String>,
    selected: bool,
) -> Card {
    let open = dec.is_open();
    let mut header = WrapText::new().pill(
        clean_line(&dec.status),
        10.0,
        if open { AMBER } else { OK_GREEN },
        FIELD_BG,
    );
    if dec.blocking {
        header = header.pill("blocking", 10.0, ERR_RED, RED_BG);
    }
    if !dec.kind.is_empty() {
        header = header.pill(clean_line(&dec.kind), 10.0, DESC_TEXT, FIELD_BG);
    }
    header = header.mono(clean_line(&dec.id), 11.0, BRIGHT);
    if !dec.item_id.is_empty() {
        header = header.mono(format!(" for {}", clean_line(&dec.item_id)), 10.5, MUTED);
    }
    let mut card = Card::new(clean_line(&dec.question))
        .title_color(TEXT)
        .header(header)
        .status(if open { AMBER } else { OK_GREEN })
        .selectable(selected);
    if selected && !dec.item_id.is_empty() {
        card = card.action(format!("Open {}", clean_line(&dec.item_id)));
    }
    let key = |fold: &str| format!("decision:{}:{fold}", dec.id);
    let is_open = |fold: &str| open_folds.contains(&key(fold));
    let Some(d) = detail else {
        return card.fold(
            key("options"),
            "options",
            "opens the decision to read them",
            vec![WrapText::new().sans("loading…", 11.0, MUTED)],
            is_open("options"),
        );
    };
    // An answered decision says so on its face: the option chosen (and its label), the
    // words, and when; who and how stay in the context fold.
    if let Some(line) = answered_line(d) {
        card = card.text(line);
    }
    if !d.options.is_empty() {
        let n = d.options.len();
        card = card.fold(
            key("options"),
            "options",
            if n == 1 {
                "1 option".to_string()
            } else {
                format!("{n} options")
            },
            d.options
                .iter()
                .map(|o| {
                    let chosen = !d.chosen_option.is_empty() && o.key == d.chosen_option;
                    let mut t = WrapText::new().mono(
                        format!("{} ", clean_line(&o.key)),
                        11.0,
                        if chosen { OK_GREEN } else { BRIGHT },
                    );
                    t = t.sans(clean_line(&o.label), 11.5, TEXT);
                    if !o.detail.is_empty() {
                        t = t.sans(format!(" — {}", clean_text(&o.detail)), 11.0, DESC_TEXT);
                    }
                    t
                })
                .collect(),
            is_open("options"),
        );
    }
    let mut context = Vec::new();
    for (label, text) in [("recommends", &d.recommendation), ("needs", &d.needs)] {
        if !text.is_empty() {
            context.push(
                WrapText::new()
                    .sans(format!("{label}: "), 11.0, DESC_TEXT)
                    .sans(clean_text(text), 11.5, TEXT),
            );
        }
    }
    let asked: Vec<String> = [&d.asked_by, &d.asked_at]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| clean_line(s))
        .collect();
    if !asked.is_empty() {
        context.push(WrapText::new().mono(format!("asked {}", asked.join(" · ")), 10.5, MUTED));
    }
    // Who answered, where, and how it came: as the detail pane listed it.
    let mut provenance = Vec::new();
    for (label, value) in [
        ("by", &d.answered_by),
        ("on", &d.answered_host),
        ("at", &d.answered_at),
        ("relayed from", &d.relayed_from_host),
        ("msg", &d.relayed_msg_ref),
        ("msg_at", &d.relayed_msg_at),
        ("proof:", &d.proof_kind),
        ("answer_kind:", &d.answer_kind),
    ] {
        if !value.is_empty() {
            provenance.push(format!("{label} {}", clean_line(value)));
        }
    }
    if d.recorded_after_fact {
        provenance.push("recorded_after_fact".to_string());
    }
    if !provenance.is_empty() {
        context.push(WrapText::new().mono(provenance.join(" · "), 10.5, MUTED));
    }
    if !context.is_empty() {
        let summary = if d.recommendation.is_empty() {
            format!("{} lines", context.len())
        } else {
            "with a recommendation".to_string()
        };
        card = card.fold(
            key("context"),
            "context",
            summary,
            context,
            is_open("context"),
        );
    }
    if !d.notes.is_empty() {
        let n = d.notes.len();
        card = card.fold(
            key("notes"),
            "notes",
            if n == 1 {
                "1 note".to_string()
            } else {
                format!("{n} notes")
            },
            d.notes
                .iter()
                .map(|note| {
                    WrapText::new()
                        .mono(
                            format!(
                                "{} · {} ",
                                clean_line(&note.author),
                                clean_line(&note.created_at)
                            ),
                            10.0,
                            MUTED,
                        )
                        .sans(clean_text(&note.body), 11.5, TEXT)
                })
                .collect(),
            is_open("notes"),
        );
    }
    card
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
    fn an_answered_decision_shows_its_answer_on_its_face_and_stage_answer_uses_double_dash() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();

        // 1. Render Decisions tab (answered + open): the kind is on the card; the needs and the
        //    provenance are in its context fold, closed until opened (t97), then all drawn.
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
            selected: Some("hub-d10"),
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(700.0, 0.0),
                egui::vec2(580.0, 820.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let rendered = |state: &mut FleetPanelState, verbs: &mut Vec<String>| {
            let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                let _ = show(ctx, state, &input, verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let closed = rendered(&mut state, &mut verbs);
        assert!(
            closed.contains("architecture"),
            "the kind is on the card:\n{closed}"
        );
        assert!(
            !closed.contains("proof: relayed"),
            "context closed:\n{closed}"
        );
        // The answer is on the card's face, every fold closed: the option, the words, when.
        assert!(
            closed.contains("answered: A — Always show provenance · 2026-12-04T20:00:00Z"),
            "the answer on the card:\n{closed}"
        );
        // An answered decision takes no answer: no bar under the list.
        assert!(!closed.contains("Stage answer"), "{closed}");
        state
            .open_folds
            .insert("decision:hub-d10:context".to_string());
        let rendered_text = rendered(&mut state, &mut verbs);
        for expected in [
            "needs: person",
            "proof: relayed",
            "answer_kind: verbatim",
            "relayed from hub",
            "msg msg-42",
            "recorded_after_fact",
        ] {
            assert!(
                rendered_text.contains(expected),
                "Decisions provenance must always render `{expected}`:\n{rendered_text}"
            );
        }

        // 2. Open decision: select `hub-d17`, fill option + verbatim text containing quotes,
        //    backslashes, leading `-`, and `--option` -> click "Stage answer" -> PendingConfirm
        //    emits `wall.decision.answer <id> --option <key> -- <verbatim>` untouched.
        let open_input = FleetPanelInput {
            selected: Some("hub-d17"),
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
            ConfirmItemKey::Decision("hub-d17".to_string())
        );
        assert!(confirm.body.contains(DECIDE_ANSWER_PERSON_NOTE));
        assert_eq!(
            confirm.verb,
            format!("wall.decision.answer hub-d17 --option A -- {tricky}")
        );
        // The preview shows the same quoted form the staged verb uses.
        state.pending_confirm = None;
        state.decision_option = "two words".to_string();
        let out3 = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        let stage = out3
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == "Stage answer" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                _ => None,
            })
            .expect("Stage answer button");
        click_point(
            &ctx,
            stage,
            1280.0,
            820.0,
            &mut state,
            &open_input,
            &mut verbs,
        );
        let confirm = state.pending_confirm.as_ref().expect("a confirm");
        assert!(
            confirm.verb.contains(r#"--option "two words" --"#),
            "{}",
            confirm.verb
        );
        assert!(
            confirm.body.contains(r#"--option="two words" -- hub-d17"#),
            "{}",
            confirm.body
        );
        // Selecting another decision clears the draft.
        let other = FleetPanelInput {
            selected: Some("hub-d10"),
            ..open_input
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &other, &mut verbs);
        });
        assert!(state.decision_answer_text.is_empty() && state.decision_option.is_empty());
    }

    /// t97 cut 5: the selected decision's card opens the task it is for; the answer bar under
    /// the list picks an option (and picks it off again).
    #[test]
    fn the_decision_card_opens_its_task_and_the_answer_bar_picks_an_option() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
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
            selected: Some("hub-d17"),
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(700.0, 0.0),
                egui::vec2(580.0, 820.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let texts = |state: &mut FleetPanelState, verbs: &mut Vec<String>| {
            let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                let _ = show(ctx, state, &input, verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some((
                        t.galley.text().to_string(),
                        egui::Rect::from_min_size(t.pos, t.galley.size()),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..4 {
            let _ = texts(&mut state, &mut verbs);
        }
        let shown = texts(&mut state, &mut verbs);
        let at = |shown: &[(String, egui::Rect)], t: &str| {
            shown
                .iter()
                .find(|(s, _)| s == t)
                .map(|(_, r)| r.center())
                .unwrap_or_else(|| panic!("no {t:?}: {shown:#?}"))
        };
        click_point(
            &ctx,
            at(&shown, "Open hub-t8"),
            1280.0,
            820.0,
            &mut state,
            &input,
            &mut verbs,
        );
        assert_eq!(verbs, ["wall.fleet.open tasks hub-t8"]);
        verbs.clear();
        let shown = texts(&mut state, &mut verbs);
        let option = shown
            .iter()
            .filter(|(_, r)| r.min.y > at(&shown, "Open hub-t8").y)
            .find(|(s, _)| s == "A")
            .map(|(_, r)| r.center())
            .unwrap_or_else(|| panic!("an option A in the answer bar: {shown:#?}"));
        click_point(&ctx, option, 1280.0, 820.0, &mut state, &input, &mut verbs);
        assert_eq!(state.decision_option, "A");
        click_point(&ctx, option, 1280.0, 820.0, &mut state, &input, &mut verbs);
        assert_eq!(state.decision_option, "", "picked off again");
        assert!(verbs.is_empty(), "{verbs:?}");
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
            selected: Some("hub-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &input1, &mut verbs);
        });

        // Focus the decision answer field explicitly by its stable ID.
        let answer_id = decision_answer_input_id("hub-d17");
        ctx.memory_mut(|m| m.request_focus(answer_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &input1, &mut verbs),
                "decision answer field must claim keyboard focus"
            );
        });

        // A feed refresh prepends two brand-new blocking decisions ahead of `hub-d17`.
        work.decisions.insert(
            0,
            FleetDecision {
                id: "hub-d01".to_string(),
                item_id: "hub-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Brand new urgent decision?".to_string(),
                status: "open".to_string(),
            },
        );
        work.decisions.insert(
            1,
            FleetDecision {
                id: "hub-d02".to_string(),
                item_id: "hub-t8".to_string(),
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
            selected: Some("hub-d17"),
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
            (FleetTab::Decisions, Some("hub-d17"), answer_id),
            (
                FleetTab::Tasks,
                Some("hub-t8"),
                block_reason_input_id("hub-t8"),
            ),
            (FleetTab::Tasks, Some("hub-t8"), filter_input_id()),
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
                item_key: ConfirmItemKey::Decision("hub-d17".to_string()),
                title: "Stage answer".to_string(),
                body: "confirm".to_string(),
                yes_label: "Stage".to_string(),
                verb: "wall.decision.answer hub-d17 -- yes".to_string(),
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
            selected: Some("hub-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp, &mut verbs);
        });
        assert!(state.pending_confirm.is_some());

        // Selection moves to another decision -> confirm drops.
        let inp_other = FleetPanelInput {
            selected: Some("hub-d10"),
            ..inp
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_other, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());

        // Restore confirm, then close the decision on the server -> confirm drops.
        state.pending_confirm = Some(PendingConfirm {
            tab: FleetTab::Decisions,
            item_key: ConfirmItemKey::Decision("hub-d17".to_string()),
            title: "Stage answer".to_string(),
            body: "confirm".to_string(),
            yes_label: "Stage".to_string(),
            verb: "wall.decision.answer hub-d17 -- yes".to_string(),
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
            selected: Some("hub-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_closed, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());
    }
}
