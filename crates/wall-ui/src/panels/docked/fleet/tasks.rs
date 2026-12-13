//! Fleet Tasks tab: the task list (rows wrap; only those in view are laid out) and the
//! selected task's detail card.

use wall_core::fleet::{
    FleetPanelData, FleetTab, FleetTask, FleetTaskDetail, OfferState, TaskOffers,
};

use crate::panels::theme::FIELD_BG;

use super::super::{AMBER, BORDER, BRIGHT, ERR_RED, LABEL, MUTED, NOTICE_BG, OK_GREEN, TEXT};
use super::logic::{
    clean_line, clean_text, folds_of, quote_verb_arg, ConfirmItemKey, PendingConfirm, LIST_ROW_H,
};
use super::state::{
    block_reason_input_id, resolution_input_id, task_state_color, Closing, FleetPanelInput,
    FleetPanelState, AMBER_BG, BLUE_ACCENT, GREEN_BG, RED_BG,
};
use super::widgets::draw_banner;
use crate::panels::card::Card;
use crate::panels::text::{content_key, row_key, show_wrapped_rows, WrapText};
use std::collections::BTreeSet;
use wall_core::router::quote_verb_token;

pub(super) fn show_tasks_tab(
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
    if !input.data.tasks_error.is_empty() {
        draw_banner(
            ui,
            inner_w,
            &clean_text(&input.data.tasks_error),
            ERR_RED,
            RED_BG,
        );
    }
    if !input.work.known && input.work.tasks.is_empty() {
        // While the store's read has failed, its error (above) says why there is no list.
        if input.data.tasks_error.is_empty() {
            ui.label(
                egui::RichText::new("Loading tasks…")
                    .font(egui::FontId::proportional(11.5))
                    .color(MUTED),
            );
        }
        return None;
    }

    state.ensure_tasks_cache(input);
    let total = state.cache.tasks.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching tasks.")
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return None;
    }

    // E2: Prefer explicit selection, then pin the previously selected task across refreshes so a
    // new higher-priority task arriving never jumps selection, clears drafts, or drops focus.
    let selected_idx = input
        .selected
        .and_then(|id| {
            state
                .cache
                .tasks
                .iter()
                .copied()
                .find(|&idx| input.work.tasks[idx].id == id)
        })
        .or_else(|| {
            state.last_selected_task.as_deref().and_then(|id| {
                state
                    .cache
                    .tasks
                    .iter()
                    .copied()
                    .find(|&idx| input.work.tasks[idx].id == id)
            })
        })
        .or_else(|| state.cache.tasks.first().copied());
    let selected_id = selected_idx.map(|idx| input.work.tasks[idx].id.as_str());
    // The selected card (explicitly, or the first when none is: E2 keeps a draft typed for it)
    // is outlined and shows the actions; the bar under the list is for it.
    let acting_id = selected_id;

    if state.last_selected_task.as_deref() != selected_id {
        state.last_selected_task = selected_id.map(str::to_string);
        state.block_reason.clear();
        state.closing = None;
        state.resolution.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let n = state.cache.tasks.len();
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
        cache.tasks_rows.sync(generation, n, row_w, |i| {
            let t = &input.work.tasks[cache.tasks[i]];
            let selected = acting_id == Some(t.id.as_str());
            task_row_key(
                t,
                input.data.task_details.get(t.id.as_str()),
                folds,
                selected,
            )
        });
    }
    // The cards take the room; the selected task's bar sits under them: its resolution while
    // a person closes it (Done…, Cancel…), else its block reason when it can be blocked.
    let selected_task = acting_id.and_then(|id| input.work.tasks.iter().find(|t| t.id == id));
    // A task closed (here or elsewhere) is no longer being closed: reopening it later starts
    // without the old bar or its text.
    if state.closing.is_some() && !selected_task.is_some_and(FleetTask::is_open) {
        state.end_closing();
    }
    let closing = state.closing;
    let blockable = selected_task.is_some_and(|t| t.is_open() && t.state != "blocked");
    let bar_h = if closing.is_some() || blockable {
        state.cache.block_bar_h.unwrap_or(34.0)
    } else {
        0.0
    };
    let list_h = (rem_h - bar_h - 4.0).max(LIST_ROW_H + 8.0);

    let mut clicked_id: Option<String> = None;
    let mut toggled: Option<(String, String)> = None;
    let mut acted: Option<(TaskAction, usize)> = None;
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_tasks_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    let folds = &state.open_folds;
    let card = |task: &FleetTask, selected: bool| {
        task_card(
            task,
            input.data.task_details.get(task.id.as_str()),
            folds,
            selected,
        )
    };
    show_wrapped_rows(
        ui,
        area,
        &mut cache.tasks_rows,
        LIST_ROW_H,
        6.0,
        |ui, pos| {
            let task = &input.work.tasks[cache.tasks[pos]];
            card(task, acting_id == Some(task.id.as_str())).height(ui, row_w)
        },
        |ui, pos| {
            let task = &input.work.tasks[cache.tasks[pos]];
            let selected = acting_id == Some(task.id.as_str());
            let resp = ui
                .push_id(("task_card", task.id.as_str()), |ui| {
                    card(task, selected).show(ui, row_w)
                })
                .inner;
            if resp.title_clicked {
                clicked_id = Some(task.id.clone());
            }
            if let Some(key) = resp.toggled {
                toggled = Some((task.id.clone(), key));
            }
            if let Some(i) = resp.clicked {
                acted = TASK_ACTIONS.get(i).map(|(action, _)| (*action, pos));
            }
            resp.response.rect.height()
        },
    );
    if let Some((id, key)) = toggled {
        if !state.open_folds.remove(&key) {
            state.open_folds.insert(key);
            // A task's description and notes come with its detail, read when it is opened.
            if !input.data.task_details.contains_key(id.as_str()) {
                state.pending_confirm = None;
                out.push(format!("wall.fleet.open tasks {}", quote_verb_token(&id)));
            }
        }
    }
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open tasks {}", quote_verb_token(&id)));
    }

    if let Some((action, pos)) = acted {
        let task = &input.work.tasks[state.cache.tasks[pos]];
        let offers = task_offers(task, input);
        if offer(&offers, action).ready {
            match action {
                // Closing takes a resolution: the bar under the list asks for it.
                TaskAction::Done => state.closing = Some(Closing::Done),
                TaskAction::Cancel => state.closing = Some(Closing::Cancel),
                other => {
                    if let Some(verb) = action_verb(other, &task.id) {
                        out.push(verb);
                    }
                }
            }
        }
    }

    if let (Some(task), Some(how)) = (selected_task, closing) {
        let bar_top = ui.cursor().top();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let rid = resolution_input_id(&task.id);
            rendered_input_ids.push(rid);
            let edit = egui::TextEdit::singleline(&mut state.resolution)
                .id(rid)
                .hint_text(format!(
                    "{} {}: what changed, and the rev or file…",
                    how.verb(),
                    clean_line(&task.id)
                ))
                .font(egui::FontId::proportional(11.0))
                .desired_width((inner_w - 170.0).max(80.0))
                .background_color(FIELD_BG);
            if ui.add(edit).has_focus() {
                focused = Some(rid);
            }
            let trimmed = state.resolution.trim().to_string();
            let written = !trimmed.is_empty();
            let (label, fg, bg) = match how {
                Closing::Done => ("Done", OK_GREEN, GREEN_BG),
                Closing::Cancel => ("Cancel task", ERR_RED, RED_BG),
            };
            let resp = ui.add_enabled(
                written,
                egui::Button::new(
                    egui::RichText::new(label)
                        .font(egui::FontId::proportional(11.0))
                        .color(if written { fg } else { MUTED }),
                )
                .fill(if written { bg } else { NOTICE_BG })
                .stroke(egui::Stroke::new(1.0, BORDER)),
            );
            if written && resp.clicked() {
                let verb = closing_verb(how, &task.id, &trimmed);
                match how {
                    Closing::Done => {
                        out.push(verb);
                        state.end_closing();
                    }
                    // Destructive: it asks first, quoting what the task store says it does.
                    Closing::Cancel => {
                        let offers = task_offers(task, input);
                        let what = if offers.cancel_confirm.is_empty() {
                            format!("Cancel task {}? This closes it.", task.id)
                        } else {
                            clean_text(&offers.cancel_confirm)
                        };
                        state.pending_confirm = Some(PendingConfirm {
                            tab: FleetTab::Tasks,
                            item_key: ConfirmItemKey::Task(task.id.clone()),
                            title: format!("Cancel {}", clean_line(&task.id)),
                            body: format!("{what}\n\nResolution: {}", clean_text(&trimmed)),
                            yes_label: "Cancel task".to_string(),
                            verb,
                            danger: true,
                            expires_at_ms: None,
                        });
                    }
                }
            }
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new("Back")
                            .font(egui::FontId::proportional(11.0))
                            .color(MUTED),
                    )
                    .fill(NOTICE_BG)
                    .stroke(egui::Stroke::new(1.0, BORDER)),
                )
                .clicked()
            {
                state.end_closing();
                state.pending_confirm = None;
            }
        });
        let drawn = ui.cursor().top() - bar_top;
        if state
            .cache
            .block_bar_h
            .is_none_or(|h| (h - drawn).abs() > 0.5)
        {
            ui.ctx().request_repaint();
        }
        state.cache.block_bar_h = Some(drawn);
    } else if let Some(task) = selected_task.filter(|_| blockable) {
        let bar_top = ui.cursor().top();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let bid = block_reason_input_id(&task.id);
            rendered_input_ids.push(bid);
            let edit = egui::TextEdit::singleline(&mut state.block_reason)
                .id(bid)
                .hint_text(format!("block {}: reason…", clean_line(&task.id)))
                .font(egui::FontId::proportional(11.0))
                .desired_width((inner_w - 110.0).max(80.0))
                .background_color(FIELD_BG);
            if ui.add(edit).has_focus() {
                focused = Some(bid);
            }
            let trimmed = state.block_reason.trim();
            let can_block = !trimmed.is_empty();
            let resp = ui.add_enabled(
                can_block,
                egui::Button::new(
                    egui::RichText::new("Block")
                        .font(egui::FontId::proportional(11.0))
                        .color(if can_block { AMBER } else { MUTED }),
                )
                .fill(if can_block { AMBER_BG } else { NOTICE_BG })
                .stroke(egui::Stroke::new(1.0, BORDER)),
            );
            if can_block && resp.clicked() {
                let q = quote_verb_arg(trimmed);
                let id = quote_verb_token(&task.id);
                out.push(format!("wall.task.update {id} --block {q}"));
                state.block_reason.clear();
            }
        });
        let drawn = ui.cursor().top() - bar_top;
        if state
            .cache
            .block_bar_h
            .is_none_or(|h| (h - drawn).abs() > 0.5)
        {
            // The list was sized for the old height: one more frame sizes it for this one.
            ui.ctx().request_repaint();
        }
        state.cache.block_bar_h = Some(drawn);
    }
    focused
}

/// What a task card's actions do, in the order they are drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskAction {
    Claim,
    Release,
    Unblock,
    Reopen,
    Done,
    Cancel,
}

const TASK_ACTIONS: [(TaskAction, &str); 6] = [
    (TaskAction::Claim, "Claim"),
    (TaskAction::Release, "Release"),
    (TaskAction::Unblock, "Unblock"),
    (TaskAction::Reopen, "Reopen"),
    (TaskAction::Done, "Done…"),
    (TaskAction::Cancel, "Cancel…"),
];

/// What can be done to `task` now: its detail's offers once loaded, else what the task's
/// state allows.
fn task_offers(task: &FleetTask, input: &FleetPanelInput<'_>) -> TaskOffers {
    input
        .data
        .task_details
        .get(task.id.as_str())
        .map(|d| d.offers.clone())
        .unwrap_or_else(|| FleetPanelData::fallback_task_offers(task))
}

fn offer(offers: &TaskOffers, action: TaskAction) -> &OfferState {
    match action {
        TaskAction::Claim => &offers.claim,
        TaskAction::Release => &offers.release,
        TaskAction::Unblock => &offers.unblock,
        TaskAction::Reopen => &offers.reopen,
        TaskAction::Done => &offers.done,
        TaskAction::Cancel => &offers.cancel,
    }
}

/// The verb an action runs at once; `None` for Done and Cancel, which take a resolution
/// first ([`closing_verb`]).
fn action_verb(action: TaskAction, id: &str) -> Option<String> {
    let id = quote_verb_token(id);
    match action {
        TaskAction::Claim => Some(format!("wall.task.claim {id}")),
        TaskAction::Release => Some(format!("wall.task.update {id} --release")),
        TaskAction::Unblock => Some(format!("wall.task.update {id} --unblock")),
        TaskAction::Reopen => Some(format!("wall.task.update {id} --state open")),
        TaskAction::Done | TaskAction::Cancel => None,
    }
}

/// The verb closing task `id` with `resolution` runs.
fn closing_verb(how: Closing, id: &str, resolution: &str) -> String {
    let id = quote_verb_token(id);
    let resolution = quote_verb_arg(resolution);
    match how {
        Closing::Done => format!("wall.task.done {id} --resolution {resolution}"),
        Closing::Cancel => {
            format!("wall.task.update {id} --state cancelled --resolution {resolution}")
        }
    }
}

/// A task card's row key: what its card draws (and so its height): the task's own fields,
/// its detail's body and notes once loaded, its open folds. Not `updated_at`, which it does
/// not draw.
fn task_row_key(
    task: &FleetTask,
    detail: Option<&FleetTaskDetail>,
    folds: &BTreeSet<String>,
    selected: bool,
) -> u64 {
    use std::hash::Hash as _;
    row_key(|h| {
        (&task.id, &task.title, &task.state, task.priority).hash(h);
        (&task.owner, &task.blocked_reason).hash(h);
        if let Some(d) = detail {
            (
                &d.body,
                &d.resolution,
                &d.outcome,
                &d.check_rev,
                &d.landed_rev,
            )
                .hash(h);
            for n in &d.notes {
                (&n.kind, &n.author, &n.created_at, &n.body).hash(h);
            }
        }
        folds_of(folds, &format!("task:{}:", task.id)).hash(h);
        if let Some(d) = detail {
            for r in &d.refs {
                (&r.source, &r.line, &r.revision, &r.subject).hash(h);
            }
            d.deps.hash(h);
            for a in &d.artifacts {
                (&a.kind, &a.ref_value, &a.host).hash(h);
            }
        }
        // A selected card shows its actions (on or off, the same buttons).
        selected.hash(h);
    })
}

/// A task's card: its state, priority, id and owner at the top, its title, why it is blocked,
/// then its description and notes, each closed until opened.
fn task_card(
    task: &FleetTask,
    detail: Option<&FleetTaskDetail>,
    open_folds: &BTreeSet<String>,
    selected: bool,
) -> Card {
    let mut header = WrapText::new()
        .pill(
            clean_line(&task.state),
            10.0,
            task_state_color(&task.state),
            FIELD_BG,
        )
        .mono(format!("p{} ", task.priority), 10.5, MUTED)
        .mono(clean_line(&task.id), 11.0, BRIGHT)
        .space(12.0);
    if !task.owner.is_empty() {
        header = header.pill(clean_line(&task.owner), 10.0, BLUE_ACCENT, FIELD_BG);
    }
    let mut card = Card::new(clean_line(&task.title))
        .title_color(TEXT)
        .header(header)
        .status(task_state_color(&task.state))
        .selectable(selected);
    if !task.blocked_reason.is_empty() {
        card = card.text(WrapText::new().sans(
            format!("blocked: {}", clean_line(&task.blocked_reason)),
            11.0,
            AMBER,
        ));
    }
    if let Some(d) = detail.filter(|d| !d.resolution.trim().is_empty()) {
        let head = if d.outcome.trim().is_empty() {
            "resolved".to_string()
        } else {
            format!("resolved · {}", clean_line(&d.outcome))
        };
        card = card.text(WrapText::new().sans(
            format!("{head}: {}", clean_line(&d.resolution)),
            11.0,
            MUTED,
        ));
    }
    if let Some(d) = detail {
        let revs: Vec<String> = [
            ("check passed at", &d.check_rev),
            ("landed at", &d.landed_rev),
        ]
        .into_iter()
        .filter(|(_, rev)| !rev.trim().is_empty())
        .map(|(what, rev)| format!("{what} {}", clean_line(rev)))
        .collect();
        if !revs.is_empty() {
            card = card.text(WrapText::new().mono(revs.join(" · "), 10.5, MUTED));
        }
    }
    if selected {
        // What can be done to it now; an action that is off says why on hover.
        let offers = detail
            .map(|d| d.offers.clone())
            .unwrap_or_else(|| FleetPanelData::fallback_task_offers(task));
        for (action, label) in TASK_ACTIONS {
            let o = offer(&offers, action);
            card = card.action_tip(label, o.ready, clean_text(&o.why_off));
        }
    }
    let key = |fold: &str| format!("task:{}:{fold}", task.id);
    let open = |fold: &str| open_folds.contains(&key(fold));
    let Some(detail) = detail else {
        return card.fold(
            key("description"),
            "description",
            "opens the task to read it",
            vec![WrapText::new().sans("loading…", 11.0, MUTED)],
            open("description"),
        );
    };
    let body = clean_text(&detail.body);
    let words = body.split_whitespace().count();
    card = card.fold(
        key("description"),
        "description",
        if words == 0 {
            "empty".to_string()
        } else {
            format!("{words} words")
        },
        vec![if words == 0 {
            WrapText::new().sans("no description", 11.0, MUTED)
        } else {
            WrapText::new().sans(body, 11.5, TEXT)
        }],
        open("description"),
    );
    if !detail.notes.is_empty() {
        let n = detail.notes.len();
        card = card.fold(
            key("notes"),
            "notes",
            if n == 1 {
                "1 note".to_string()
            } else {
                format!("{n} notes")
            },
            detail
                .notes
                .iter()
                .map(|note| {
                    WrapText::new()
                        .mono(
                            format!(
                                "{} · {} · {} ",
                                clean_line(&note.kind),
                                clean_line(&note.author),
                                clean_line(&note.created_at)
                            ),
                            10.0,
                            MUTED,
                        )
                        .sans(clean_text(&note.body), 11.5, TEXT)
                })
                .collect(),
            open("notes"),
        );
    }
    let lines = |items: Vec<String>| -> Vec<WrapText> {
        items
            .into_iter()
            .map(|t| WrapText::new().mono(t, 10.5, LABEL))
            .collect()
    };
    let refs: Vec<String> = detail
        .refs
        .iter()
        .map(|r| {
            [&r.source, &r.line, &r.revision, &r.subject]
                .into_iter()
                .filter(|s| !s.is_empty())
                .map(|s| clean_line(s))
                .collect::<Vec<_>>()
                .join(" · ")
        })
        .collect();
    let deps: Vec<String> = detail.deps.iter().map(|d| clean_line(d)).collect();
    let artifacts: Vec<String> = detail
        .artifacts
        .iter()
        .map(|a| {
            format!(
                "{} · {} ({})",
                clean_line(&a.kind),
                clean_line(&a.ref_value),
                clean_line(&a.host)
            )
        })
        .collect();
    for (fold, items) in [("refs", refs), ("deps", deps), ("artifacts", artifacts)] {
        if items.is_empty() {
            continue;
        }
        let n = items.len();
        card = card.fold(key(fold), fold, format!("{n}"), lines(items), open(fold));
    }
    card
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::{FleetTab, FleetTask};
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use super::super::test_fixtures::sample_work_and_data;
    use crate::test_support::run_headless;

    use super::super::test_support::{make_ctx, raw_viewport};
    use super::super::{block_reason_input_id, show, FleetPanelInput, FleetPanelState};

    /// t96/t97: a task card's title wraps whole inside the list, its card grows, and the
    /// next card starts below it (the owner, 2026-12-05: readable over compact).
    #[test]
    fn a_long_task_title_wraps_whole_and_pushes_the_next_row_down() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let long = "Make every fleet list row readable: wrap the title at word boundaries, \
                    grow the row, keep the pills, and never cut the text with an ellipsis";
        work.tasks[0].title = long.to_string();
        let mut next = work.tasks[0].clone();
        next.id = "hub-t40".to_string();
        next.title = "Short".to_string();
        next.priority = 2;
        work.tasks.push(next);
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let texts: Vec<(String, egui::Rect, usize, bool)> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect(),
                    t.galley.rows.len(),
                    t.galley.elided,
                )),
                _ => None,
            })
            .collect();
        // The card's title: its own text, whole, wrapped inside the dock.
        let (_, rect, lines, elided) = texts
            .iter()
            .find(|(text, ..)| text == long)
            .unwrap_or_else(|| panic!("no title {long:?}: {texts:#?}"));
        assert!(!elided && *lines > 1, "{lines} lines, elided {elided}");
        assert!(rect.max.x <= dock.max.x, "{rect:?} past the dock {dock:?}");
        // The next card (its header names hub-t40) starts below it.
        let (_, next, ..) = texts
            .iter()
            .find(|(text, ..)| text.contains("hub-t40"))
            .unwrap_or_else(|| panic!("no card for hub-t40: {texts:#?}"));
        assert!(next.min.y > rect.max.y, "{next:?} overlaps {rect:?}");
    }

    /// t97: a task card's description and notes are closed until opened; opening one with
    /// its detail at hand shows it in place, and opening one without asks for the detail.
    #[test]
    fn a_task_cards_folds_open_in_place_or_ask_for_the_detail() {
        let ctx = make_ctx();
        let (mut work, mut data) = sample_work_and_data();
        let mut other = work.tasks[0].clone();
        other.id = "hub-t40".to_string();
        other.title = "No detail yet".to_string();
        work.tasks.push(other);
        data.task_details.insert(
            "hub-t8".to_string(),
            wall_core::fleet::FleetTaskDetail {
                body: "BODY_TEXT that explains the task in a few words".to_string(),
                notes: vec![wall_core::fleet::FleetTaskNote {
                    kind: "note".to_string(),
                    author: "reviewer".to_string(),
                    body: "NOTE_TEXT".to_string(),
                    created_at: "2026-12-05".to_string(),
                }],
                ..Default::default()
            },
        );
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        let frame =
            |state: &mut FleetPanelState, verbs: &mut Vec<String>, events: Vec<egui::Event>| {
                let mut raw = raw_viewport(1280.0, 800.0);
                raw.events = events;
                let out = run_headless(&ctx, raw, |ctx| {
                    let _ = show(ctx, state, &input, verbs);
                });
                out.shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::epaint::Shape::Text(t) => {
                            Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
        // Let the list settle: its rows are measured over the first frames.
        for _ in 0..5 {
            let _ = frame(&mut state, &mut verbs, Vec::new());
        }
        let shown = frame(&mut state, &mut verbs, Vec::new());
        let has =
            |shown: &[(String, egui::Rect)], t: &str| shown.iter().any(|(s, _)| s.contains(t));
        // Closed by default: the summaries, not the texts.
        assert!(
            !has(&shown, "BODY_TEXT") && !has(&shown, "NOTE_TEXT"),
            "{shown:#?}"
        );
        assert!(has(&shown, "1 note"), "{shown:#?}");
        let fold = |shown: &[(String, egui::Rect)], summary: &str| {
            shown
                .iter()
                .find(|(s, _)| s.starts_with("▸ description") && s.contains(summary))
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("no fold reading {summary:?}: {shown:#?}"))
        };
        let click = |r: egui::Rect, pressed: bool| {
            vec![
                egui::Event::PointerMoved(r.center()),
                egui::Event::PointerButton {
                    pos: r.center(),
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        // hub-t8 (its detail at hand): its description opens in place.
        let t8 = fold(&shown, "9 words");
        let _ = frame(&mut state, &mut verbs, click(t8, true));
        let _ = frame(&mut state, &mut verbs, click(t8, false));
        let shown = frame(&mut state, &mut verbs, Vec::new());
        assert!(state.open_folds.contains("task:hub-t8:description"));
        assert!(
            has(&shown, "BODY_TEXT") && !has(&shown, "NOTE_TEXT"),
            "{shown:#?}"
        );
        assert!(verbs.is_empty(), "{verbs:?}");
        // hub-t40 (no detail): opening its description asks for it.
        let t40 = fold(&shown, "opens the task");
        let _ = frame(&mut state, &mut verbs, click(t40, true));
        let _ = frame(&mut state, &mut verbs, click(t40, false));
        assert_eq!(verbs, ["wall.fleet.open tasks hub-t40"]);
        // Until the detail comes, the open fold says it is loading.
        let shown = frame(&mut state, &mut verbs, Vec::new());
        assert!(has(&shown, "loading…"), "{shown:#?}");
    }

    /// t97 cuts 3-4 review: a task card's key follows its selection, refs and artifacts; a
    /// task id goes into an action's verb as one word.
    #[test]
    fn a_task_rows_key_follows_selection_refs_and_artifacts_and_verbs_quote_ids() {
        use wall_core::fleet::{FleetTaskArtifact, FleetTaskDetail, FleetTaskRef};
        let (work, _) = sample_work_and_data();
        let t = &work.tasks[0];
        let folds = std::collections::BTreeSet::new();
        let detail = FleetTaskDetail::default();
        let key = |d: &FleetTaskDetail, selected| super::task_row_key(t, Some(d), &folds, selected);
        assert_ne!(key(&detail, true), key(&detail, false), "selection");
        let with_ref = FleetTaskDetail {
            refs: vec![FleetTaskRef {
                subject: "a ref".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_ne!(key(&with_ref, false), key(&detail, false), "refs");
        let with_artifact = FleetTaskDetail {
            artifacts: vec![FleetTaskArtifact {
                kind: "branch".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_ne!(key(&with_artifact, false), key(&detail, false), "artifacts");
        assert_eq!(
            super::action_verb(super::TaskAction::Claim, "odd id\"x").as_deref(),
            Some(r#"wall.task.claim "odd id\"x""#)
        );
        assert_eq!(
            super::action_verb(super::TaskAction::Reopen, "hub-t8").as_deref(),
            Some("wall.task.update hub-t8 --state open")
        );
        // Closing takes a resolution first: no verb at once.
        assert_eq!(super::action_verb(super::TaskAction::Done, "hub-t8"), None);
        assert_eq!(
            super::closing_verb(super::Closing::Done, "hub-t8", "fixed in \"abc\""),
            r#"wall.task.done hub-t8 --resolution "fixed in \"abc\"""#
        );
        assert_eq!(
            super::closing_verb(super::Closing::Cancel, "hub-t8", "dup"),
            "wall.task.update hub-t8 --state cancelled --resolution dup"
        );
    }

    /// t97 cuts 3-4 review: selecting another task re-keys the cards (their actions come and
    /// go) in the frame it happens, and the block bar's drawn height is kept for the list.
    #[test]
    fn a_selection_change_rekeys_the_cards_and_the_block_bar_is_measured() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut other = work.tasks[0].clone();
        other.id = "hub-t40".to_string();
        work.tasks.push(other);
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("hub-t8"),
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..3 {
            let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
        }
        let bar = state
            .cache
            .block_bar_h
            .expect("the block bar was drawn and measured");
        assert!(bar > 10.0, "{bar}");
        let before = state.cache.tasks_rows.keys().to_vec();
        let switched = FleetPanelInput {
            selected: Some("hub-t40"),
            ..input
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &switched, &mut verbs);
        });
        let after = state.cache.tasks_rows.keys().to_vec();
        assert_eq!(before.len(), after.len());
        let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
        assert_eq!(changed, 2, "the old and the new selected cards re-keyed");
    }

    /// t97 cut 4: the selected task's card carries its actions: one that is on runs its
    /// verb, one that is off does nothing (and says why on hover), Cancel confirms first; the
    /// block bar under the list blocks it with the reason quoted. A card not selected has no
    /// actions.
    #[test]
    fn the_selected_task_card_acts_and_the_block_bar_blocks() {
        use wall_core::fleet::{FleetTaskDetail, OfferState, TaskOffers};
        let ctx = make_ctx();
        let (mut work, mut data) = sample_work_and_data();
        // A second open task, not selected: its card has no actions.
        let mut other = work.tasks[0].clone();
        other.id = "hub-t40".to_string();
        other.title = "Another open task".to_string();
        work.tasks.push(other);
        data.task_details.insert(
            "hub-t8".to_string(),
            FleetTaskDetail {
                offers: TaskOffers {
                    claim: OfferState::ready(),
                    release: OfferState::off("RELEASE_IS_OFF".to_string()),
                    done: OfferState::ready(),
                    cancel: OfferState::ready(),
                    cancel_confirm: "Really cancel t8?".to_string(),
                    ..TaskOffers::default()
                },
                deps: vec!["hub-t31".to_string()],
                ..Default::default()
            },
        );
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("hub-t8"),
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let frame =
            |state: &mut FleetPanelState, verbs: &mut Vec<String>, events: Vec<egui::Event>| {
                let mut raw = raw_viewport(1280.0, 800.0);
                raw.events = events;
                let out = run_headless(&ctx, raw, |ctx| {
                    let _ = show(ctx, state, &input, verbs);
                });
                out.shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::epaint::Shape::Text(t) => {
                            Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
        let click = |state: &mut FleetPanelState, verbs: &mut Vec<String>, r: egui::Rect| {
            for pressed in [true, false] {
                let events = vec![
                    egui::Event::PointerMoved(r.center()),
                    egui::Event::PointerButton {
                        pos: r.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                let _ = frame(state, verbs, events);
            }
        };
        let at = |shown: &[(String, egui::Rect)], t: &str| {
            shown
                .iter()
                .find(|(s, _)| s == t)
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("no {t:?}: {shown:#?}"))
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let _ = frame(&mut state, &mut verbs, Vec::new());
        }
        let shown = frame(&mut state, &mut verbs, Vec::new());
        for label in ["Claim", "Release", "Unblock", "Reopen", "Done…", "Cancel…"] {
            let n = shown.iter().filter(|(s, _)| s == label).count();
            assert_eq!(n, 1, "{label}: on the selected card only, once: {shown:#?}");
        }
        // Its refs, deps and artifacts are folds like its notes.
        assert!(
            shown.iter().any(|(s, _)| s.starts_with("▸ deps")),
            "{shown:#?}"
        );
        // On: runs its verb.
        click(&mut state, &mut verbs, at(&shown, "Claim"));
        assert_eq!(verbs, ["wall.task.claim hub-t8"]);
        verbs.clear();
        // Off: nothing.
        click(&mut state, &mut verbs, at(&shown, "Release"));
        assert!(verbs.is_empty(), "{verbs:?}");
        // Done… asks for a resolution in the bar, then Done sends it.
        click(&mut state, &mut verbs, at(&shown, "Done…"));
        assert!(
            verbs.is_empty(),
            "nothing closes before a resolution: {verbs:?}"
        );
        assert_eq!(state.closing, Some(super::super::state::Closing::Done));
        state.resolution = "landed in abc1234".to_string();
        let shown = frame(&mut state, &mut verbs, Vec::new());
        click(&mut state, &mut verbs, at(&shown, "Done"));
        assert_eq!(
            verbs,
            [r#"wall.task.done hub-t8 --resolution "landed in abc1234""#]
        );
        assert!(state.closing.is_none() && state.resolution.is_empty());
        verbs.clear();
        // Cancel… asks for a resolution too, then confirms in the detail's words.
        let shown = frame(&mut state, &mut verbs, Vec::new());
        click(&mut state, &mut verbs, at(&shown, "Cancel…"));
        state.resolution = "superseded".to_string();
        let shown = frame(&mut state, &mut verbs, Vec::new());
        click(&mut state, &mut verbs, at(&shown, "Cancel task"));
        assert!(verbs.is_empty(), "cancelling confirms first: {verbs:?}");
        let confirm = state.pending_confirm.as_ref().expect("cancel confirms");
        assert_eq!(
            confirm.verb,
            "wall.task.update hub-t8 --state cancelled --resolution superseded"
        );
        assert!(
            confirm.body.starts_with("Really cancel t8?"),
            "{}",
            confirm.body
        );
        assert!(confirm.body.contains("superseded"), "{}", confirm.body);
        // The confirm's own yes (drawn above the list, so the first label of that text) sends
        // it, and the bar is done.
        let shown = frame(&mut state, &mut verbs, Vec::new());
        click(&mut state, &mut verbs, at(&shown, "Cancel task"));
        assert_eq!(
            verbs,
            ["wall.task.update hub-t8 --state cancelled --resolution superseded"]
        );
        assert!(state.closing.is_none() && state.resolution.is_empty());
        verbs.clear();
        // The block bar: a reason, then Block.
        state.block_reason = "waiting on \"review\"".to_string();
        let shown = frame(&mut state, &mut verbs, Vec::new());
        click(&mut state, &mut verbs, at(&shown, "Block"));
        assert_eq!(
            verbs,
            [r#"wall.task.update hub-t8 --block "waiting on \"review\"""#]
        );
    }

    /// The resolution bar ends with what ends closing the task, and takes its text with it: a
    /// dismissed confirm keeps both, to try again; Back, Esc, another tab, closing the panel and
    /// the task closing elsewhere each end it, so reopening never brings back an old bar.
    #[test]
    fn the_resolution_bar_ends_with_the_close_and_takes_its_text() {
        use super::super::state::Closing;
        use wall_core::fleet::{FleetTaskDetail, OfferState, TaskOffers};
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.task_details.insert(
            "hub-t8".to_string(),
            FleetTaskDetail {
                offers: TaskOffers {
                    done: OfferState::ready(),
                    cancel: OfferState::ready(),
                    cancel_confirm: "Really cancel t8?".to_string(),
                    ..TaskOffers::default()
                },
                ..Default::default()
            },
        );
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let closed = FleetPanelPlacement {
            open: false,
            ..placement.clone()
        };
        let mut closed_work = work.clone();
        closed_work.tasks[0].state = "done".to_string();
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input_of = |placement, work| FleetPanelInput {
            placement,
            work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("hub-t8"),
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let open = input_of(&placement, &work);
        let frame_of = |state: &mut FleetPanelState,
                        verbs: &mut Vec<String>,
                        input: &FleetPanelInput<'_>,
                        events: Vec<egui::Event>| {
            let mut raw = raw_viewport(1280.0, 800.0);
            raw.events = events;
            let out = run_headless(&ctx, raw, |ctx| {
                let _ = show(ctx, state, input, verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => {
                        Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let frame = |state: &mut FleetPanelState, verbs: &mut Vec<String>| {
            frame_of(state, verbs, &open, Vec::new())
        };
        let click = |state: &mut FleetPanelState, verbs: &mut Vec<String>, r: egui::Rect| {
            for pressed in [true, false] {
                let events = vec![
                    egui::Event::PointerMoved(r.center()),
                    egui::Event::PointerButton {
                        pos: r.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                let _ = frame_of(state, verbs, &open, events);
            }
        };
        // Every label of `t`, top first.
        let all = |shown: &[(String, egui::Rect)], t: &str| {
            let mut rects: Vec<egui::Rect> = shown
                .iter()
                .filter(|(s, _)| s == t)
                .map(|(_, r)| *r)
                .collect();
            rects.sort_by(|a, b| a.top().total_cmp(&b.top()));
            assert!(!rects.is_empty(), "no {t:?}: {shown:#?}");
            rects
        };
        // Opens the bar the `how` way and writes `text` in it.
        let start =
            |state: &mut FleetPanelState, verbs: &mut Vec<String>, how: &str, text: &str| {
                let shown = frame(state, verbs);
                click(state, verbs, all(&shown, how)[0]);
                assert!(state.closing.is_some(), "{how} opens the bar");
                state.resolution = text.to_string();
                frame(state, verbs)
            };
        let ended = |state: &FleetPanelState, why: &str| {
            assert!(
                state.closing.is_none() && state.resolution.is_empty(),
                "{why}: closing {:?}, resolution {:?}",
                state.closing,
                state.resolution
            );
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let _ = frame(&mut state, &mut verbs);
        }

        // A dismissed confirm keeps the bar and its text; its yes ends both.
        let shown = start(&mut state, &mut verbs, "Cancel…", "superseded");
        click(&mut state, &mut verbs, all(&shown, "Cancel task")[0]);
        assert!(state.pending_confirm.is_some(), "cancelling confirms first");
        let shown = frame(&mut state, &mut verbs);
        click(&mut state, &mut verbs, all(&shown, "Cancel")[0]);
        assert!(state.pending_confirm.is_none(), "dismissed");
        assert_eq!(
            (state.closing, state.resolution.as_str()),
            (Some(Closing::Cancel), "superseded"),
            "a dismissed confirm keeps the bar and its text"
        );
        assert!(verbs.is_empty(), "{verbs:?}");
        let shown = frame(&mut state, &mut verbs);
        click(&mut state, &mut verbs, all(&shown, "Cancel task")[0]);
        let shown = frame(&mut state, &mut verbs);
        let both = all(&shown, "Cancel task");
        assert_eq!(both.len(), 2, "the confirm's yes and the bar's button");
        click(&mut state, &mut verbs, both[0]);
        assert_eq!(
            verbs,
            ["wall.task.update hub-t8 --state cancelled --resolution superseded"]
        );
        ended(&state, "a confirmed cancel");
        verbs.clear();

        // Back ends the bar, its text and an armed confirm.
        let shown = start(&mut state, &mut verbs, "Cancel…", "never mind");
        click(&mut state, &mut verbs, all(&shown, "Cancel task")[0]);
        assert!(state.pending_confirm.is_some());
        let shown = frame(&mut state, &mut verbs);
        click(&mut state, &mut verbs, all(&shown, "Back")[0]);
        ended(&state, "Back");
        assert!(state.pending_confirm.is_none(), "Back drops the confirm");
        let shown = frame(&mut state, &mut verbs);
        click(&mut state, &mut verbs, all(&shown, "Done…")[0]);
        assert_eq!(state.resolution, "", "the next bar starts empty");
        let _ = frame(&mut state, &mut verbs);

        // Esc with the resolution field UNFOCUSED does NOT close the bar or steal Esc from
        // the palette / settings / terminals.
        state.resolution = "typed then clicked elsewhere".to_string();
        let rid = super::super::state::resolution_input_id("hub-t8");
        ctx.memory_mut(|m| m.surrender_focus(rid));
        let _ = frame(&mut state, &mut verbs);
        let esc = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut esc_left_for_downstream = false;
        let mut raw = raw_viewport(1280.0, 800.0);
        raw.events = vec![esc.clone()];
        let _ = run_headless(&ctx, raw, |ctx| {
            let _ = show(ctx, &mut state, &open, &mut verbs);
            // Downstream widgets drawn after Fleet (palette, settings) must still see Esc.
            esc_left_for_downstream =
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        });
        assert!(
            state.closing.is_some(),
            "unfocused Esc must keep the resolution bar open"
        );
        assert_eq!(state.resolution, "typed then clicked elsewhere");
        assert!(
            esc_left_for_downstream,
            "unfocused Esc must remain available for palette/settings"
        );

        // Esc ends it, with the field focused, and holds no keys after.
        state.resolution = "typed then thought better".to_string();
        ctx.memory_mut(|m| m.request_focus(rid));
        let _ = frame(&mut state, &mut verbs);
        let _ = frame_of(&mut state, &mut verbs, &open, vec![esc.clone()]);
        ended(&state, "Esc");
        assert!(!state.keyboard_capture_hold && !state.wants_keyboard());

        // Verb-driven tab switch (`wall.fleet.open friction`, changing `placement.tab` without
        // clicking the tab button) ends the bar, holds no keys, and never resurrects on return
        // or lets Esc on another tab clear that tab's confirm.
        let _ = start(&mut state, &mut verbs, "Done…", "half written via verb");
        ctx.memory_mut(|m| m.request_focus(rid));
        let _ = frame(&mut state, &mut verbs);
        let friction_placement = FleetPanelPlacement {
            tab: FleetTab::Friction,
            ..placement.clone()
        };
        let _ = frame_of(
            &mut state,
            &mut verbs,
            &input_of(&friction_placement, &work),
            Vec::new(),
        );
        ended(&state, "a verb-driven tab switch");
        assert!(!state.keyboard_capture_hold && !state.wants_keyboard());
        let shown = frame(&mut state, &mut verbs);
        assert!(
            !shown.iter().any(|(s, _)| s == "Back"),
            "returning to Tasks after a verb-driven switch must not resurrect the bar"
        );

        // Another tab ends it.
        let _ = start(&mut state, &mut verbs, "Done…", "half written");
        let friction = state.tab_rects["friction"];
        click(&mut state, &mut verbs, friction);
        assert_eq!(verbs, ["wall.fleet.open friction"]);
        ended(&state, "a tab switch");
        verbs.clear();

        // Closing the panel ends it.
        let _ = start(&mut state, &mut verbs, "Done…", "half written");
        let _ = frame_of(
            &mut state,
            &mut verbs,
            &input_of(&closed, &work),
            Vec::new(),
        );
        ended(&state, "the panel closing");

        // The task closing elsewhere ends it; reopened, it has no bar.
        let _ = start(&mut state, &mut verbs, "Done…", "half written");
        let _ = frame_of(
            &mut state,
            &mut verbs,
            &input_of(&placement, &closed_work),
            Vec::new(),
        );
        ended(&state, "the task closing elsewhere");
        let shown = frame(&mut state, &mut verbs);
        assert!(
            !shown.iter().any(|(s, _)| s == "Back"),
            "the reopened task has no bar: {shown:#?}"
        );
        assert!(verbs.is_empty(), "{verbs:?}");
    }

    /// t97 review: in a scrolled list of cards, a height measured ahead of the view is the
    /// height the card is drawn at, and a data refresh that changes one task far away keeps
    /// the top card in place and every other card's height.
    #[test]
    fn a_scrolled_card_list_keeps_its_place_and_heights_through_a_refresh() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let base = work.tasks[0].clone();
        work.tasks = (0..120)
            .map(|i| {
                let mut t = base.clone();
                t.id = format!("hub-t{}", 1000 + i);
                t.title = if i % 3 == 0 {
                    format!("task {i}: a longer title that wraps across the card at this width, twice or more")
                } else {
                    format!("task {i}: short")
                };
                t
            })
            .collect();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let mut data2 = data.clone();
        let far = work.tasks[119].id.clone();
        data2.task_details.insert(
            far,
            wall_core::fleet::FleetTaskDetail {
                body: "a detail that arrives with the refresh".to_string(),
                ..Default::default()
            },
        );
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let input2 = FleetPanelInput {
            data: &data2,
            data_gen: 2,
            ..input
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        let frame = |state: &mut FleetPanelState,
                     verbs: &mut Vec<String>,
                     input: &FleetPanelInput<'_>,
                     events: Vec<egui::Event>| {
            let mut raw = raw_viewport(1280.0, 800.0);
            raw.events = events;
            let out = run_headless(&ctx, raw, |ctx| {
                let _ = show(ctx, state, input, verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) if t.galley.text().starts_with("task ") => {
                        Some((t.galley.text().to_owned(), t.visual_bounding_rect().top()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..4 {
            let _ = frame(&mut state, &mut verbs, &input, Vec::new());
        }
        // Scroll down the list with the wheel, then let it settle.
        let over = egui::pos2(1000.0, 150.0);
        let wheel = vec![
            egui::Event::PointerMoved(over),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -150.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ];
        let before: Vec<Option<f32>> = (0..120)
            .map(|i| state.cache.tasks_rows.measured_height(i))
            .collect();
        let _ = frame(&mut state, &mut verbs, &input, wheel);
        let mut shown = Vec::new();
        for _ in 0..30 {
            shown = frame(&mut state, &mut verbs, &input, Vec::new());
        }
        assert!(!shown.iter().any(|(t, _)| t == "task 0: a longer title that wraps across the card at this width, twice or more"), "it scrolled: {shown:?}");
        // Heights measured ahead are the heights drawn.
        for (i, b) in before.iter().enumerate() {
            if let (Some(b), Some(a)) = (b, state.cache.tasks_rows.measured_height(i)) {
                assert!((a - b).abs() <= 0.5, "row {i}: measured {b}, drawn {a}");
            }
        }
        // A refresh that changes one task far away: the top card stays, the rest keep theirs.
        let measured = state.cache.tasks_rows.measured();
        let (top, y) = shown[0].clone();
        let mut after = Vec::new();
        for _ in 0..4 {
            after = frame(&mut state, &mut verbs, &input2, Vec::new());
        }
        let y2 = after.iter().find(|(t, _)| *t == top).map(|(_, y)| *y);
        assert!(
            y2.is_some_and(|y2| (y2 - y).abs() <= 1.0),
            "{top:?} was at {y}, is at {y2:?}"
        );
        assert!(
            state.cache.tasks_rows.measured() + 1 >= measured,
            "{measured} rows measured before the refresh, {} after",
            state.cache.tasks_rows.measured()
        );
    }

    /// t96 review: a frame builds and lays out only the rows in view, however long the list,
    /// and measures a row once until the list or the width changes.
    #[test]
    fn a_long_list_builds_only_the_rows_in_view() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let base = work.tasks[0].clone();
        work.tasks = (0..400)
            .map(|i| {
                let mut t = base.clone();
                t.id = format!("hub-t{}", 1000 + i);
                t.title = format!("task {i}: wrap the fleet rows and keep them readable");
                t
            })
            .collect();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = egui::Rect::from_min_size(egui::pos2(880.0, 0.0), egui::vec2(400.0, 800.0));
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(dock),
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..3 {
            let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
        }
        let rows = &state.cache.tasks_rows;
        assert!(
            (1..40).contains(&rows.built_last_frame),
            "{} rows built in a steady frame",
            rows.built_last_frame
        );
        let measured = rows.measured();
        assert!(measured < 60, "{measured} of 400 rows measured");
    }

    /// P6 + E1: Filtered/sorted row indices are cached across stationary frames and invalidated on
    /// work-only updates through `Wall::set_fleet_work` even when `bus_gen()` and task count stay
    /// unchanged.
    #[test]
    fn list_cache_reuses_filtered_indices_and_invalidates_through_set_fleet_work() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut wall = wall_core::wall::Wall::in_memory(Default::default());
        wall.set_bus_snapshot(
            Some(wall_core::bus::AgentsSnapshot {
                work: work.clone(),
                ..wall_core::bus::AgentsSnapshot::default()
            }),
            String::new(),
        );
        let bus_gen_before = wall.bus_gen();
        let work_gen_before = wall.work_gen();

        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(760.0, 0.0),
            egui::vec2(520.0, 800.0),
        ));
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let input = FleetPanelInput {
                placement: &placement,
                work: wall.fleet_work().unwrap(),
                data: &data,
                work_gen: wall.work_gen(),
                data_gen: 3,
                now_ms: 0.0,
                selected: None,
                dock_rect: dock,
                platform: Platform::Mac,
            };
            let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
        }
        assert_eq!(
            state.cache_rebuilds, 1,
            "stationary frames must reuse cached filtered/sorted indices"
        );
        assert_eq!(state.cache.tasks, vec![0]);

        // E1: Mutate work keeping the exact same task count (flip t8->done, t31->active)
        // through `wall.set_fleet_work`: `bus_gen()` stays constant, `work_gen()` bumps, and the
        // Fleet list cache rebuilds to show `t31` (index 1).
        work.tasks[0].state = "done".to_string();
        work.tasks[1].state = "active".to_string();
        wall.set_fleet_work(work);
        assert_eq!(
            wall.bus_gen(),
            bus_gen_before,
            "set_fleet_work must not bump bus_gen"
        );
        assert!(
            wall.work_gen() > work_gen_before,
            "set_fleet_work must bump work_gen"
        );
        let input_next = FleetPanelInput {
            placement: &placement,
            work: wall.fleet_work().unwrap(),
            data: &data,
            work_gen: wall.work_gen(),
            data_gen: 3,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input_next, &mut verbs);
        });
        assert_eq!(state.cache_rebuilds, 2);
        assert_eq!(
            state.cache.tasks,
            vec![1],
            "cache must reflect the updated open task after set_fleet_work"
        );
    }

    /// E2: With implicit selection (`selected: None`), a higher-priority task arriving above the
    /// currently edited task must keep selection pinned, draft intact, and focus held; and if the
    /// focused field itself disappears mid-typing (task becomes blocked), `wants_keyboard` must
    /// stay `true` until explicit `blur()` or Escape so keys never leak to a terminal.
    #[test]
    fn implicit_selection_stays_pinned_mid_typing_and_vanishing_field_holds_keyboard_capture() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();

        // 1. Open Tasks with `selected: None`: implicitly picks `hub-t8`, focus its
        //    block_reason field, and type a draft.
        let inp1 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp1, &mut verbs);
        });
        assert_eq!(state.last_selected_task.as_deref(), Some("hub-t8"));
        let block_id = block_reason_input_id("hub-t8");
        state.block_reason = "waiting on upstream review".to_string();
        ctx.memory_mut(|m| m.request_focus(block_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(show(ctx, &mut state, &inp1, &mut verbs));
        });

        // 2. A higher-priority `blocked` p0 task arrives that sorts ABOVE `hub-t8`.
        //    Implicit selection MUST stay pinned to `hub-t8`, keeping focus and draft!
        work.tasks.insert(
            0,
            FleetTask {
                id: "hub-t0".to_string(),
                title: "Urgent p0 blocker".to_string(),
                state: "blocked".to_string(),
                priority: 0,
                owner: String::new(),
                source: "glyph3d-rs".to_string(),
                blocked_reason: "urgent".to_string(),
                updated_at: "2026-12-05T09:05:00Z".to_string(),
            },
        );
        let inp2 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &inp2, &mut verbs),
                "focus must survive a higher-priority task arriving above implicit selection"
            );
        });
        assert_eq!(state.last_selected_task.as_deref(), Some("hub-t8"));
        assert_eq!(state.block_reason, "waiting on upstream review");
        assert!(ctx.memory(|m| m.has_focus(block_id)));

        // 3. Now `hub-t8` itself turns `blocked` on the server -> its block_reason TextEdit
        //    disappears mid-typing. `show()` MUST still return `true` (keyboard capture hold) so
        //    subsequent keystrokes + Enter cannot leak into a terminal!
        work.tasks
            .iter_mut()
            .find(|t| t.id == "hub-t8")
            .unwrap()
            .state = "blocked".to_string();
        let inp3 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 3,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &inp3, &mut verbs),
                "vanishing focused field must hold keyboard capture instead of leaking to terminal"
            );
        });
        assert!(state.keyboard_capture_hold);

        // Next frame still holds until explicit Escape or blur().
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(show(ctx, &mut state, &inp3, &mut verbs));
        });

        // Escape releases the hold cleanly.
        let mut raw_esc = raw_viewport(1280.0, 820.0);
        raw_esc.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_headless(&ctx, raw_esc, |ctx| {
            assert!(
                !show(ctx, &mut state, &inp3, &mut verbs),
                "Escape must release the vanished-field keyboard capture hold"
            );
        });
        assert!(!state.keyboard_capture_hold);
    }
}
