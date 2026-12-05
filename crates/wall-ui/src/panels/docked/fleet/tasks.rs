//! Fleet Tasks tab: the task list (rows wrap; only those in view are laid out) and the
//! selected task's detail card.

use wall_core::fleet::{FleetDecision, FleetPanelData, FleetTab, FleetTask, FleetTaskDetail};

use crate::panels::theme::{BTN_ON_BG, FIELD_BG};

use super::super::{
    ACTIVE_ROW_BG, AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, HEAD_BORDER, LABEL, MUTED, NOTICE_BG,
    OK_GREEN, TEXT,
};
use super::logic::{
    clean_line, clean_text, quote_verb_arg, ConfirmItemKey, PendingConfirm, LIST_ROW_H,
};
use super::state::{
    block_reason_input_id, task_state_color, FleetPanelInput, FleetPanelState, AMBER_BG,
    BLUE_ACCENT, GREEN_BG, RED_BG,
};
use super::widgets::{draw_banner, draw_list_row, draw_pill, offer_button, row_height, row_text_w};
use crate::panels::text::{show_wrapped_rows, WrapText};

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
        ui.label(
            egui::RichText::new("Loading tasks…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    state.ensure_tasks_cache(input);
    let total = state.cache.tasks.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching tasks.")
                .font(egui::FontId::monospace(11.5))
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

    if state.last_selected_task.as_deref() != selected_id {
        state.last_selected_task = selected_id.map(str::to_string);
        state.block_reason.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let text_w = row_text_w(row_w, false);
    let n = state.cache.tasks.len();
    state.cache.tasks_rows.fit(n, row_w);
    let list_natural = (state.cache.tasks_rows.total(LIST_ROW_H, 4.0) + 4.0).min(rem_h * 0.44);
    let list_h = list_natural.max(LIST_ROW_H + 8.0);

    let mut clicked_id: Option<String> = None;
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_tasks_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.tasks_rows,
        cache.tasks.len(),
        row_w,
        LIST_ROW_H,
        4.0,
        |ui, pos| {
            row_height(
                ui,
                &task_row_text(&input.work.tasks[cache.tasks[pos]]),
                text_w,
            )
        },
        |ui, pos| {
            let task = &input.work.tasks[cache.tasks[pos]];
            let text = task_row_text(task);
            let height = row_height(ui, &text, text_w);
            let is_selected = selected_id == Some(task.id.as_str());
            let (row_bg, stroke_col) = if is_selected {
                (ACTIVE_ROW_BG, BLUE_ACCENT)
            } else {
                (NOTICE_BG, HEAD_BORDER)
            };
            ui.push_id(("task_row", task.id.as_str()), |ui| {
                let row = draw_list_row(
                    ui,
                    row_w,
                    height,
                    &text,
                    false,
                    egui::Sense::click(),
                    row_bg,
                    stroke_col,
                );
                if row
                    .response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    clicked_id = Some(task.id.clone());
                }
            });
            height
        },
    );
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open tasks {id}"));
    }

    if let Some(idx) = selected_idx {
        let task = &input.work.tasks[idx];
        let detail_h = (rem_h - list_h - 8.0).max(120.0);
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt(("wall_fleet_task_detail", task.id.as_str()))
            .max_height(detail_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                focused = show_task_detail_card(
                    ui,
                    state,
                    task,
                    input.data.task_details.get(task.id.as_str()),
                    &input.work.decisions,
                    (inner_w - 8.0).max(100.0),
                    rendered_input_ids,
                    out,
                );
            });
    }
    focused
}

#[expect(
    clippy::too_many_arguments,
    reason = "task detail card borrows plain data slices and output buffers"
)]
fn show_task_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    task: &FleetTask,
    detail: Option<&FleetTaskDetail>,
    decisions: &[FleetDecision],
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let offers = detail
        .map(|d| d.offers.clone())
        .unwrap_or_else(|| FleetPanelData::fallback_task_offers(task, decisions));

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
                    clean_line(&task.id),
                    clean_text(&task.title)
                ))
                .font(egui::FontId::monospace(12.0))
                .strong()
                .color(BRIGHT),
            );
            ui.horizontal_wrapped(|ui| {
                draw_pill(ui, &task.state, task_state_color(&task.state), FIELD_BG);
                draw_pill(ui, &format!("p{}", task.priority), MUTED, FIELD_BG);
                if !task.owner.is_empty() {
                    draw_pill(ui, &format!("owner: {}", task.owner), BLUE_ACCENT, FIELD_BG);
                }
                if !task.source.is_empty() {
                    draw_pill(ui, &format!("src: {}", task.source), DESC_TEXT, FIELD_BG);
                }
                if !task.updated_at.is_empty() {
                    draw_pill(ui, &task.updated_at, MUTED, FIELD_BG);
                }
            });
            if !task.blocked_reason.is_empty() {
                ui.label(
                    egui::RichText::new(format!("blocked: {}", clean_text(&task.blocked_reason)))
                        .font(egui::FontId::monospace(11.0))
                        .color(ERR_RED),
                );
            }

            // Action row
            ui.horizontal_wrapped(|ui| {
                if offer_button(ui, "Claim", &offers.claim, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.claim {}", task.id));
                }
                if offer_button(ui, "Release", &offers.release, TEXT, BTN_ON_BG) {
                    out.push(format!("wall.task.update {} --release", task.id));
                }
                if offer_button(ui, "Unblock", &offers.unblock, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.update {} --unblock", task.id));
                }
                if offer_button(ui, "Review", &offers.to_review, BLUE_ACCENT, BTN_ON_BG) {
                    out.push(format!("wall.task.update {} --state review", task.id));
                }
                if offer_button(ui, "Done", &offers.done, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.done {}", task.id));
                }
                if offer_button(ui, "Cancel task", &offers.cancel, ERR_RED, RED_BG) {
                    let body = if !offers.cancel_confirm.is_empty() {
                        clean_text(&offers.cancel_confirm)
                    } else {
                        format!("Cancel task {}? This closes it.", task.id)
                    };
                    state.pending_confirm = Some(PendingConfirm {
                        tab: FleetTab::Tasks,
                        item_key: ConfirmItemKey::Task(task.id.clone()),
                        title: format!("Cancel {}", clean_line(&task.id)),
                        body,
                        yes_label: "Cancel task".to_string(),
                        verb: format!("wall.task.update {} --state cancelled", task.id),
                        danger: true,
                        expires_at_ms: None,
                    });
                }
            });

            if task.is_open() && task.state != "blocked" {
                ui.horizontal(|ui| {
                    let bid = block_reason_input_id(&task.id);
                    rendered_input_ids.push(bid);
                    let edit = egui::TextEdit::singleline(&mut state.block_reason)
                        .id(bid)
                        .hint_text("block reason…")
                        .font(egui::FontId::monospace(11.0))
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
                                .font(egui::FontId::monospace(11.0))
                                .color(if can_block { AMBER } else { MUTED }),
                        )
                        .fill(if can_block { AMBER_BG } else { NOTICE_BG })
                        .stroke(egui::Stroke::new(1.0, BORDER)),
                    );
                    if can_block && resp.clicked() {
                        let q = quote_verb_arg(trimmed);
                        out.push(format!("wall.task.update {} --block {q}", task.id));
                        state.block_reason.clear();
                    }
                });
            }

            if let Some(d) = detail {
                if !d.body.is_empty() {
                    ui.label(
                        egui::RichText::new(clean_text(&d.body))
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                }
                if !d.refs.is_empty() {
                    ui.label(
                        egui::RichText::new("refs")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for r in &d.refs {
                        let summary = [
                            r.source.as_str(),
                            r.line.as_str(),
                            r.revision.as_str(),
                            r.subject.as_str(),
                        ]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                        ui.label(
                            egui::RichText::new(format!("  {}", clean_text(&summary)))
                                .font(egui::FontId::monospace(10.5))
                                .color(LABEL),
                        );
                    }
                }
                if !d.deps.is_empty() {
                    ui.label(
                        egui::RichText::new(format!("deps: {}", clean_text(&d.deps.join(", "))))
                            .font(egui::FontId::monospace(10.5))
                            .color(DESC_TEXT),
                    );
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
                                clean_line(&n.created_at),
                                clean_line(&n.author),
                                clean_text(&n.body)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(TEXT),
                        );
                    }
                }
                if !d.artifacts.is_empty() {
                    ui.label(
                        egui::RichText::new("artifacts")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for a in &d.artifacts {
                        ui.label(
                            egui::RichText::new(format!(
                                "  {} · {} ({})",
                                clean_line(&a.kind),
                                clean_line(&a.ref_value),
                                clean_line(&a.host)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(LABEL),
                        );
                    }
                }
            }
        });
    focused
}

/// A task's list row: its state, priority, id, a blocking decision, its owner and its title,
/// flowing and wrapping as one paragraph.
fn task_row_text(task: &FleetTask) -> WrapText {
    let mut t = WrapText::new()
        .pill(
            clean_line(&task.state),
            10.0,
            task_state_color(&task.state),
            FIELD_BG,
        )
        .mono(format!("p{} ", task.priority), 10.5, MUTED)
        .mono(clean_line(&task.id), 11.0, BRIGHT)
        .space(12.0);
    if task.blocked_by_decision {
        t = t.pill("dec", 10.0, AMBER, AMBER_BG);
    }
    if !task.owner.is_empty() {
        t = t.pill(clean_line(&task.owner), 10.0, BLUE_ACCENT, FIELD_BG);
    }
    t.sans(clean_line(&task.title), 12.0, TEXT)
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

    /// t96: a task row's title wraps whole inside the list, its row grows, and the next
    /// row starts below it (Ivan, 2026-12-05: readable over compact).
    #[test]
    fn a_long_task_title_wraps_whole_and_pushes_the_next_row_down() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let long = "Make every fleet list row readable: wrap the title at word boundaries, \
                    grow the row, keep the pills, and never cut the text with an ellipsis";
        work.tasks[0].title = long.to_string();
        let mut next = work.tasks[0].clone();
        next.id = "monolith1-t40".to_string();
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
        let rows: Vec<(String, egui::Rect, usize, bool)> = out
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
            .filter(|(text, ..)| text.contains(" p") && text.contains("monolith1-t"))
            .collect();
        let row = |id: &str| {
            rows.iter()
                .find(|(text, ..)| text.contains(id))
                .unwrap_or_else(|| panic!("no list row for {id}: {rows:#?}"))
        };
        let (text, rect, lines, elided) = row("monolith1-t8");
        assert!(text.contains(long), "{text:?}");
        assert!(!elided && *lines > 1, "{lines} lines, elided {elided}");
        assert!(rect.max.x <= dock.max.x, "{rect:?} past the dock {dock:?}");
        let (_, next, ..) = row("monolith1-t40");
        assert!(next.min.y > rect.max.y, "{next:?} overlaps {rect:?}");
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
                t.id = format!("monolith1-t{}", 1000 + i);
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

        // E1: Mutate work keeping the exact same task count (flip t8->done, t31->in_progress)
        // through `wall.set_fleet_work`: `bus_gen()` stays constant, `work_gen()` bumps, and the
        // Fleet list cache rebuilds to show `t31` (index 1).
        work.tasks[0].state = "done".to_string();
        work.tasks[1].state = "in_progress".to_string();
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

        // 1. Open Tasks with `selected: None`: implicitly picks `monolith1-t8`, focus its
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
        assert_eq!(state.last_selected_task.as_deref(), Some("monolith1-t8"));
        let block_id = block_reason_input_id("monolith1-t8");
        state.block_reason = "waiting on upstream review".to_string();
        ctx.memory_mut(|m| m.request_focus(block_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(show(ctx, &mut state, &inp1, &mut verbs));
        });

        // 2. A higher-priority `blocked` p0 task arrives that sorts ABOVE `monolith1-t8`.
        //    Implicit selection MUST stay pinned to `monolith1-t8`, keeping focus and draft!
        work.tasks.insert(
            0,
            FleetTask {
                id: "monolith1-t0".to_string(),
                title: "Urgent p0 blocker".to_string(),
                state: "blocked".to_string(),
                priority: 0,
                owner: String::new(),
                source: "glyph3d-rs".to_string(),
                blocked_reason: "urgent".to_string(),
                blocked_by_decision: false,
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
        assert_eq!(state.last_selected_task.as_deref(), Some("monolith1-t8"));
        assert_eq!(state.block_reason, "waiting on upstream review");
        assert!(ctx.memory(|m| m.has_focus(block_id)));

        // 3. Now `monolith1-t8` itself turns `blocked` on the server -> its block_reason TextEdit
        //    disappears mid-typing. `show()` MUST still return `true` (keyboard capture hold) so
        //    subsequent keystrokes + Enter cannot leak into a terminal!
        work.tasks
            .iter_mut()
            .find(|t| t.id == "monolith1-t8")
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
