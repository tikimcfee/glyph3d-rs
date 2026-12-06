//! Fleet operational list tabs: Sessions, Friction, and Command History.

use std::collections::BTreeSet;

use wall_core::fleet::{
    FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetSessionRow, FleetTab,
};

use crate::panels::card::Card;

use crate::panels::theme::FIELD_BG;

use super::super::{AMBER, BRIGHT, DESC_TEXT, ERR_RED, MUTED, OK_GREEN, TEXT};
use super::logic::{
    clean_line, clean_text, folds_of, quote_verb_arg, ConfirmItemKey, FrictionDisplayItem,
    PendingConfirm, LIST_ROW_H,
};
use super::state::{
    friction_note_input_id, FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, GREEN_BG,
    RED_BG,
};
use super::widgets::{draw_list_row, row_height, row_text_w};
use crate::panels::text::{content_key, row_key, show_wrapped_rows, WrapText};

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
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_sessions_cache(input);
    let total = state.cache.sessions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching sessions.")
                .font(egui::FontId::proportional(11.5))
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
    let mut toggled: Option<String> = None;
    let mut track: Option<usize> = None;
    {
        let generation = content_key(&(state.cache.epoch, input.data_gen, &state.open_folds));
        let cache = &mut state.cache;
        let folds = &state.open_folds;
        let n = cache.sessions.len();
        cache.sessions_rows.sync(generation, n, row_w, |i| {
            session_row_key(&input.data.sessions[cache.sessions[i]], folds)
        });
    }
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_sessions_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    let folds = &state.open_folds;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.sessions_rows,
        LIST_ROW_H,
        6.0,
        |ui, pos| session_card(&input.data.sessions[cache.sessions[pos]], folds).height(ui, row_w),
        |ui, pos| {
            let idx = cache.sessions[pos];
            let s = &input.data.sessions[idx];
            let resp = ui
                .push_id(
                    ("session_card", s.host.as_str(), s.session_id.as_str()),
                    |ui| session_card(s, folds).show(ui, row_w),
                )
                .inner;
            if resp.clicked == Some(0) {
                track = Some(idx);
            }
            if let Some(key) = resp.toggled {
                toggled = Some(key);
            }
            resp.response.rect.height()
        },
    );
    if let Some(key) = toggled {
        if !state.open_folds.remove(&key) {
            state.open_folds.insert(key);
        }
    }
    if let Some(idx) = track {
        let s = &input.data.sessions[idx];
        let key = s.key();
        if s.untracked {
            out.push(format!("wall.fleet.track {}", quote_verb_arg(&key)));
        } else {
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
    }
    if let Some(c) = new_confirm {
        state.pending_confirm = Some(c);
    }
    if input.data.sessions_omitted > 0 {
        ui.label(
            egui::RichText::new(format!(
                "… {} more sessions omitted",
                input.data.sessions_omitted
            ))
            .font(egui::FontId::proportional(10.5))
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
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return None;
    }

    // Inline resolve note box for local open friction rows.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("resolve note:")
                .font(egui::FontId::proportional(10.5))
                .color(DESC_TEXT),
        );
        let fid = friction_note_input_id();
        rendered_input_ids.push(fid);
        let edit = egui::TextEdit::singleline(&mut state.friction_note)
            .id(fid)
            .hint_text("how it was fixed…")
            .font(egui::FontId::proportional(11.0))
            .desired_width((inner_w - 110.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(fid);
        }
    });

    if input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("No friction records.")
                .font(egui::FontId::proportional(11.5))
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
    let can_resolve = !note_trimmed.is_empty();
    let mut toggled: Option<String> = None;
    let mut resolve: Option<(usize, usize)> = None;
    {
        let generation = content_key(&(state.cache.epoch, input.data_gen, &state.open_folds));
        let cache = &mut state.cache;
        let folds = &state.open_folds;
        let n = cache.friction.len();
        cache.friction_rows.sync(generation, n, row_w, |i| {
            friction_row_key(input, cache.friction[i], folds)
        });
    }
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_friction_list")
        .max_height(list_h)
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    let folds = &state.open_folds;
    // A record is a card; a host's header and its error stay one-line rows.
    let card = |hi: usize, ei: usize| {
        let host = &input.data.friction[hi];
        friction_card(host, &host.entries[ei], folds, can_resolve)
    };
    show_wrapped_rows(
        ui,
        area,
        &mut cache.friction_rows,
        LIST_ROW_H,
        6.0,
        |ui, pos| match cache.friction[pos] {
            FrictionDisplayItem::Entry(hi, ei) => card(hi, ei).height(ui, row_w),
            item => row_height(ui, &friction_row_text(input, &item), row_text_w(row_w)),
        },
        |ui, pos| {
            let item = cache.friction[pos];
            if let FrictionDisplayItem::Entry(hi, ei) = item {
                let host = &input.data.friction[hi];
                let id = ("friction_card", host.host.as_str(), host.entries[ei].id);
                let resp = ui.push_id(id, |ui| card(hi, ei).show(ui, row_w)).inner;
                if resp.clicked == Some(0) && can_resolve {
                    resolve = Some((hi, ei));
                }
                if let Some(key) = resp.toggled {
                    toggled = Some(key);
                }
                return resp.response.rect.height();
            }
            let text = friction_row_text(input, &item);
            let height = row_height(ui, &text, row_text_w(row_w));
            let (id, bg) = match item {
                FrictionDisplayItem::HostError(hi) => (
                    egui::Id::new(("friction_err", input.data.friction[hi].host.as_str())),
                    RED_BG,
                ),
                FrictionDisplayItem::HostHeader(hi) | FrictionDisplayItem::Entry(hi, _) => (
                    egui::Id::new(("friction_host", input.data.friction[hi].host.as_str())),
                    egui::Color32::TRANSPARENT,
                ),
            };
            ui.push_id(id, |ui| draw_list_row(ui, row_w, height, &text, bg));
            height
        },
    );
    if let Some(key) = toggled {
        if !state.open_folds.remove(&key) {
            state.open_folds.insert(key);
        }
    }
    if let Some((hi, ei)) = resolve {
        let host = &input.data.friction[hi];
        let r = &host.entries[ei];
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
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_history_cache(input);
    let total = state.cache.history.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No command history.")
                .font(egui::FontId::proportional(11.5))
                .color(MUTED),
        );
        return;
    }

    let row_w = (inner_w - 10.0).max(100.0);
    {
        let generation = content_key(&(state.cache.epoch, input.data_gen));
        let cache = &mut state.cache;
        let n = cache.history.len();
        cache.history_rows.sync(generation, n, row_w, |i| {
            history_row_key(&input.data.history[cache.history[i]])
        });
    }
    let area = egui::ScrollArea::vertical()
        .id_salt("wall_fleet_history_list")
        .max_height(avail_h.max(60.0))
        .auto_shrink([false, false]);
    let cache = &mut state.cache;
    show_wrapped_rows(
        ui,
        area,
        &mut cache.history_rows,
        LIST_ROW_H,
        6.0,
        |ui, pos| history_card(&input.data.history[cache.history[pos]]).height(ui, row_w),
        |ui, pos| {
            let idx = cache.history[pos];
            let h = &input.data.history[idx];
            ui.push_id(("history_card", idx, h.at.as_str()), |ui| {
                history_card(h).show(ui, row_w)
            })
            .inner
            .response
            .rect
            .height()
        },
    );
}

/// A session card's row key: what its card draws. A mono pill's width is its length, so
/// for fields that change at each refresh (tokens, age; modified and size in the open fold)
/// the key takes the length, not the text, and the card keeps its height.
fn session_row_key(s: &FleetSessionRow, folds: &BTreeSet<String>) -> u64 {
    use std::hash::Hash as _;
    let open = folds_of(folds, &format!("session:{}:{}:", s.host, s.session_id));
    row_key(|h| {
        (&s.host, &s.session_id, &s.harness, &s.state, &s.agent).hash(h);
        (s.tokens_display.chars().count(), s.age.chars().count()).hash(h);
        (s.stale, s.untracked, s.local, &s.title, &s.project).hash(h);
        if !open.is_empty() {
            (&s.model, &s.status, &s.end_reason, &s.parent_session).hash(h);
            (s.mtime.chars().count(), s.size_display.chars().count()).hash(h);
        }
        open.hash(h);
    })
}

/// A Friction row's key: a record's card (what it draws, its age by length) or a host's
/// header or error line.
fn friction_row_key(
    input: &FleetPanelInput<'_>,
    item: FrictionDisplayItem,
    folds: &BTreeSet<String>,
) -> u64 {
    use std::hash::Hash as _;
    row_key(|h| match item {
        FrictionDisplayItem::Entry(hi, ei) => {
            let host = &input.data.friction[hi];
            let r = &host.entries[ei];
            (
                "entry", &host.host, host.local, r.id, &r.status, r.votes, &r.kind,
            )
                .hash(h);
            (
                r.links.len(),
                r.age.chars().count(),
                &r.filed_by,
                &r.summary,
            )
                .hash(h);
            (&r.detail, &r.resolution).hash(h);
            folds_of(folds, &format!("friction:{}:{}:", host.host, r.id)).hash(h);
        }
        FrictionDisplayItem::HostHeader(hi) => {
            let host = &input.data.friction[hi];
            ("header", &host.host, host.local).hash(h);
        }
        FrictionDisplayItem::HostError(hi) => {
            let host = &input.data.friction[hi];
            ("error", &host.host, &host.error).hash(h);
        }
    })
}

/// A history card's row key: what it draws (its age and duration by length), and when it
/// ran, which tells two identical commands apart.
fn history_row_key(r: &FleetHistoryRow) -> u64 {
    use std::hash::Hash as _;
    row_key(|h| {
        (
            &r.at,
            &r.host,
            &r.agent,
            r.exit_code,
            &r.command_line,
            &r.error,
        )
            .hash(h);
        (r.age.chars().count(), r.duration.chars().count()).hash(h);
    })
}

/// A session's card: harness, state, host, agent, model, tokens, age and flags at the top,
/// its title (or project, or id), its particulars in a fold, and Track or Untrack for a
/// session of this host.
fn session_card(s: &FleetSessionRow, open_folds: &BTreeSet<String>) -> Card {
    let state_col = if matches!(s.state.as_str(), "running" | "live") {
        OK_GREEN
    } else {
        MUTED
    };
    let mut header = WrapText::new()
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
        header = header.pill(clean_line(&s.host), 10.0, DESC_TEXT, FIELD_BG);
    }
    if !s.agent.is_empty() {
        header = header.mono(clean_line(&s.agent), 11.0, BRIGHT).space(12.0);
    }
    for (text, fg, bg) in [
        (&s.tokens_display, MUTED, FIELD_BG),
        (&s.age, MUTED, FIELD_BG),
    ] {
        if !text.is_empty() {
            header = header.pill(clean_line(text), 10.0, fg, bg);
        }
    }
    if s.stale {
        header = header.pill("stale", 10.0, AMBER, AMBER_BG);
    }
    if s.untracked {
        header = header.pill("untracked", 10.0, AMBER, AMBER_BG);
    }
    let title = if !s.title.is_empty() {
        &s.title
    } else if !s.project.is_empty() {
        &s.project
    } else {
        &s.session_id
    };
    let mut card = Card::new(clean_line(title))
        .title_color(TEXT)
        .header(header)
        .status(state_col);
    let facts: Vec<WrapText> = [
        ("session", &s.session_id),
        ("project", &s.project),
        ("model", &s.model),
        ("status", &s.status),
        ("ended", &s.end_reason),
        ("parent", &s.parent_session),
        ("modified", &s.mtime),
        ("size", &s.size_display),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| {
        WrapText::new()
            .sans(format!("{k} "), 11.0, DESC_TEXT)
            .mono(clean_line(v), 11.0, TEXT)
    })
    .collect();
    if !facts.is_empty() {
        let key = format!("session:{}:{}:details", s.host, s.session_id);
        let n = facts.len();
        let open = open_folds.contains(&key);
        card = card.fold(key, "details", format!("{n} fields"), facts, open);
    }
    if s.local && !s.session_id.is_empty() {
        card = card.action(if s.untracked { "Track" } else { "Untrack" });
    }
    card
}

/// A Friction list row that is not a record: a host's header or its error.
fn friction_row_text(input: &FleetPanelInput<'_>, item: &FrictionDisplayItem) -> WrapText {
    match *item {
        FrictionDisplayItem::HostHeader(hi) | FrictionDisplayItem::Entry(hi, _) => {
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
    }
}

/// A friction record's card: its number, status, votes, kind, links, age and who filed it
/// at the top, its summary, then its detail and resolution, each closed until opened, and
/// `Resolve` (with the note above) on an open record of this host.
fn friction_card(
    host: &FleetFrictionHost,
    r: &FleetFrictionRow,
    open_folds: &BTreeSet<String>,
    can_resolve: bool,
) -> Card {
    let open = r.is_open();
    let mut header = WrapText::new()
        .pill(
            format!("#{}", r.id),
            10.0,
            if open { AMBER } else { MUTED },
            FIELD_BG,
        )
        .pill(
            clean_line(&r.status),
            10.0,
            if open { AMBER } else { OK_GREEN },
            if open { AMBER_BG } else { GREEN_BG },
        )
        .pill(format!("+{}", r.votes), 10.0, BLUE_ACCENT, FIELD_BG)
        .pill(clean_line(&r.kind), 10.0, DESC_TEXT, FIELD_BG);
    if !r.links.is_empty() {
        header = header.pill(format!("links:{}", r.links.len()), 10.0, MUTED, FIELD_BG);
    }
    let meta: Vec<String> = [&r.age, &r.filed_by]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| clean_line(s))
        .collect();
    if !meta.is_empty() {
        header = header.mono(meta.join(" · "), 10.0, MUTED);
    }
    let mut card = Card::new(clean_line(&r.summary))
        .title_color(if open { TEXT } else { MUTED })
        .header(header)
        .status(if open { AMBER } else { OK_GREEN });
    let key = |fold: &str| format!("friction:{}:{}:{fold}", host.host, r.id);
    for (fold, text) in [("detail", &r.detail), ("resolution", &r.resolution)] {
        let text = clean_text(text);
        let words = text.split_whitespace().count();
        if words == 0 {
            continue;
        }
        card = card.fold(
            key(fold),
            fold,
            if words == 1 {
                "1 word".to_string()
            } else {
                format!("{words} words")
            },
            vec![WrapText::new().sans(text, 11.5, TEXT)],
            open_folds.contains(&key(fold)),
        );
    }
    if host.local && open {
        card = card.action_enabled("Resolve", can_resolve);
    }
    card
}

/// A command history card: age, host, agent, exit code and duration at the top, the
/// command, and its error when it failed.
fn history_card(h: &FleetHistoryRow) -> Card {
    let failed = h.exit_code != 0;
    let mut header = WrapText::new();
    for (text, fg) in [
        (&h.age, MUTED),
        (&h.host, DESC_TEXT),
        (&h.agent, BLUE_ACCENT),
    ] {
        if !text.is_empty() {
            header = header.pill(clean_line(text), 10.0, fg, FIELD_BG);
        }
    }
    header = header.pill(
        format!("exit {}", h.exit_code),
        10.0,
        if failed { ERR_RED } else { OK_GREEN },
        FIELD_BG,
    );
    if !h.duration.is_empty() {
        header = header.pill(clean_line(&h.duration), 10.0, MUTED, FIELD_BG);
    }
    let mut card = Card::new("")
        .header(header)
        .status(if failed { ERR_RED } else { OK_GREEN })
        .text(WrapText::new().mono(clean_line(&h.command_line), 11.0, TEXT));
    if !h.error.is_empty() {
        card = card.text(WrapText::new().mono(clean_text(&h.error), 11.0, ERR_RED));
    }
    card
}

#[cfg(test)]
mod tests {
    use wall_core::fleet::FleetTab;
    use wall_core::input::Platform;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use super::super::super::{MUTED, TEXT};
    use super::super::test_fixtures::sample_work_and_data;
    use super::super::test_support::{make_ctx, raw_viewport};
    use super::super::{show, FleetPanelInput, FleetPanelState};
    use crate::test_support::run_headless;

    /// t97: a friction record is a card: its detail closed until opened, and Resolve off
    /// until there is a note, then staging the resolve (a linked record asks first).
    #[test]
    fn a_friction_card_folds_its_detail_and_resolves_with_the_note() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.friction[0].entries[0].detail =
            "DETAIL_TEXT: the read finishes after the reap and is lost".to_string();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Friction,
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
        let find = |shown: &[(String, egui::Rect)], t: &str| {
            shown
                .iter()
                .find(|(s, _)| s.starts_with(t))
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("no {t:?}: {shown:#?}"))
        };
        // The colour the Resolve label is drawn in.
        let resolve_color = |state: &mut FleetPanelState, verbs: &mut Vec<String>| {
            let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, state, &input, verbs);
            });
            out.shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == "Resolve" => {
                        t.galley.job.sections.first().map(|sec| sec.format.color)
                    }
                    _ => None,
                })
                .expect("a Resolve button")
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let _ = frame(&mut state, &mut verbs, Vec::new());
        }
        let shown = frame(&mut state, &mut verbs, Vec::new());
        let has =
            |shown: &[(String, egui::Rect)], t: &str| shown.iter().any(|(s, _)| s.contains(t));
        assert!(
            has(&shown, "Reap finished reads race"),
            "the summary is the title"
        );
        assert!(
            has(&shown, "#14") && has(&shown, "+3"),
            "the header: {shown:#?}"
        );
        assert!(!has(&shown, "DETAIL_TEXT"), "closed by default: {shown:#?}");
        // Resolve without a note is off (drawn dim) and does nothing.
        assert_eq!(resolve_color(&mut state, &mut verbs), MUTED);
        let resolve = find(&shown, "Resolve");
        let _ = frame(&mut state, &mut verbs, click(resolve, true));
        let _ = frame(&mut state, &mut verbs, click(resolve, false));
        assert!(verbs.is_empty() && state.pending_confirm.is_none());
        // The detail opens in place.
        let detail = find(&shown, "▸ detail");
        let _ = frame(&mut state, &mut verbs, click(detail, true));
        let _ = frame(&mut state, &mut verbs, click(detail, false));
        let shown = frame(&mut state, &mut verbs, Vec::new());
        assert!(has(&shown, "DETAIL_TEXT"), "{shown:#?}");
        // With a note, Resolve is on and stages it; the record is linked, so it asks first.
        state.friction_note = "fixed in abc123".to_string();
        assert_eq!(resolve_color(&mut state, &mut verbs), TEXT);
        let shown = frame(&mut state, &mut verbs, Vec::new());
        let resolve = find(&shown, "Resolve");
        let _ = frame(&mut state, &mut verbs, click(resolve, true));
        let _ = frame(&mut state, &mut verbs, click(resolve, false));
        let confirm = state
            .pending_confirm
            .as_ref()
            .expect("a linked record asks first");
        assert_eq!(confirm.verb, "wall.friction.resolve 14 -- fixed in abc123");
    }

    /// One frame of `input` with `events`: each text painted and where.
    fn texts_of(
        ctx: &egui::Context,
        state: &mut FleetPanelState,
        verbs: &mut Vec<String>,
        input: &FleetPanelInput<'_>,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Rect)> {
        let mut raw = raw_viewport(1280.0, 800.0);
        raw.events = events;
        let out = run_headless(ctx, raw, |ctx| {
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
            .collect()
    }

    /// Clicks `r`'s centre over two frames.
    fn click_on(
        ctx: &egui::Context,
        state: &mut FleetPanelState,
        verbs: &mut Vec<String>,
        input: &FleetPanelInput<'_>,
        r: egui::Rect,
    ) {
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
            let _ = texts_of(ctx, state, verbs, input, events);
        }
    }

    fn input_for<'a>(
        tab: FleetTab,
        placement: &'a FleetPanelPlacement,
        work: &'a wall_core::fleet::FleetWork,
        data: &'a wall_core::fleet::FleetPanelData,
    ) -> FleetPanelInput<'a> {
        let _ = tab;
        FleetPanelInput {
            placement,
            work,
            data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(880.0, 0.0),
                egui::vec2(400.0, 800.0),
            )),
            platform: Platform::Mac,
        }
    }

    fn placement(tab: FleetTab) -> FleetPanelPlacement {
        FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab,
            ..FleetPanelPlacement::default()
        }
    }

    /// t97 cut 2: a session's card tracks an untracked local session from its action, and
    /// keeps its particulars in a fold; a failed command's history card shows its error.
    #[test]
    fn session_and_history_cards_act_and_show_what_matters() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.sessions[0].untracked = true;
        data.sessions[0].model = "MODEL_NAME".to_string();
        data.history[0].exit_code = 2;
        data.history[0].error = "HISTORY_ERROR: the stub refused".to_string();
        let mut verbs = Vec::new();

        let place = placement(FleetTab::Sessions);
        let input = input_for(FleetTab::Sessions, &place, &work, &data);
        let mut state = FleetPanelState::default();
        for _ in 0..5 {
            let _ = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        }
        let shown = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        let has =
            |shown: &[(String, egui::Rect)], t: &str| shown.iter().any(|(s, _)| s.contains(t));
        assert!(
            has(&shown, "▸ details") && !has(&shown, "MODEL_NAME"),
            "{shown:#?}"
        );
        let track = shown
            .iter()
            .find(|(s, _)| s == "Track")
            .map(|(_, r)| *r)
            .expect("a Track action");
        click_on(&ctx, &mut state, &mut verbs, &input, track);
        assert_eq!(verbs, ["wall.fleet.track agy:sess-1"]);

        let place = placement(FleetTab::History);
        let input = input_for(FleetTab::History, &place, &work, &data);
        let mut state = FleetPanelState::default();
        for _ in 0..5 {
            let _ = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        }
        let shown = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        assert!(
            has(&shown, "HISTORY_ERROR") && has(&shown, "exit 2"),
            "{shown:#?}"
        );
    }

    /// t97 cut 2: opening a fold of a decision without its detail asks for it (and drops a
    /// confirm left from another record, as selecting does).
    #[test]
    fn a_decision_cards_fold_asks_for_the_detail() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.decision_details.clear();
        let place = placement(FleetTab::Decisions);
        let input = input_for(FleetTab::Decisions, &place, &work, &data);
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let _ = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        }
        let shown = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        assert!(
            shown.iter().any(|(s, _)| s == "Topbar badge stale rule?"),
            "the question is the title: {shown:#?}"
        );
        state.pending_confirm = Some(super::super::PendingConfirm {
            tab: FleetTab::Decisions,
            item_key: super::super::ConfirmItemKey::Decision("hub-d17".to_string()),
            title: "left over".to_string(),
            body: String::new(),
            yes_label: "Yes".to_string(),
            verb: "wall.noop".to_string(),
            danger: false,
            expires_at_ms: None,
        });
        // The confirm shows above the list: read where the fold is now.
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        }
        assert!(
            state.pending_confirm.is_some(),
            "the confirm stands until something drops it"
        );
        let fold = shown
            .iter()
            .find(|(s, _)| s.starts_with("▸ options") && s.contains("opens the decision"))
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("an options fold without its detail: {shown:#?}"));
        click_on(&ctx, &mut state, &mut verbs, &input, fold);
        assert_eq!(verbs.len(), 1, "{verbs:?}");
        assert!(
            verbs[0].starts_with("wall.fleet.open decisions hub-d"),
            "{verbs:?}"
        );
        assert!(state.pending_confirm.is_none());
    }

    /// t97 cut 2 review: a session's row key changes only with what changes its card's
    /// height: an age or token count of the same length keeps it (they change at every
    /// refresh), a longer one or a new title does not; two runs of the same command keep
    /// separate history keys.
    #[test]
    fn row_keys_follow_what_the_card_draws() {
        let folds = std::collections::BTreeSet::new();
        let (_, data) = sample_work_and_data();
        let s = data.sessions[0].clone();
        let key = |s: &wall_core::fleet::FleetSessionRow| super::session_row_key(s, &folds);
        let mut refreshed = s.clone();
        refreshed.age = "9m".to_string();
        refreshed.tokens_display = "99k".to_string();
        refreshed.mtime = "2026-12-05T10:00:00Z".to_string();
        assert_eq!(
            key(&refreshed),
            key(&s),
            "a refresh of the same lengths keeps the key"
        );
        let mut longer = s.clone();
        longer.age = "12m".to_string();
        assert_ne!(key(&longer), key(&s));
        let mut retitled = s.clone();
        retitled.title = "another title".to_string();
        assert_ne!(key(&retitled), key(&s));
        let h = data.history[0].clone();
        let mut again = h.clone();
        again.at = "2026-12-05T09:05:00Z".to_string();
        assert_ne!(super::history_row_key(&again), super::history_row_key(&h));
    }

    /// t97 cut 2 review: Untrack on a running session asks first, with `--force` and the
    /// session's key quoted as one word, odd characters and all.
    #[test]
    fn untracking_a_running_session_confirms_with_its_key_quoted() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.sessions[0].session_id = "sess 1\"x".to_string();
        data.sessions[0].state = "running".to_string();
        let place = placement(FleetTab::Sessions);
        let input = input_for(FleetTab::Sessions, &place, &work, &data);
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let _ = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        }
        let shown = texts_of(&ctx, &mut state, &mut verbs, &input, Vec::new());
        let untrack = shown
            .iter()
            .find(|(s, _)| s == "Untrack")
            .map(|(_, r)| *r)
            .expect("an Untrack action");
        click_on(&ctx, &mut state, &mut verbs, &input, untrack);
        assert!(verbs.is_empty(), "it asks first: {verbs:?}");
        let confirm = state.pending_confirm.as_ref().expect("a confirm");
        assert_eq!(
            confirm.verb,
            r#"wall.fleet.untrack --force "agy:sess 1\"x""#
        );
        assert!(
            confirm.danger && confirm.title.contains("sess 1\"x"),
            "{confirm:?}"
        );
    }
}
