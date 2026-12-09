//! Docked/floating Fleet panel (`Tasks`, `Decisions`, `Sessions`, `Friction`, `History`, `Data`,
//! `Usage`) driven by plain-data snapshots built in `wall_core::fleet` and projected by
//! `wall::agents` (never borrowing `agent_manager_core::Model` into egui).
//!
//! Stateless draw contract: `show(ctx, state, input, out) -> bool` reads `FleetPanelInput`, keeps
//! view-only filter/draft/confirm/cache state in `FleetPanelState`, and emits first-class `wall.*`
//! verbs (`wall.fleet.*`, `wall.task.*`, `wall.decision.answer`, `wall.friction.resolve`).

mod data;
mod decisions;
mod logic;
mod ops;
mod practice;
mod state;
mod tasks;
mod usage;
mod widgets;

pub use logic::{ConfirmItemKey, PendingConfirm, DECIDE_ANSWER_PERSON_NOTE};
pub(crate) use state::{
    block_reason_input_id, decision_answer_input_id, filter_input_id, fleet_panel_bg,
    friction_note_input_id, prune_days_input_id,
};
pub use state::{FleetPanelInput, FleetPanelState};

use wall_core::dock::{PanelKind, DOCK_WIDTHS};
use wall_core::fleet::{FleetTab, PRUNE_PREVIEW_TTL_MS};
use wall_core::store::PanelSide;

use crate::panels::theme::{BTN_ON_BG, FIELD_BG};
use crate::panels::{handle_head_drag, HeadDragSpec};

use super::super::resize::{self, ResizeSpec, ResizeState};
use super::{
    dock_buttons_rtl, panel_viewport_rect, resolve_panel_box, HeadDragState, ACTIVE_ROW_BG, AMBER,
    BORDER, BRIGHT, DESC_TEXT, ERR_RED, HEAD_BORDER, MUTED, OK_GREEN,
};
use crate::panels::text::WrapText;
use data::show_data_tab;
use decisions::show_decisions_tab;
use logic::{clean_line, clean_text, confirm_still_valid, tab_label, ALL_TABS};
use ops::{show_friction_tab, show_history_tab, show_sessions_tab};
use practice::show_practice_tab;
use state::{AMBER_BG, BLUE_ACCENT, GREEN_BG, RED_BG};
use tasks::show_tasks_tab;
use usage::show_usage_tab;
use widgets::{draw_banner, draw_confirm_box, small_button};

/// Draw the docked or floating Fleet panel for one frame, appending emitted `wall.*` verbs to `out`.
///
/// Returns `true` iff an inline text box inside the panel wants keyboard input this frame.
pub fn show(
    ctx: &egui::Context,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    out: &mut Vec<String>,
) -> bool {
    state.wants_keyboard = false;
    state.tab_rects.clear();

    let prev_focused_id = state.focused_input_id;
    let do_blur = std::mem::take(&mut state.blurred);
    if do_blur {
        state.keyboard_capture_hold = false;
        let prev_focus = state.focused_input_id.take();
        let last_task = state.last_selected_task.clone();
        let last_dec = state.last_selected_decision.clone();
        ctx.memory_mut(|m| {
            if let Some(id) = prev_focus {
                m.surrender_focus(id);
            }
            m.surrender_focus(filter_input_id());
            m.surrender_focus(friction_note_input_id());
            m.surrender_focus(prune_days_input_id());
            if let Some(tid) = last_task.as_deref() {
                m.surrender_focus(block_reason_input_id(tid));
            }
            if let Some(did) = last_dec.as_deref() {
                m.surrender_focus(decision_answer_input_id(did));
            }
        });
    }

    if !input.placement.open {
        state.last_rect = None;
        state.header_drag_rect = None;
        state.head_drag = HeadDragState::default();
        state.resize = ResizeState::default();
        state.pending_confirm = None;
        state.waiting_prune_dry_run = None;
        state.prune_preview_expired = false;
        state.focused_input_id = None;
        state.keyboard_capture_hold = false;
        return false;
    }

    let viewport = panel_viewport_rect(ctx);
    let side = input.placement.side;
    let limits = PanelKind::Fleet.limits();
    let default_w = match side {
        PanelSide::Float => resize::float_width(
            &state.resize,
            &input.placement.size,
            limits.float_default_width as f32,
            viewport,
        ),
        PanelSide::Left | PanelSide::Right => DOCK_WIDTHS.fleet as f32,
    };
    let (mut origin, width, mut max_height) = resolve_panel_box(
        viewport,
        side,
        input.dock_rect,
        input.placement.float,
        &state.head_drag,
        default_w,
    );
    let held_height = match side {
        PanelSide::Float => resize::float_height(&state.resize, &input.placement.size, viewport)
            .or(Some(
                (limits.float_default_height.unwrap_or(560.0) as f32).min(max_height),
            )),
        PanelSide::Left | PanelSide::Right => Some(max_height),
    };
    if side == PanelSide::Float {
        if let Some(at) = resize::float_origin(&state.resize) {
            origin = at;
        }
        if let Some(h) = held_height {
            max_height = h;
        }
        max_height = max_height.min(resize::room_below(origin.y, viewport));
    }
    let rim = if side == PanelSide::Float {
        resize::FLOAT_RIM_PX
    } else {
        0.0
    };
    let width = (width - 2.0 * rim).max(200.0);
    let outer_width = width + 2.0 * rim;
    let max_height = (max_height - 2.0 * rim).max(160.0);

    let rounding = match side {
        PanelSide::Float => ctx.global_style().visuals.window_corner_radius,
        PanelSide::Left | PanelSide::Right => egui::CornerRadius::ZERO,
    };
    let frame_stroke = match side {
        PanelSide::Float => egui::Stroke::new(1.0, BORDER),
        PanelSide::Left | PanelSide::Right => egui::Stroke::NONE,
    };

    let open_decisions = input.work.open_decisions().len();
    let active_tab = input.placement.tab;

    // Promote a newly completed `wall.fleet.prune <days> --dry-run --preview` into the inline
    // confirmation box (quoting the dry-run stdout before actual deletion), ignoring previews
    // that have already expired past `PRUNE_PREVIEW_TTL_MS`.
    if let Some(preview) = input.data.prune_preview.as_ref() {
        if active_tab == FleetTab::Data
            && !preview.is_expired(input.now_ms)
            && state.last_promoted_prune_preview.as_ref() != Some(preview)
        {
            state.last_promoted_prune_preview = Some(preview.clone());
            state.waiting_prune_dry_run = None;
            state.prune_preview_expired = false;
            state.pending_confirm = Some(PendingConfirm {
                tab: FleetTab::Data,
                item_key: ConfirmItemKey::Prune(preview.days),
                title: clean_text(&preview.title),
                body: clean_text(&preview.body),
                yes_label: "Prune".to_string(),
                verb: format!("wall.fleet.prune {}", preview.days),
                danger: true,
                expires_at_ms: Some(preview.created_at_ms + PRUNE_PREVIEW_TTL_MS),
            });
        }
    } else {
        state.last_promoted_prune_preview = None;
    }

    // Drop any stale confirmation whose item closed, whose tab/selection moved away, or whose
    // prune preview expired (dropping with a "preview expired, run again" notice and NO automatic
    // re-run so an unattended confirm never loops forever — `A3`).
    if let Some(confirm) = state.pending_confirm.as_ref() {
        if !confirm_still_valid(
            confirm,
            active_tab,
            input.selected,
            input.work,
            input.data,
            &state.practice,
            input.now_ms,
        ) {
            let expired_prune = matches!(
                (&confirm.item_key, confirm.expires_at_ms),
                (ConfirmItemKey::Prune(_), Some(exp))
                    if confirm.tab == active_tab && input.now_ms >= exp
            );
            state.pending_confirm = None;
            if expired_prune {
                state.prune_preview_expired = true;
            }
        }
    }

    if state.keyboard_capture_hold {
        let esc_released =
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let click_released = ctx.input(|i| i.pointer.any_pressed());
        if esc_released || click_released {
            state.keyboard_capture_hold = false;
        }
    }

    let mut focused_id: Option<egui::Id> = None;
    let mut rendered_input_ids: Vec<egui::Id> = Vec::with_capacity(4);

    let area_resp = egui::Area::new(egui::Id::new("wall_fleet_panel"))
        .fixed_pos(origin)
        .order(egui::Order::Foreground)
        .constrain(false)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ui.ctx().request_discard("wall_fleet initial sizing");
            }
            let panel_frame = egui::Frame::NONE
                .fill(fleet_panel_bg())
                .corner_radius(rounding)
                .stroke(frame_stroke);

            let frame_resp = panel_frame.show(ui, |ui| {
                ui.set_width(width);
                ui.set_min_height(max_height);
                ui.set_max_height(max_height);
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

                // ── Header ───────────────────────────────────────────────
                let head_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 6,
                        top: 6,
                        bottom: 6,
                    })
                    .show(ui, |ui| {
                        let header_w = (width - 16.0).max(60.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(header_w, 18.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                                dock_buttons_rtl(ui, "wall.fleet", side, "close fleet panel", out);

                                let mut title = "fleet".to_string();
                                if !input.work.tasks_host.is_empty() {
                                    title.push_str(" · ");
                                    title.push_str(&clean_line(&input.work.tasks_host));
                                }
                                if input.work.stale {
                                    title.push_str(" · stale");
                                }
                                let title_col = if input.work.stale { AMBER } else { BRIGHT };
                                // Structural: the panel's header is one fixed-height bar beside
                                // its buttons; the whole title hovers when it is cut.
                                let (galley, cut) = WrapText::new()
                                    .mono(title.clone(), 12.0, title_col)
                                    .layout_cut(ui.painter(), ui.available_width() - 8.0);
                                let avail = ui.available_width().max(galley.size().x + 8.0);
                                let (title_rect, title_resp) = ui.allocate_exact_size(
                                    egui::vec2(avail, 18.0),
                                    if side == PanelSide::Float {
                                        egui::Sense::drag()
                                    } else {
                                        egui::Sense::hover()
                                    },
                                );
                                let title_resp = if cut {
                                    title_resp.on_hover_text(title)
                                } else {
                                    title_resp
                                };
                                ui.painter().galley(
                                    egui::pos2(
                                        title_rect.left(),
                                        title_rect.center().y - galley.size().y * 0.5,
                                    ),
                                    galley,
                                    title_col,
                                );
                                state.header_drag_rect = Some(title_rect);
                                let _ = handle_head_drag(
                                    ui,
                                    &title_resp,
                                    &HeadDragSpec {
                                        is_float: side == PanelSide::Float,
                                        origin,
                                        panel_w: outer_width,
                                        viewport,
                                        verb: "wall.fleet",
                                    },
                                    &mut state.head_drag,
                                    out,
                                );
                            },
                        );
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [head_rect.left_bottom(), head_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── 7-tab strip ──────────────────────────────────────────
                let tab_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width((width - 20.0).max(80.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for &tab in ALL_TABS {
                                let is_active = tab == active_tab;
                                if !is_active && input.data.unavailable_tabs.contains(&tab) {
                                    continue;
                                }
                                let label = if tab == FleetTab::Decisions && open_decisions > 0 {
                                    format!("Decisions ({open_decisions})")
                                } else {
                                    tab_label(tab).to_string()
                                };
                                let (fg, bg, stroke_col) = if is_active {
                                    (BRIGHT, ACTIVE_ROW_BG, BLUE_ACCENT)
                                } else if tab == FleetTab::Decisions && open_decisions > 0 {
                                    if input.work.stale {
                                        (MUTED, BTN_ON_BG, BORDER)
                                    } else {
                                        (AMBER, AMBER_BG, AMBER)
                                    }
                                } else {
                                    (DESC_TEXT, BTN_ON_BG, BORDER)
                                };
                                let btn = egui::Button::new(
                                    egui::RichText::new(label)
                                        .font(egui::FontId::proportional(11.0))
                                        .color(fg),
                                )
                                .fill(bg)
                                .stroke(egui::Stroke::new(1.0, stroke_col))
                                .corner_radius(egui::CornerRadius::same(4));
                                let resp =
                                    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand);
                                state.tab_rects.insert(tab.as_str(), resp.rect);
                                if resp.clicked() {
                                    state.pending_confirm = None;
                                    state.keyboard_capture_hold = false;
                                    out.push(format!("wall.fleet.open {}", tab.as_str()));
                                }
                            }
                        });
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [tab_rect.left_bottom(), tab_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── Filter bar ───────────────────────────────────────────
                let filter_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width((width - 20.0).max(80.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                            let fid = filter_input_id();
                            rendered_input_ids.push(fid);
                            let edit = egui::TextEdit::singleline(&mut state.filter)
                                .id(fid)
                                .hint_text("filter…")
                                .font(egui::FontId::proportional(11.5))
                                .desired_width((width - 140.0).max(90.0))
                                .background_color(FIELD_BG);
                            if ui.add(edit).has_focus() {
                                focused_id = Some(fid);
                            }
                            if !state.filter.is_empty() && small_button(ui, "×", MUTED, BTN_ON_BG)
                            {
                                state.filter.clear();
                            }
                            match active_tab {
                                FleetTab::Tasks => {
                                    ui.checkbox(
                                        &mut state.show_closed_tasks,
                                        egui::RichText::new("closed")
                                            .font(egui::FontId::proportional(11.0))
                                            .color(DESC_TEXT),
                                    );
                                }
                                FleetTab::Decisions => {
                                    ui.checkbox(
                                        &mut state.show_answered_decisions,
                                        egui::RichText::new("answered")
                                            .font(egui::FontId::proportional(11.0))
                                            .color(DESC_TEXT),
                                    );
                                }
                                _ => {}
                            }
                        });
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [filter_rect.left_bottom(), filter_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── Global error / last action feedback / confirmation ───
                if !input.data.error.is_empty() {
                    draw_banner(ui, width, &clean_text(&input.data.error), ERR_RED, RED_BG);
                }
                if let Some(msg) = input
                    .data
                    .last_action_output
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let clean_msg = clean_text(msg);
                    let is_err = clean_msg.contains("failed:") || clean_msg.starts_with("ERR");
                    let (fg, bg) = if is_err {
                        (ERR_RED, RED_BG)
                    } else {
                        (OK_GREEN, GREEN_BG)
                    };
                    draw_banner(ui, width, &clean_msg, fg, bg);
                }
                if let Some(confirm) = state.pending_confirm.clone() {
                    draw_confirm_box(ui, width, &confirm, &mut state.pending_confirm, out);
                }
                if state.keyboard_capture_hold {
                    draw_banner(
                        ui,
                        width,
                        "focused input closed — press Esc or click to return keys to terminal",
                        AMBER,
                        AMBER_BG,
                    );
                }

                // ── Active tab body ──────────────────────────────────────
                let body_h = (max_height - (ui.cursor().top() - origin.y) - 6.0).max(80.0);
                let inner_w = (width - 20.0).max(120.0);
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        match active_tab {
                            FleetTab::Tasks => {
                                if let Some(id) = show_tasks_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::Decisions => {
                                if let Some(id) = show_decisions_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::Sessions => {
                                show_sessions_tab(ui, state, input, inner_w, body_h - 12.0, out);
                            }
                            FleetTab::Friction => {
                                if let Some(id) = show_friction_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::Practice
                                if input.data.unavailable_tabs.contains(&FleetTab::Practice) =>
                            {
                                ui.label(
                                    egui::RichText::new(
                                        "This bus doesn't serve the practice view (it needs a newer rmuxai).",
                                    )
                                    .font(egui::FontId::proportional(11.5))
                                    .color(MUTED),
                                );
                            }
                            FleetTab::Practice => {
                                if let Some(id) = show_practice_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::History => {
                                show_history_tab(ui, state, input, inner_w, body_h - 12.0);
                            }
                            FleetTab::Data => {
                                egui::ScrollArea::vertical()
                                    .id_salt("wall_fleet_data_scroll")
                                    .max_height((body_h - 12.0).max(60.0))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if let Some(id) = show_data_tab(
                                            ui,
                                            state,
                                            input,
                                            (inner_w - 8.0).max(100.0),
                                            &mut rendered_input_ids,
                                            out,
                                        ) {
                                            focused_id = Some(id);
                                        }
                                    });
                            }
                            FleetTab::Usage => {
                                egui::ScrollArea::vertical()
                                    .id_salt("wall_fleet_usage_scroll")
                                    .max_height((body_h - 12.0).max(60.0))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        show_usage_tab(
                                            ui,
                                            state,
                                            input,
                                            (inner_w - 8.0).max(100.0),
                                        );
                                    });
                            }
                        }
                    });
            });

            let r = frame_resp.response.rect;
            state.last_rect = Some(r);
            match side {
                PanelSide::Left => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.right(), r.top()),
                            egui::pos2(r.right(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Right => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.left(), r.top()),
                            egui::pos2(r.left(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Float => {}
            }
            resize::grips(
                ui,
                &mut state.resize,
                &ResizeSpec {
                    verb: "wall.fleet",
                    side,
                    rect: r,
                    limits,
                    viewport,
                    centered: false,
                },
                out,
            );
        });
    let _ = area_resp;

    if focused_id.is_some() {
        state.keyboard_capture_hold = false;
    } else if !do_blur && prev_focused_id.is_some_and(|pid| !rendered_input_ids.contains(&pid)) {
        // E2: The focused text field disappeared mid-typing (e.g. task turned blocked or was
        // filtered out). Keep capturing keyboard events until explicit blur, Esc, or click so
        // trailing keystrokes and Enter never leak into a focused terminal.
        state.keyboard_capture_hold = true;
    }

    state.focused_input_id = focused_id;
    state.wants_keyboard = focused_id.is_some() || state.keyboard_capture_hold;
    state.wants_keyboard
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use wall_core::fleet::{
        FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote, FleetDecisionOption,
        FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData, FleetSessionRow,
        FleetTask, FleetTaskArtifact, FleetTaskDetail, FleetTaskNote, FleetTaskRef,
        FleetUsageLevel, FleetUsageLine, FleetWork, OfferState, TaskOffers,
    };

    use super::logic::ALL_TABS;

    pub(crate) fn sample_work_and_data() -> (FleetWork, FleetPanelData) {
        let work = FleetWork {
            tasks_host: "hub".to_string(),
            tasks: vec![
                FleetTask {
                    id: "hub-t8".to_string(),
                    title: "Docked Fleet panel".to_string(),
                    state: "in_progress".to_string(),
                    priority: 1,
                    owner: "wall-ui-agy@host-a".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T09:00:00Z".to_string(),
                },
                FleetTask {
                    id: "hub-t31".to_string(),
                    title: "Shared fleet base".to_string(),
                    state: "done".to_string(),
                    priority: 2,
                    owner: "wall-ui-agy@host-a".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T08:00:00Z".to_string(),
                },
            ],
            decisions: vec![
                FleetDecision {
                    id: "hub-d17".to_string(),
                    item_id: "hub-t8".to_string(),
                    kind: "design".to_string(),
                    blocking: true,
                    question: "Topbar badge stale rule?".to_string(),
                    status: "open".to_string(),
                },
                FleetDecision {
                    id: "hub-d10".to_string(),
                    item_id: "hub-t31".to_string(),
                    kind: "architecture".to_string(),
                    blocking: false,
                    question: "Relay provenance rule?".to_string(),
                    status: "answered".to_string(),
                },
            ],
            known: true,
            stale: false,
        };

        let mut data = FleetPanelData {
            loaded_tabs: ALL_TABS.to_vec(),
            data_local_host: "host-a".to_string(),
            ..FleetPanelData::default()
        };
        data.task_details.insert(
            "hub-t8".to_string(),
            FleetTaskDetail {
                body: "Build the docked Fleet panel with 7 tabs.".to_string(),
                refs: vec![FleetTaskRef {
                    source: "glyph3d-rs".to_string(),
                    line: "wall-agy-fleet-panel".to_string(),
                    revision: "abc1234".to_string(),
                    subject: "Fleet panel".to_string(),
                    verified_on: "host-a".to_string(),
                    published: false,
                    is_head: true,
                }],
                deps: vec!["hub-t31".to_string()],
                notes: vec![FleetTaskNote {
                    kind: "note".to_string(),
                    author: "m2-lead".to_string(),
                    body: "looks good".to_string(),
                    created_at: "09:01".to_string(),
                }],
                artifacts: vec![FleetTaskArtifact {
                    id: 1,
                    kind: "png".to_string(),
                    host: "host-a".to_string(),
                    ref_value: "target/glyph-scratch/wall-fleet-panel-proof.png".to_string(),
                    cleaned_at: String::new(),
                }],
                offers: TaskOffers {
                    claim: OfferState::off("already owned"),
                    release: OfferState::ready(),
                    unblock: OfferState::off("not blocked"),
                    to_review: OfferState::ready(),
                    done: OfferState::ready(),
                    cancel: OfferState::ready(),
                    cancel_confirm: "Cancel hub-t8 permanently?".to_string(),
                },
                ..FleetTaskDetail::default()
            },
        );
        data.decision_details.insert(
            "hub-d17".to_string(),
            FleetDecisionDetail {
                needs: "person".to_string(),
                proof_kind: "cli_unverified_person".to_string(),
                answer_kind: "verbatim".to_string(),
                recommendation: "A".to_string(),
                options: vec![
                    FleetDecisionOption {
                        key: "A".to_string(),
                        label: "Last known count, dimmed when stale".to_string(),
                        detail: String::new(),
                    },
                    FleetDecisionOption {
                        key: "B".to_string(),
                        label: "Hide when stale".to_string(),
                        detail: String::new(),
                    },
                ],
                notes: vec![FleetDecisionNote {
                    author: "m2-lead".to_string(),
                    host: "host-a".to_string(),
                    body: "waiting on the owner".to_string(),
                    created_at: "08:40".to_string(),
                }],
                ..FleetDecisionDetail::default()
            },
        );
        data.decision_details.insert(
            "hub-d10".to_string(),
            FleetDecisionDetail {
                needs: "person".to_string(),
                proof_kind: "relayed".to_string(),
                answer_kind: "verbatim".to_string(),
                answer_verbatim: "Always show provenance".to_string(),
                chosen_option: "A".to_string(),
                answered_by: "owner".to_string(),
                answered_host: "hub".to_string(),
                answered_at: "2026-12-04T20:00:00Z".to_string(),
                relayed_from_host: "hub".to_string(),
                relayed_msg_ref: "msg-42".to_string(),
                relayed_msg_at: "2026-12-04T19:59:00Z".to_string(),
                recorded_after_fact: true,
                ..FleetDecisionDetail::default()
            },
        );
        data.sessions.push(FleetSessionRow {
            host: "host-a".to_string(),
            local: true,
            session_id: "sess-1".to_string(),
            harness: "agy".to_string(),
            state: "running".to_string(),
            agent: "wall-ui-agy".to_string(),
            project: "glyph3d-rs".to_string(),
            title: "Fleet panel".to_string(),
            tokens_display: "42k".to_string(),
            size_display: "1.2 MB".to_string(),
            age: "3m".to_string(),
            ..FleetSessionRow::default()
        });
        data.friction.push(FleetFrictionHost {
            host: "host-a".to_string(),
            local: true,
            reachable: true,
            error: String::new(),
            entries: vec![FleetFrictionRow {
                id: 14,
                kind: "bug".to_string(),
                status: "open".to_string(),
                summary: "Reap finished reads race".to_string(),
                votes: 3,
                links: vec!["14@hub".to_string()],
                ..FleetFrictionRow::default()
            }],
        });
        data.history.push(FleetHistoryRow {
            host: "host-a".to_string(),
            at: "2026-12-05T09:00:00Z".to_string(),
            age: "1m".to_string(),
            agent: "wall-ui-agy".to_string(),
            command_line: "agent task update hub-t31 --state review".to_string(),
            exit_code: 0,
            duration: "48ms".to_string(),
            error: String::new(),
        });
        data.data = vec![
            FleetDataLine::Host {
                name: "host-a".to_string(),
                note: "148 MB".to_string(),
                reachable: true,
                local: true,
            },
            FleetDataLine::Heading {
                title: "sessions".to_string(),
                summary: "12 files".to_string(),
            },
            FleetDataLine::Item {
                name: "agy".to_string(),
                value: "148 MB".to_string(),
                detail: "~/.gemini/antigravity-cli".to_string(),
                share: Some(0.62),
                top: true,
            },
        ];
        data.usage = vec![
            FleetUsageLine::Host {
                name: "host-a".to_string(),
                note: "fresh".to_string(),
                warn: false,
                reachable: true,
            },
            FleetUsageLine::Limit {
                label: "Claude 5h".to_string(),
                value: "78%".to_string(),
                share: 0.78,
                level: FleetUsageLevel::Warn,
                resets: "11:00".to_string(),
                resets_in: "in 2h".to_string(),
            },
        ];
        (work, data)
    }
}

#[cfg(test)]
mod test_support {
    use crate::test_support::run_headless;

    use super::{show, FleetPanelInput, FleetPanelState};

    pub(super) fn make_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());
        ctx
    }

    pub(super) fn raw_viewport(w: f32, h: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w, h),
            )),
            ..egui::RawInput::default()
        }
    }

    pub(super) fn click_point(
        ctx: &egui::Context,
        pos: egui::Pos2,
        w: f32,
        h: f32,
        state: &mut FleetPanelState,
        input: &FleetPanelInput<'_>,
        verbs: &mut Vec<String>,
    ) {
        for pressed in [true, false] {
            let mut raw = raw_viewport(w, h);
            raw.events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = run_headless(ctx, raw, |ctx| {
                let _ = show(ctx, state, input, verbs);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::FleetTab;
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use crate::test_support::run_headless;

    use super::logic::ALL_TABS;
    use super::test_fixtures::sample_work_and_data;
    use super::test_support::{click_point, make_ctx, raw_viewport};
    use super::{show, FleetPanelInput, FleetPanelState};

    #[test]
    fn all_seven_tabs_render_on_frame_zero_and_clicking_tab_emits_fleet_open() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();

        for &tab in ALL_TABS {
            let mut state = FleetPanelState::default();
            let placement = FleetPanelPlacement {
                open: true,
                side: PanelSide::Right,
                tab,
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
                    egui::pos2(760.0, 0.0),
                    egui::vec2(520.0, 800.0),
                )),
                platform: Platform::Mac,
            };
            let mut verbs = Vec::new();
            let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
            assert!(
                !out.shapes.is_empty(),
                "tab {tab:?} must render visible shapes on frame 0"
            );
            assert!(state.last_rect.is_some());
            assert_eq!(state.tab_rects.len(), ALL_TABS.len());
            assert!(verbs.is_empty());
        }

        // Clicking Decisions tab emits `wall.fleet.open decisions`.
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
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
                egui::pos2(760.0, 0.0),
                egui::vec2(520.0, 800.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let dec_pos = state.tab_rects["decisions"].center();
        click_point(&ctx, dec_pos, 1280.0, 800.0, &mut state, &input, &mut verbs);
        assert!(
            verbs.iter().any(|v| v == "wall.fleet.open decisions"),
            "expected tab click to emit wall.fleet.open decisions, got {verbs:?}"
        );
    }

    #[test]
    fn closed_fleet_panel_emits_zero_shapes_and_clears_state() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement::default();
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
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            assert!(!show(ctx, &mut state, &input, &mut verbs));
        });
        assert!(out.shapes.is_empty());
        assert!(state.last_rect.is_none());
        assert!(verbs.is_empty());
    }
}
