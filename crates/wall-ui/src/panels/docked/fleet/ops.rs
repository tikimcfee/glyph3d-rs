//! Fleet operational list tabs: Sessions, Friction, and Command History.

use wall_core::fleet::{FleetHistoryRow, FleetSessionRow, FleetTab};

use crate::panels::theme::FIELD_BG;

use super::super::{
    AMBER, BRIGHT, DESC_TEXT, ERR_RED, HEAD_BORDER, MUTED, NOTICE_BG, OK_GREEN, TEXT,
};
use super::logic::{
    clean_line, clean_text, quote_verb_arg, ConfirmItemKey, FrictionDisplayItem, PendingConfirm,
    LIST_ROW_H,
};
use super::state::{
    friction_note_input_id, FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, GREEN_BG,
    RED_BG,
};
use super::widgets::{draw_list_row, row_button, row_height, row_text_w};
use crate::panels::text::{show_wrapped_rows, WrapText};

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
    let has_button = |s: &FleetSessionRow| s.local && !s.session_id.is_empty();
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_sessions_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.sessions_rows,
        cache.sessions.len(),
        row_w,
        LIST_ROW_H,
        4.0,
        |ui, pos| {
            let s = &input.data.sessions[cache.sessions[pos]];
            row_height(ui, &session_row_text(s), row_text_w(row_w, has_button(s)))
        },
        |ui, pos| {
            let s = &input.data.sessions[cache.sessions[pos]];
            let text = session_row_text(s);
            let height = row_height(ui, &text, row_text_w(row_w, has_button(s)));
            let key = s.key();
            ui.push_id(("session_row", s.host.as_str(), s.session_id.as_str()), |ui| {
                let row = draw_list_row(
                    ui,
                    row_w,
                    height,
                    &text,
                    has_button(s),
                    egui::Sense::hover(),
                    NOTICE_BG,
                    HEAD_BORDER,
                );
                let Some(button) = row.button_rect else {
                    return;
                };
                if s.untracked {
                    if row_button(ui, button, "Track", OK_GREEN, GREEN_BG, true) {
                        out.push(format!("wall.fleet.track {}", quote_verb_arg(&key)));
                    }
                } else if row_button(ui, button, "Untrack", AMBER, AMBER_BG, true) {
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
                        title: format!("Untrack session {}", clean_line(&key)),
                        body,
                        yes_label: "Untrack".to_string(),
                        verb,
                        danger: running,
                        expires_at_ms: None,
                    });
                }
            });
            height
        },
    );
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
    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let list_h = (avail_h - used_h - 4.0).max(60.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let mut new_confirm: Option<PendingConfirm> = None;
    let mut clear_note = false;
    let note_trimmed = state.friction_note.trim().to_string();
    let has_button = |item: &FrictionDisplayItem| match *item {
        FrictionDisplayItem::Entry(hi, ei) => {
            input.data.friction[hi].local && input.data.friction[hi].entries[ei].is_open()
        }
        _ => false,
    };
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_friction_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.friction_rows,
        cache.friction.len(),
        row_w,
        LIST_ROW_H,
        4.0,
        |ui, pos| {
            let item = &cache.friction[pos];
            row_height(
                ui,
                &friction_row_text(input, item),
                row_text_w(row_w, has_button(item)),
            )
        },
        |ui, pos| {
            let item = &cache.friction[pos];
            let text = friction_row_text(input, item);
            let height = row_height(ui, &text, row_text_w(row_w, has_button(item)));
            let (id, bg, stroke) = match *item {
                FrictionDisplayItem::HostHeader(hi) => (
                    egui::Id::new(("friction_host", input.data.friction[hi].host.as_str())),
                    egui::Color32::TRANSPARENT,
                    egui::Color32::TRANSPARENT,
                ),
                FrictionDisplayItem::HostError(hi) => (
                    egui::Id::new(("friction_err", input.data.friction[hi].host.as_str())),
                    RED_BG,
                    egui::Color32::TRANSPARENT,
                ),
                FrictionDisplayItem::Entry(hi, ei) => (
                    egui::Id::new((
                        "friction_row",
                        input.data.friction[hi].host.as_str(),
                        input.data.friction[hi].entries[ei].id,
                    )),
                    NOTICE_BG,
                    HEAD_BORDER,
                ),
            };
            ui.push_id(id, |ui| {
                let row = draw_list_row(
                    ui,
                    row_w,
                    height,
                    &text,
                    has_button(item),
                    egui::Sense::hover(),
                    bg,
                    stroke,
                );
                let (FrictionDisplayItem::Entry(hi, ei), Some(button)) = (*item, row.button_rect)
                else {
                    return;
                };
                let host = &input.data.friction[hi];
                let r = &host.entries[ei];
                let can_resolve = !note_trimmed.is_empty();
                let bg = if can_resolve { GREEN_BG } else { FIELD_BG };
                if row_button(ui, button, "Resolve", OK_GREEN, bg, can_resolve) && can_resolve {
                    // Preserve the note verbatim after `--` (matching decision answers).
                    let verb = format!("wall.friction.resolve {} -- {}", r.id, note_trimmed);
                    if !r.links.is_empty() {
                        new_confirm = Some(PendingConfirm {
                            tab: FleetTab::Friction,
                            item_key: ConfirmItemKey::Friction {
                                host: host.host.clone(),
                                id: r.id,
                            },
                            title: format!("Resolve #{} (linked across hosts)", r.id),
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
            });
            height
        },
    );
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
    let text_w = row_text_w(row_w, false);
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_history_list")
        .max_height(avail_h.max(60.0))
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.history_rows,
        cache.history.len(),
        row_w,
        LIST_ROW_H,
        4.0,
        |ui, pos| {
            row_height(
                ui,
                &history_row_text(&input.data.history[cache.history[pos]]),
                text_w,
            )
        },
        |ui, pos| {
            let idx = cache.history[pos];
            let h = &input.data.history[idx];
            let text = history_row_text(h);
            let height = row_height(ui, &text, text_w);
            ui.push_id(("history_row", idx, h.at.as_str()), |ui| {
                draw_list_row(
                    ui,
                    row_w,
                    height,
                    &text,
                    false,
                    egui::Sense::hover(),
                    NOTICE_BG,
                    HEAD_BORDER,
                );
            });
            height
        },
    );
}

/// A session's list row: harness, state and host, its agent, tokens, age and flags, then
/// its title (or project, or id), flowing and wrapping as one paragraph.
fn session_row_text(s: &FleetSessionRow) -> WrapText {
    let state_col = if matches!(s.state.as_str(), "running" | "live") {
        OK_GREEN
    } else {
        MUTED
    };
    let mut t = WrapText::new()
        .pill(clean_line(&s.harness), 10.0, BLUE_ACCENT, FIELD_BG)
        .pill(
            if s.state.is_empty() {
                "—".to_string()
            } else {
                clean_line(&s.state)
            },
            10.0,
            state_col,
            FIELD_BG,
        );
    if !s.host.is_empty() {
        t = t.pill(clean_line(&s.host), 10.0, DESC_TEXT, FIELD_BG);
    }
    if !s.agent.is_empty() {
        t = t.mono(clean_line(&s.agent), 11.0, BRIGHT).space(12.0);
    }
    if !s.tokens_display.is_empty() {
        t = t.pill(clean_line(&s.tokens_display), 10.0, MUTED, FIELD_BG);
    }
    if !s.age.is_empty() {
        t = t.pill(clean_line(&s.age), 10.0, MUTED, FIELD_BG);
    }
    if s.stale {
        t = t.pill("stale", 10.0, AMBER, AMBER_BG);
    }
    if s.untracked {
        t = t.pill("untracked", 10.0, AMBER, AMBER_BG);
    }
    let summary = if !s.title.is_empty() {
        &s.title
    } else if !s.project.is_empty() {
        &s.project
    } else {
        &s.session_id
    };
    t.sans(clean_line(summary), 12.0, TEXT)
}

/// A Friction list row: a host's header, its error, or one record (number, kind, votes,
/// links, resolution, summary), flowing and wrapping as one paragraph.
fn friction_row_text(input: &FleetPanelInput<'_>, item: &FrictionDisplayItem) -> WrapText {
    match *item {
        FrictionDisplayItem::HostHeader(hi) => {
            let host = &input.data.friction[hi];
            let t = WrapText::new().mono(clean_line(&host.host), 11.5, BRIGHT);
            if host.local {
                t.sans(" (local)", 11.5, MUTED)
            } else {
                t
            }
        }
        FrictionDisplayItem::HostError(hi) => {
            WrapText::new().mono(clean_line(&input.data.friction[hi].error), 10.5, ERR_RED)
        }
        FrictionDisplayItem::Entry(hi, ei) => {
            let r = &input.data.friction[hi].entries[ei];
            let mut t = WrapText::new()
                .pill(
                    format!("#{}", r.id),
                    10.0,
                    if r.is_open() { AMBER } else { MUTED },
                    FIELD_BG,
                )
                .pill(clean_line(&r.kind), 10.0, DESC_TEXT, FIELD_BG)
                .pill(format!("+{}", r.votes), 10.0, BLUE_ACCENT, FIELD_BG);
            if !r.links.is_empty() {
                t = t.pill(format!("links:{}", r.links.len()), 10.0, MUTED, FIELD_BG);
            }
            if !r.resolution.is_empty() {
                t = t.pill(clean_line(&r.resolution), 10.0, OK_GREEN, GREEN_BG);
            }
            t.sans(
                clean_line(&r.summary),
                12.0,
                if r.is_open() { TEXT } else { MUTED },
            )
        }
    }
}

/// A command history row: age, host, agent, exit code and duration, then the command (or
/// its error), flowing and wrapping as one paragraph.
fn history_row_text(h: &FleetHistoryRow) -> WrapText {
    let code_col = if h.exit_code == 0 { OK_GREEN } else { ERR_RED };
    let mut t = WrapText::new();
    if !h.age.is_empty() {
        t = t.pill(clean_line(&h.age), 10.0, MUTED, FIELD_BG);
    }
    if !h.host.is_empty() {
        t = t.pill(clean_line(&h.host), 10.0, DESC_TEXT, FIELD_BG);
    }
    if !h.agent.is_empty() {
        t = t.pill(clean_line(&h.agent), 10.0, BLUE_ACCENT, FIELD_BG);
    }
    t = t.pill(format!("exit {}", h.exit_code), 10.0, code_col, FIELD_BG);
    if !h.duration.is_empty() {
        t = t.pill(clean_line(&h.duration), 10.0, MUTED, FIELD_BG);
    }
    let (text, col) = if h.error.is_empty() {
        (h.command_line.as_str(), TEXT)
    } else {
        (h.error.as_str(), ERR_RED)
    };
    t.mono(clean_line(text), 11.0, col)
}
