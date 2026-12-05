//! Fleet operational list tabs: Sessions, Friction, and Command History.

use wall_core::fleet::FleetTab;

use crate::panels::theme::FIELD_BG;

use super::super::{
    AMBER, BORDER, BRIGHT, DESC_TEXT, ERR_RED, HEAD_BORDER, MUTED, NOTICE_BG, OK_GREEN, TEXT,
};
use super::logic::{
    clean_single_line, clean_text, mono_char_budget, quote_verb_arg, ConfirmItemKey,
    FrictionDisplayItem, PendingConfirm, LIST_ROW_H,
};
use super::state::{
    friction_note_input_id, FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, GREEN_BG,
    RED_BG,
};
use super::widgets::{draw_pill, small_button};

pub(super) fn show_sessions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    out: &mut Vec<String>,
) {
    if !input.data.is_tab_loaded(FleetTab::Sessions) && input.data.sessions.is_empty() {
        ui.label(
            egui::RichText::new("Loading sessions…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_sessions_cache(input);
    let total = state.cache.sessions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching sessions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    let footer_h = if input.data.sessions_omitted > 0 {
        22.0
    } else {
        0.0
    };
    let list_h = (avail_h - footer_h).max(60.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let mut new_confirm: Option<PendingConfirm> = None;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_sessions_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.sessions[pos];
                    let s = &input.data.sessions[idx];
                    let key = s.key();
                    ui.push_id(("session_row", s.host.as_str(), s.session_id.as_str()), |ui| {
                        let (row_rect, _) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::hover(),
                        );
                        if !ui.is_rect_visible(row_rect) {
                            return;
                        }
                        ui.painter().rect(
                            row_rect,
                            egui::CornerRadius::same(4),
                            NOTICE_BG,
                            egui::Stroke::new(1.0, HEAD_BORDER),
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

                        draw_pill(&mut child, &s.harness, BLUE_ACCENT, FIELD_BG);
                        let state_col = if matches!(s.state.as_str(), "running" | "live") {
                            OK_GREEN
                        } else {
                            MUTED
                        };
                        draw_pill(
                            &mut child,
                            if s.state.is_empty() { "—" } else { &s.state },
                            state_col,
                            FIELD_BG,
                        );
                        if !s.host.is_empty() {
                            draw_pill(&mut child, &s.host, DESC_TEXT, FIELD_BG);
                        }
                        if s.local && !s.session_id.is_empty() {
                            if s.untracked {
                                if small_button(&mut child, "Track", OK_GREEN, GREEN_BG) {
                                    out.push(format!("wall.fleet.track {}", quote_verb_arg(&key)));
                                }
                            } else if small_button(&mut child, "Untrack", AMBER, AMBER_BG) {
                                let running = s.state == "running";
                                let verb = if running {
                                    format!("wall.fleet.untrack --force {}", quote_verb_arg(&key))
                                } else {
                                    format!("wall.fleet.untrack {}", quote_verb_arg(&key))
                                };
                                let body = if running {
                                    "This session is RUNNING now; untracking requires --force. Transcript files on disk are kept."
                                        .to_string()
                                } else {
                                    "Remove this session from tracked agent records (the transcript file on disk is kept)."
                                        .to_string()
                                };
                                new_confirm = Some(PendingConfirm {
                                    tab: FleetTab::Sessions,
                                    item_key: ConfirmItemKey::Session(key.clone()),
                                    title: format!("Untrack session {}", clean_single_line(&key, 48)),
                                    body,
                                    yes_label: "Untrack".to_string(),
                                    verb,
                                    danger: running,
                                    expires_at_ms: None,
                                });
                            }
                        }
                        if !s.agent.is_empty() {
                            child.label(
                                egui::RichText::new(clean_single_line(&s.agent, 28))
                                    .font(egui::FontId::monospace(11.0))
                                    .strong()
                                    .color(BRIGHT),
                            );
                        }
                        if !s.tokens_display.is_empty() {
                            draw_pill(&mut child, &s.tokens_display, MUTED, FIELD_BG);
                        }
                        if !s.age.is_empty() {
                            draw_pill(&mut child, &s.age, MUTED, FIELD_BG);
                        }
                        if s.stale {
                            draw_pill(&mut child, "stale", AMBER, AMBER_BG);
                        }
                        if s.untracked {
                            draw_pill(&mut child, "untracked", AMBER, AMBER_BG);
                        }
                        let summary = if !s.title.is_empty() {
                            &s.title
                        } else if !s.project.is_empty() {
                            &s.project
                        } else {
                            &s.session_id
                        };
                        let budget = mono_char_budget(child.available_width(), 11.0);
                        child.label(
                            egui::RichText::new(clean_single_line(summary, budget))
                                .font(egui::FontId::monospace(11.0))
                                .color(TEXT),
                        );
                    });
                }
            });
    });
    if let Some(c) = new_confirm {
        state.pending_confirm = Some(c);
    }
    if input.data.sessions_omitted > 0 {
        ui.label(
            egui::RichText::new(format!(
                "… {} more sessions omitted",
                input.data.sessions_omitted
            ))
            .font(egui::FontId::monospace(10.5))
            .color(MUTED),
        );
    }
}

pub(super) fn show_friction_tab(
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
    if !input.data.is_tab_loaded(FleetTab::Friction) && input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("Loading friction…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    // Inline resolve note box for local open friction rows.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("resolve note:")
                .font(egui::FontId::monospace(10.5))
                .color(DESC_TEXT),
        );
        let fid = friction_note_input_id();
        rendered_input_ids.push(fid);
        let edit = egui::TextEdit::singleline(&mut state.friction_note)
            .id(fid)
            .hint_text("how it was fixed…")
            .font(egui::FontId::monospace(11.0))
            .desired_width((inner_w - 110.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(fid);
        }
    });

    if input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("No friction records.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }

    state.ensure_friction_cache(input);
    let total = state.cache.friction.len();
    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let list_h = (avail_h - used_h - 4.0).max(60.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let mut new_confirm: Option<PendingConfirm> = None;
    let mut clear_note = false;
    let note_trimmed = state.friction_note.trim().to_string();

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_friction_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    match state.cache.friction[pos] {
                        FrictionDisplayItem::HostHeader(hi) => {
                            let host = &input.data.friction[hi];
                            ui.push_id(("friction_host", host.host.as_str()), |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(row_w, LIST_ROW_H),
                                    egui::Sense::hover(),
                                );
                                if !ui.is_rect_visible(rect) {
                                    return;
                                }
                                let label = if host.local {
                                    format!("{} (local)", clean_single_line(&host.host, 40))
                                } else {
                                    clean_single_line(&host.host, 40)
                                };
                                let mut child = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect)
                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                );
                                child.label(
                                    egui::RichText::new(label)
                                        .font(egui::FontId::monospace(11.5))
                                        .strong()
                                        .color(BRIGHT),
                                );
                            });
                        }
                        FrictionDisplayItem::HostError(hi) => {
                            let host = &input.data.friction[hi];
                            ui.push_id(("friction_err", host.host.as_str()), |ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(row_w, LIST_ROW_H),
                                    egui::Sense::hover(),
                                );
                                if !ui.is_rect_visible(rect) {
                                    return;
                                }
                                ui.painter()
                                    .rect_filled(rect, egui::CornerRadius::same(3), RED_BG);
                                let content = rect.shrink2(egui::vec2(6.0, 3.0));
                                let mut child = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(content)
                                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                                );
                                let budget = mono_char_budget(content.width(), 10.5);
                                child.label(
                                    egui::RichText::new(clean_single_line(&host.error, budget))
                                        .font(egui::FontId::monospace(10.5))
                                        .color(ERR_RED),
                                );
                            });
                        }
                        FrictionDisplayItem::Entry(hi, ei) => {
                            let host = &input.data.friction[hi];
                            let r = &host.entries[ei];
                            let is_local = host.local;
                            ui.push_id(("friction_row", host.host.as_str(), r.id), |ui| {
                                let (row_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(row_w, LIST_ROW_H),
                                    egui::Sense::hover(),
                                );
                                if !ui.is_rect_visible(row_rect) {
                                    return;
                                }
                                ui.painter().rect(
                                    row_rect,
                                    egui::CornerRadius::same(4),
                                    NOTICE_BG,
                                    egui::Stroke::new(1.0, HEAD_BORDER),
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

                                draw_pill(
                                    &mut child,
                                    &format!("#{}", r.id),
                                    if r.is_open() { AMBER } else { MUTED },
                                    FIELD_BG,
                                );
                                draw_pill(&mut child, &r.kind, DESC_TEXT, FIELD_BG);
                                draw_pill(
                                    &mut child,
                                    &format!("+{}", r.votes),
                                    BLUE_ACCENT,
                                    FIELD_BG,
                                );
                                if is_local && r.is_open() {
                                    let can_resolve = !note_trimmed.is_empty();
                                    let resp = child.add_enabled(
                                        can_resolve,
                                        egui::Button::new(
                                            egui::RichText::new("Resolve")
                                                .font(egui::FontId::monospace(10.5))
                                                .color(if can_resolve { OK_GREEN } else { MUTED }),
                                        )
                                        .fill(if can_resolve { GREEN_BG } else { FIELD_BG })
                                        .stroke(egui::Stroke::new(1.0, BORDER)),
                                    );
                                    if can_resolve && resp.clicked() {
                                        // Preserve the note verbatim after `--` (matching decision answers).
                                        let verb = format!(
                                            "wall.friction.resolve {} -- {}",
                                            r.id, note_trimmed
                                        );
                                        if !r.links.is_empty() {
                                            new_confirm = Some(PendingConfirm {
                                                tab: FleetTab::Friction,
                                                item_key: ConfirmItemKey::Friction {
                                                    host: host.host.clone(),
                                                    id: r.id,
                                                },
                                                title: format!(
                                                    "Resolve #{} (linked across hosts)",
                                                    r.id
                                                ),
                                                body: format!(
                                                    "Linked records: {}. Resolving locally with note: {}",
                                                    clean_text(&r.links.join(", ")),
                                                    clean_text(&note_trimmed)
                                                ),
                                                yes_label: "Resolve".to_string(),
                                                verb,
                                                danger: false,
                                                expires_at_ms: None,
                                            });
                                        } else {
                                            out.push(verb);
                                            clear_note = true;
                                        }
                                    }
                                }
                                if !r.links.is_empty() {
                                    draw_pill(
                                        &mut child,
                                        &format!("links:{}", r.links.len()),
                                        MUTED,
                                        FIELD_BG,
                                    );
                                }
                                if !r.resolution.is_empty() {
                                    draw_pill(&mut child, &r.resolution, OK_GREEN, GREEN_BG);
                                }
                                let budget = mono_char_budget(child.available_width(), 11.0);
                                child.label(
                                    egui::RichText::new(clean_single_line(&r.summary, budget))
                                        .font(egui::FontId::monospace(11.0))
                                        .color(if r.is_open() { TEXT } else { MUTED }),
                                );
                            });
                        }
                    }
                }
            });
    });
    if clear_note {
        state.friction_note.clear();
    }
    if let Some(c) = new_confirm {
        state.pending_confirm = Some(c);
    }
    focused
}

pub(super) fn show_history_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
) {
    if !input.data.is_tab_loaded(FleetTab::History) && input.data.history.is_empty() {
        ui.label(
            egui::RichText::new("Loading command history…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_history_cache(input);
    let total = state.cache.history.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No command history.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    let row_w = (inner_w - 10.0).max(100.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_history_list")
            .max_height(avail_h.max(60.0))
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.history[pos];
                    let h = &input.data.history[idx];
                    let code_col = if h.exit_code == 0 { OK_GREEN } else { ERR_RED };
                    ui.push_id(("history_row", idx, h.at.as_str()), |ui| {
                        let (row_rect, _) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::hover(),
                        );
                        if !ui.is_rect_visible(row_rect) {
                            return;
                        }
                        ui.painter().rect(
                            row_rect,
                            egui::CornerRadius::same(4),
                            NOTICE_BG,
                            egui::Stroke::new(1.0, HEAD_BORDER),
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

                        if !h.age.is_empty() {
                            draw_pill(&mut child, &h.age, MUTED, FIELD_BG);
                        }
                        if !h.host.is_empty() {
                            draw_pill(&mut child, &h.host, DESC_TEXT, FIELD_BG);
                        }
                        if !h.agent.is_empty() {
                            draw_pill(&mut child, &h.agent, BLUE_ACCENT, FIELD_BG);
                        }
                        draw_pill(
                            &mut child,
                            &format!("exit {}", h.exit_code),
                            code_col,
                            FIELD_BG,
                        );
                        if !h.duration.is_empty() {
                            draw_pill(&mut child, &h.duration, MUTED, FIELD_BG);
                        }
                        let text = if h.error.is_empty() {
                            h.command_line.as_str()
                        } else {
                            h.error.as_str()
                        };
                        let budget = mono_char_budget(child.available_width(), 11.0);
                        child.label(
                            egui::RichText::new(clean_single_line(text, budget))
                                .font(egui::FontId::monospace(11.0))
                                .color(if h.error.is_empty() { TEXT } else { ERR_RED }),
                        );
                    });
                }
            });
    });
}
