//! The Fleet panel's Practice tab: the practice store as the bus serves it (files, changelog,
//! proposals, status, and the friction rubbing on each file), with inline editing and answers.
//!
//! Display and text editing only. Every flag (boundary, open measure, stale, drift, rubbing
//! counts) comes from the bus's `practice` slice; saving, proposing and answering emit
//! `wall.practice.*` verbs, which the agents host turns into the bus's practice ops.

use std::collections::BTreeSet;

use wall_core::fleet::FleetTab;
use wall_core::practice::{FleetPractice, PracticeChangelogEntry, PracticeItem, PracticeProposal};
use wall_core::router::encode_call_invocation;

use crate::panels::card::Card;
use crate::panels::text::WrapText;
use crate::panels::theme::FIELD_BG;

use super::super::{AMBER, BRIGHT, DESC_TEXT, ERR_RED, MUTED, OK_GREEN, TEXT};
use super::logic::{clean_line, clean_text, ConfirmItemKey, PendingConfirm};
use super::state::{FleetPanelInput, FleetPanelState, AMBER_BG, BLUE_ACCENT, GREEN_BG, RED_BG};
use super::widgets::{draw_banner, small_button};

/// The Practice tab's sections, in display order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PracticeSection {
    #[default]
    Files,
    Changelog,
    Proposals,
    Status,
    Rubbing,
}

impl PracticeSection {
    pub const ALL: [PracticeSection; 5] = [
        PracticeSection::Files,
        PracticeSection::Changelog,
        PracticeSection::Proposals,
        PracticeSection::Status,
        PracticeSection::Rubbing,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Changelog => "Changelog",
            Self::Proposals => "Proposals",
            Self::Status => "Status",
            Self::Rubbing => "Rubbing",
        }
    }
}

/// An edit in progress: the text being written against the file as it stood at `base_blob`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PracticeDraft {
    pub path: String,
    pub base_blob: String,
    pub text: String,
    pub why: String,
    /// The proposal this edit accepts (0: none).
    pub proposal: i64,
}

/// View-only Practice tab state (never written to disk; a draft is lost with the wall).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PracticeUiState {
    pub section: PracticeSection,
    /// The file open in the Files section.
    pub open_path: Option<String>,
    pub draft: Option<PracticeDraft>,
    /// The note an answer (decline, comment) carries.
    pub answer_note: String,
    /// A proposal being written for the open file.
    pub propose: Option<(String, String)>,
}

/// Stable ids for the tab's text inputs (focus survives data refreshes).
pub(crate) fn practice_editor_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_practice_editor")
}
pub(crate) fn practice_why_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_practice_why")
}
pub(crate) fn practice_note_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_practice_note")
}
pub(crate) fn practice_propose_what_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_practice_propose_what")
}
pub(crate) fn practice_propose_why_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_practice_propose_why")
}

/// The verb that saves `draft` (argv-encoded: its content keeps every byte).
pub(crate) fn edit_verb(draft: &PracticeDraft) -> String {
    let mut argv = vec![
        "wall.practice.edit".to_string(),
        draft.path.clone(),
        "--base".to_string(),
        draft.base_blob.clone(),
        "--why".to_string(),
        draft.why.trim().to_string(),
    ];
    if draft.proposal > 0 {
        argv.push("--proposal".to_string());
        argv.push(draft.proposal.to_string());
    }
    argv.push("--".to_string());
    argv.push(draft.text.clone());
    encode_call_invocation(&argv)
}

/// The verb that answers proposal `id`.
pub(crate) fn answer_verb(id: i64, action: &str, note: &str) -> String {
    encode_call_invocation(&[
        "wall.practice.answer".to_string(),
        id.to_string(),
        action.to_string(),
        "--".to_string(),
        note.trim().to_string(),
    ])
}

/// The verb that proposes a change to `path`.
pub(crate) fn propose_verb(path: &str, base_blob: &str, what: &str, why: &str) -> String {
    let mut argv = vec![
        "wall.practice.propose".to_string(),
        path.to_string(),
        "--why".to_string(),
        why.trim().to_string(),
    ];
    if !base_blob.is_empty() {
        argv.push("--base".to_string());
        argv.push(base_blob.to_string());
    }
    argv.push("--".to_string());
    argv.push(what.trim().to_string());
    encode_call_invocation(&argv)
}

/// Where a draft stands against the file the bus now serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DraftState {
    /// The file is still at the draft's base.
    Current,
    /// The store now holds exactly the draft's text: it was saved.
    Saved,
    /// The file changed under the draft (someone else's commit).
    Moved,
    /// The file is gone from the store.
    Gone,
}

pub(crate) fn draft_state(practice: &FleetPractice, draft: &PracticeDraft) -> DraftState {
    match practice.item(&draft.path) {
        None => DraftState::Gone,
        Some(item) if item.blob == draft.base_blob => DraftState::Current,
        Some(item) if item.content == draft.text => DraftState::Saved,
        Some(_) => DraftState::Moved,
    }
}

/// Whether the confirm for `key` still applies to what the bus serves.
pub(crate) fn practice_confirm_valid(
    practice: Option<&FleetPractice>,
    state: &PracticeUiState,
    key: &str,
) -> bool {
    let Some(p) = practice else {
        return false;
    };
    if let Some(path) = key.strip_prefix("edit:") {
        return p.editable
            && state
                .draft
                .as_ref()
                .is_some_and(|d| d.path == path && draft_state(p, d) == DraftState::Current);
    }
    if let Some(id) = key.strip_prefix("proposal:") {
        return id
            .parse::<i64>()
            .is_ok_and(|id| p.proposals.iter().any(|pr| pr.id == id && pr.is_open()));
    }
    false
}

/// Lines in `new` that `old` lacks, and the reverse (counted as multisets: a size, not a diff).
pub(crate) fn line_changes(old: &str, new: &str) -> (usize, usize) {
    let mut counts: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    for l in old.lines() {
        *counts.entry(l).or_default() -= 1;
    }
    for l in new.lines() {
        *counts.entry(l).or_default() += 1;
    }
    let added = counts
        .values()
        .filter(|&&c| c > 0)
        .map(|&c| c as usize)
        .sum();
    let removed = counts
        .values()
        .filter(|&&c| c < 0)
        .map(|&c| (-c) as usize)
        .sum();
    (added, removed)
}

/// Whether any of `fields` contains `needle` (already lowercased; empty matches all).
fn matches(needle: &str, fields: &[&str]) -> bool {
    needle.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(needle))
}

fn kb(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

fn kind_heading(kind: &str) -> &'static str {
    match kind {
        "rule" => "Rules",
        "overlay" => "Repo and place overlays",
        "skill" => "Skills",
        "role" => "Roles",
        "hook" => "Hooks",
        _ => "Store docs",
    }
}

const KIND_ORDER: [&str; 6] = ["rule", "overlay", "skill", "role", "hook", "doc"];

fn kind_rank(kind: &str) -> usize {
    KIND_ORDER
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(KIND_ORDER.len())
}

fn label(ui: &mut egui::Ui, text: impl Into<String>, size: f32, color: egui::Color32) {
    ui.label(
        egui::RichText::new(text.into())
            .font(egui::FontId::proportional(size))
            .color(color),
    );
}

/// Draw the Practice tab. Returns the focused text input's id, if any.
pub(super) fn show_practice_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let Some(practice) = input.data.practice.as_ref() else {
        let text = if input.data.is_tab_loaded(FleetTab::Practice) {
            "This bus serves no practice store view."
        } else {
            "Loading practice…"
        };
        label(ui, text, 11.5, MUTED);
        return None;
    };
    let start_y = ui.cursor().top();
    let FleetPanelState {
        practice: ps,
        open_folds,
        pending_confirm,
        filter,
        ..
    } = state;
    let needle = filter.trim().to_lowercase();

    // A saved draft is done once the store holds its text.
    if ps
        .draft
        .as_ref()
        .is_some_and(|d| draft_state(practice, d) == DraftState::Saved)
    {
        ps.draft = None;
    }

    summary_line(ui, practice);
    if !practice.read_error.is_empty() {
        draw_banner(
            ui,
            inner_w - 10.0,
            &format!(
                "Couldn't refresh the practice store; this may be out of date: {}",
                clean_line(&practice.read_error)
            ),
            ERR_RED,
            RED_BG,
        );
    }
    section_strip(ui, ps, practice);
    draft_banner(ui, ps, practice, inner_w);

    let used = (ui.cursor().top() - start_y).max(0.0);
    let body_h = (avail_h - used - 4.0).max(80.0);
    let mut focused = None;
    let mut confirm = None;
    match ps.section {
        PracticeSection::Files => {
            focused = files_section(
                ui,
                ps,
                practice,
                inner_w,
                body_h,
                rendered_input_ids,
                out,
                &mut confirm,
                &needle,
            );
        }
        PracticeSection::Changelog => {
            egui::ScrollArea::vertical()
                .id_salt("wall_fleet_practice_changelog")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    changelog_section(ui, practice, inner_w - 10.0, &needle)
                });
        }
        PracticeSection::Proposals => {
            focused = proposals_section(
                ui,
                ps,
                open_folds,
                practice,
                inner_w,
                body_h,
                rendered_input_ids,
                &mut confirm,
                out,
                &needle,
            );
        }
        PracticeSection::Status => {
            egui::ScrollArea::vertical()
                .id_salt("wall_fleet_practice_status")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| status_section(ui, practice, inner_w - 10.0));
        }
        PracticeSection::Rubbing => {
            egui::ScrollArea::vertical()
                .id_salt("wall_fleet_practice_rubbing")
                .max_height(body_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    rubbing_section(ui, ps, practice, inner_w - 10.0, out)
                });
        }
    }
    if let Some(c) = confirm {
        *pending_confirm = Some(c);
    }
    focused
}

/// An edit in progress that isn't on screen (another section or file, or its file is gone):
/// where it is, with Open (while its file exists) and Discard, so it never blocks other edits.
fn draft_banner(ui: &mut egui::Ui, ps: &mut PracticeUiState, p: &FleetPractice, inner_w: f32) {
    let Some(d) = ps.draft.as_ref() else {
        return;
    };
    let gone = draft_state(p, d) == DraftState::Gone;
    let on_screen =
        ps.section == PracticeSection::Files && ps.open_path.as_deref() == Some(d.path.as_str());
    // A gone file's editor can't show (its file view closes), so the banner shows at once.
    if on_screen && !gone {
        return;
    }
    let text = if gone {
        format!(
            "Your edit of {} has no file to save to: it is gone from the store.",
            clean_line(&d.path)
        )
    } else {
        format!("Editing {} (one edit at a time).", clean_line(&d.path))
    };
    draw_banner(ui, inner_w - 10.0, &text, AMBER, AMBER_BG);
    let path = d.path.clone();
    ui.horizontal(|ui| {
        if !gone && small_button(ui, "Open", TEXT, FIELD_BG) {
            ps.section = PracticeSection::Files;
            ps.open_path = Some(path);
        }
        if small_button(ui, "Discard", TEXT, FIELD_BG) {
            ps.draft = None;
        }
    });
}

/// Whether a draft holds changes (text its file doesn't have), so it must not be replaced.
fn draft_has_changes(p: &FleetPractice, d: &PracticeDraft) -> bool {
    p.item(&d.path).is_none_or(|item| item.content != d.text)
}

fn summary_line(ui: &mut egui::Ui, p: &FleetPractice) {
    let mut line = WrapText::new()
        .mono(clean_line(&p.store_id), 10.5, DESC_TEXT)
        .sans(" on ", 10.5, MUTED)
        .mono(clean_line(&p.store_host), 10.5, DESC_TEXT)
        .sans("  head ", 10.5, MUTED)
        .mono(short(&p.head).to_string(), 10.5, TEXT)
        .sans("  published ", 10.5, MUTED)
        .mono(format!("v{}", p.published_ver), 10.5, TEXT);
    if !p.unpublished.is_empty() {
        line = line.space(6.0).pill(
            format!("{} unpublished", p.unpublished.len()),
            10.0,
            AMBER,
            AMBER_BG,
        );
    }
    if !p.editable {
        line = line
            .space(6.0)
            .pill("read-only here", 10.0, MUTED, FIELD_BG);
    }
    let w = ui.available_width();
    line.show(ui, w);
}

fn section_strip(ui: &mut egui::Ui, ps: &mut PracticeUiState, p: &FleetPractice) {
    let open_measures = p.changelog.iter().filter(|e| e.measure_open).count();
    let open_props = p.open_proposals().count();
    let rubbing: u64 = p.rubbing.iter().map(|r| r.open).sum();
    let stale = p.agents.iter().filter(|a| a.stale).count();
    ui.horizontal_wrapped(|ui| {
        for section in PracticeSection::ALL {
            let count = match section {
                PracticeSection::Files => 0,
                PracticeSection::Changelog => open_measures,
                PracticeSection::Proposals => open_props,
                PracticeSection::Status => stale,
                PracticeSection::Rubbing => rubbing as usize,
            };
            let text = if count > 0 {
                format!("{} {count}", section.label())
            } else {
                section.label().to_string()
            };
            let on = ps.section == section;
            let (fg, bg) = if on {
                (BRIGHT, BLUE_ACCENT.gamma_multiply(0.35))
            } else if count > 0 && section != PracticeSection::Files {
                (AMBER, FIELD_BG)
            } else {
                (TEXT, FIELD_BG)
            };
            if small_button(ui, &text, fg, bg) {
                ps.section = section;
            }
        }
    });
}

/// One file's row in the Files list.
fn file_card(p: &FleetPractice, item: &PracticeItem) -> Card {
    let mut header = WrapText::new();
    for scope in &item.scopes {
        header = header.pill(clean_line(scope), 10.0, BLUE_ACCENT, FIELD_BG);
    }
    let size = if item.rendered_bytes == 0 {
        kb(item.bytes)
    } else if item.rendered_bytes == item.bytes {
        format!("{} always-on", kb(item.bytes))
    } else {
        format!("{} · {} always-on", kb(item.bytes), kb(item.rendered_bytes))
    };
    header = header.mono(format!("{size}  "), 10.0, MUTED);
    if item.boundary {
        header = header.pill("boundary", 10.0, ERR_RED, RED_BG);
    }
    if item.changed_since_baseline {
        header = header.pill("changed since baseline", 10.0, AMBER, AMBER_BG);
    }
    let rub = p.rubbing_count(&item.path);
    if rub > 0 {
        header = header.pill(format!("{rub} friction"), 10.0, AMBER, AMBER_BG);
    }
    let title = if item.title.is_empty() {
        clean_line(&item.path)
    } else {
        format!("{} · {}", clean_line(&item.title), clean_line(&item.path))
    };
    let mut card = Card::new(title).header(header).selectable(false);
    if !item.summary.is_empty() {
        card = card.text(WrapText::new().sans(clean_text(&item.summary), 11.0, DESC_TEXT));
    }
    card.status(if item.boundary {
        ERR_RED
    } else if rub > 0 {
        AMBER
    } else {
        BLUE_ACCENT
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the tab's state, data and outputs are separate borrows"
)]
fn files_section(
    ui: &mut egui::Ui,
    ps: &mut PracticeUiState,
    p: &FleetPractice,
    inner_w: f32,
    body_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
    confirm: &mut Option<PendingConfirm>,
    needle: &str,
) -> Option<egui::Id> {
    let body_bottom = ui.cursor().top() + body_h;
    let open_item = ps.open_path.as_deref().and_then(|path| p.item(path));
    let Some(item) = open_item else {
        ps.open_path = None;
        let mut items: Vec<&PracticeItem> = p
            .items
            .iter()
            .filter(|i| matches(needle, &[&i.path, &i.title, &i.summary]))
            .collect();
        // Group by kind; within a kind keep the store's INDEX order.
        items.sort_by_key(|i| kind_rank(&i.kind));
        let mut open = None;
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_practice_files")
            .max_height(body_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let w = inner_w - 10.0;
                let mut last_kind = "";
                for item in items {
                    if item.kind != last_kind {
                        last_kind = &item.kind;
                        label(ui, kind_heading(&item.kind), 11.0, DESC_TEXT);
                    }
                    let resp = ui
                        .push_id(("practice_file", item.path.as_str()), |ui| {
                            file_card(p, item).show(ui, w)
                        })
                        .inner;
                    if resp.title_clicked || resp.response.clicked() {
                        open = Some(item.path.clone());
                    }
                }
            });
        if open.is_some() {
            ps.open_path = open;
        }
        return None;
    };

    let mut focused = None;
    ui.horizontal(|ui| {
        if small_button(ui, "‹ Files", TEXT, FIELD_BG) {
            ps.open_path = None;
        }
        label(ui, clean_line(&item.path), 11.5, BRIGHT);
    });
    ps.open_path.as_ref()?;
    file_card(p, item).show(ui, inner_w - 10.0);

    let draft_here = ps.draft.as_ref().is_some_and(|d| d.path == item.path);
    if draft_here {
        focused = editor(
            ui,
            ps,
            p,
            item,
            inner_w,
            body_bottom,
            rendered_input_ids,
            confirm,
        );
    } else {
        ui.horizontal(|ui| {
            let can_edit = p.editable && item.editable;
            if can_edit && ps.draft.is_none() && small_button(ui, "Edit", BRIGHT, FIELD_BG) {
                ps.draft = Some(PracticeDraft {
                    path: item.path.clone(),
                    base_blob: item.blob.clone(),
                    text: item.content.clone(),
                    why: String::new(),
                    proposal: 0,
                });
            }
            if ps.propose.is_none() && small_button(ui, "Propose a change", TEXT, FIELD_BG) {
                ps.propose = Some((String::new(), String::new()));
            }
        });
        if ps.propose.is_some() {
            if let Some(id) = propose_form(ui, ps, item, inner_w, rendered_input_ids, out) {
                focused = Some(id);
            }
        }
        let h = (body_bottom - ui.cursor().top()).max(80.0);
        egui::ScrollArea::vertical()
            .id_salt(("wall_fleet_practice_content", item.path.as_str()))
            .max_height(h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(inner_w - 10.0);
                WrapText::new()
                    .mono(clean_text(&item.content), 11.0, TEXT)
                    .show(ui, inner_w - 14.0);
            });
    }
    focused
}

#[expect(
    clippy::too_many_arguments,
    reason = "the tab's state, data and outputs are separate borrows"
)]
fn editor(
    ui: &mut egui::Ui,
    ps: &mut PracticeUiState,
    p: &FleetPractice,
    item: &PracticeItem,
    inner_w: f32,
    body_bottom: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    confirm: &mut Option<PendingConfirm>,
) -> Option<egui::Id> {
    let mut focused = None;
    let draft = ps.draft.as_mut()?;
    let w = inner_w - 10.0;
    if draft_state(p, draft) == DraftState::Moved {
        draw_banner(
            ui,
            w,
            "This file changed on the store since you started editing. Reload drops your text; \
             Keep mine saves your text over the new version.",
            AMBER,
            AMBER_BG,
        );
        ui.horizontal(|ui| {
            if small_button(ui, "Reload", TEXT, FIELD_BG) {
                draft.text = item.content.clone();
                draft.base_blob = item.blob.clone();
            }
            if small_button(ui, "Keep mine", AMBER, FIELD_BG) {
                draft.base_blob = item.blob.clone();
            }
        });
    }
    if draft.proposal > 0 {
        label(
            ui,
            format!("Accepting proposal #{}", draft.proposal),
            10.5,
            BLUE_ACCENT,
        );
    }
    // What is left of the body, less the why and button rows below the editor.
    let left = (body_bottom - ui.cursor().top() - 76.0).max(90.0);
    let rows = (left / 15.0).clamp(4.0, 60.0) as usize;
    egui::ScrollArea::vertical()
        .id_salt("wall_fleet_practice_editor_scroll")
        .max_height(left)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let id = practice_editor_input_id();
            rendered_input_ids.push(id);
            let edit = egui::TextEdit::multiline(&mut draft.text)
                .id(id)
                .code_editor()
                .font(egui::FontId::monospace(11.5))
                .desired_rows(rows)
                .desired_width(w - 8.0)
                .background_color(FIELD_BG);
            if ui.add(edit).has_focus() {
                focused = Some(id);
            }
        });
    ui.horizontal(|ui| {
        label(ui, "why:", 10.5, DESC_TEXT);
        let id = practice_why_input_id();
        rendered_input_ids.push(id);
        let edit = egui::TextEdit::singleline(&mut draft.why)
            .id(id)
            .hint_text("one line: why this change (goes in the CHANGELOG)")
            .font(egui::FontId::proportional(11.0))
            .desired_width((w - 50.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(id);
        }
    });
    let changed = draft.text != item.content;
    let has_why = !draft.why.trim().is_empty();
    let mut discard = false;
    ui.horizontal(|ui| {
        let ready = changed && has_why && draft_state(p, draft) == DraftState::Current;
        let save_fg = if ready { BRIGHT } else { MUTED };
        if small_button(ui, "Save", save_fg, if ready { GREEN_BG } else { FIELD_BG }) && ready {
            *confirm = Some(save_confirm(p, item, draft));
        }
        if small_button(ui, "Discard", TEXT, FIELD_BG) {
            discard = true;
        }
        let hint = if !changed {
            "no changes yet"
        } else if !has_why {
            "say why to save"
        } else {
            ""
        };
        if !hint.is_empty() {
            label(ui, hint, 10.5, MUTED);
        }
    });
    if discard {
        ps.draft = None;
    }
    focused
}

pub(crate) fn save_confirm(
    p: &FleetPractice,
    item: &PracticeItem,
    draft: &PracticeDraft,
) -> PendingConfirm {
    let (added, removed) = line_changes(&item.content, &draft.text);
    let mut body = format!(
        "One commit on {} (+{added} −{removed} lines), with a CHANGELOG line: {}",
        clean_line(&p.store_host),
        clean_line(draft.why.trim()),
    );
    if item.boundary {
        body.push_str(
            ". This file holds a security or approval boundary: a change that loosens it \
             against the baseline needs a person's yes.",
        );
    }
    PendingConfirm {
        tab: FleetTab::Practice,
        item_key: ConfirmItemKey::Practice(format!("edit:{}", item.path)),
        title: format!("Save {}?", clean_line(&item.path)),
        body,
        yes_label: "Save".to_string(),
        verb: edit_verb(draft),
        danger: item.boundary,
        expires_at_ms: None,
    }
}

fn propose_form(
    ui: &mut egui::Ui,
    ps: &mut PracticeUiState,
    item: &PracticeItem,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let (what, why) = ps.propose.as_mut()?;
    let w = (inner_w - 70.0).max(80.0);
    for (key, text, id, hint) in [
        (
            "what:",
            &mut *what,
            practice_propose_what_input_id(),
            "one line: the change",
        ),
        (
            "why:",
            &mut *why,
            practice_propose_why_input_id(),
            "why it helps",
        ),
    ] {
        ui.horizontal(|ui| {
            label(ui, key, 10.5, DESC_TEXT);
            rendered_input_ids.push(id);
            let edit = egui::TextEdit::singleline(text)
                .id(id)
                .hint_text(hint)
                .font(egui::FontId::proportional(11.0))
                .desired_width(w)
                .background_color(FIELD_BG);
            if ui.add(edit).has_focus() {
                focused = Some(id);
            }
        });
    }
    let ready = !what.trim().is_empty() && !why.trim().is_empty();
    let mut close = false;
    ui.horizontal(|ui| {
        if small_button(ui, "Propose", if ready { BRIGHT } else { MUTED }, FIELD_BG) && ready {
            out.push(propose_verb(&item.path, &item.blob, what, why));
            close = true;
        }
        if small_button(ui, "Cancel", TEXT, FIELD_BG) {
            close = true;
        }
    });
    if close {
        ps.propose = None;
    }
    focused
}

fn changelog_card(e: &PracticeChangelogEntry) -> Card {
    let mut header = WrapText::new();
    if !e.version.is_empty() {
        header = header.pill(clean_line(&e.version), 10.0, BLUE_ACCENT, FIELD_BG);
    }
    if !e.date.is_empty() {
        header = header.mono(format!("{}  ", clean_line(&e.date)), 10.0, MUTED);
    }
    if e.measure_open {
        header = header.pill("measure open", 10.0, AMBER, AMBER_BG);
    } else if !e.result.is_empty() {
        header = header.pill("measured", 10.0, OK_GREEN, GREEN_BG);
    }
    let mut card = Card::new(clean_line(&e.heading))
        .header(header)
        .status(if e.measure_open { AMBER } else { BLUE_ACCENT });
    let mut any = false;
    for (key, text) in [
        ("What", &e.what),
        ("Why", &e.why),
        ("Hypothesis", &e.hypothesis),
        ("Measure", &e.measure),
        ("Result", &e.result),
    ] {
        if text.trim().is_empty() {
            continue;
        }
        any = true;
        card = card.text(
            WrapText::new()
                .bold(format!("{key}: "), 11.0, DESC_TEXT)
                .sans(clean_text(text), 11.0, TEXT),
        );
    }
    if !any && !e.body.trim().is_empty() {
        card = card.text(WrapText::new().sans(clean_text(&e.body), 11.0, TEXT));
    }
    card
}

fn changelog_section(ui: &mut egui::Ui, p: &FleetPractice, w: f32, needle: &str) {
    if p.changelog.is_empty() {
        label(ui, "The changelog is empty.", 11.5, MUTED);
        return;
    }
    // Newest first (the store keeps them newest last).
    for (i, e) in p
        .changelog
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, e)| matches(needle, &[&e.heading, &e.body]))
    {
        ui.push_id(("practice_changelog", i), |ui| {
            changelog_card(e).show(ui, w)
        });
    }
}

fn patch_text(patch: &str) -> WrapText {
    let mut t = WrapText::new();
    let text = clean_text(patch);
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let color = if line.starts_with("+++") || line.starts_with("---") {
            DESC_TEXT
        } else if line.starts_with('+') {
            OK_GREEN
        } else if line.starts_with('-') {
            ERR_RED
        } else if line.starts_with("@@") {
            BLUE_ACCENT
        } else {
            MUTED
        };
        let nl = if i + 1 < lines.len() { "\n" } else { "" };
        t = t.mono(format!("{line}{nl}"), 10.5, color);
    }
    t
}

/// Why "Edit to accept" is off for `pr`, if it is.
fn edit_to_accept_blocked(
    p: &FleetPractice,
    ps: &PracticeUiState,
    pr: &PracticeProposal,
) -> Option<String> {
    if !p.editable {
        return Some("editing takes a person on the store host".to_string());
    }
    if p.item(&pr.path).is_none() {
        return Some(format!("{} is not in the store", clean_line(&pr.path)));
    }
    match ps.draft.as_ref() {
        Some(d) if draft_has_changes(p, d) && (d.path != pr.path || d.proposal != pr.id) => {
            Some(format!(
                "finish or discard your edit of {} first",
                clean_line(&d.path)
            ))
        }
        _ => None,
    }
}

pub(crate) fn proposal_card(
    pr: &PracticeProposal,
    editable: bool,
    has_note: bool,
    open_folds: &BTreeSet<String>,
    edit_blocked: Option<&str>,
) -> Card {
    let open = pr.is_open();
    let mut header = WrapText::new()
        .pill(
            format!("#{}", pr.id),
            10.0,
            if open { AMBER } else { MUTED },
            FIELD_BG,
        )
        .pill(
            clean_line(&pr.status),
            10.0,
            if open { AMBER } else { OK_GREEN },
            if open { AMBER_BG } else { GREEN_BG },
        )
        .mono(format!("{}  ", clean_line(&pr.path)), 10.0, BLUE_ACCENT);
    if pr.loosens_boundary_candidate {
        header = header.pill("loosens a boundary?", 10.0, ERR_RED, RED_BG);
    }
    let meta: Vec<String> = [&pr.proposed_by, &pr.created_at]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| clean_line(s))
        .collect();
    if !meta.is_empty() {
        header = header.mono(meta.join(" · "), 10.0, MUTED);
    }
    let mut card = Card::new(clean_line(&pr.what))
        .title_color(if open { TEXT } else { MUTED })
        .header(header)
        .status(if pr.loosens_boundary_candidate {
            ERR_RED
        } else if open {
            AMBER
        } else {
            OK_GREEN
        });
    if !pr.why.trim().is_empty() {
        card = card.text(WrapText::new().bold("Why: ", 11.0, DESC_TEXT).sans(
            clean_text(&pr.why),
            11.0,
            TEXT,
        ));
    }
    if !pr.patch.trim().is_empty() {
        let key = format!("practice:{}:patch", pr.id);
        let lines = pr.patch.lines().count();
        card = card.fold(
            key.clone(),
            "patch",
            format!("{lines} lines"),
            vec![patch_text(&pr.patch)],
            open_folds.contains(&key),
        );
    }
    for n in &pr.notes {
        card = card.text(
            WrapText::new()
                .mono(
                    format!("{} {}: ", clean_line(&n.by), clean_line(&n.kind)),
                    10.5,
                    MUTED,
                )
                .sans(clean_text(&n.text), 11.0, TEXT),
        );
    }
    if open {
        card = if pr.patch.trim().is_empty() {
            card.action_tip(
                "Edit to accept",
                edit_blocked.is_none(),
                edit_blocked.unwrap_or_default(),
            )
        } else {
            card.action_tip(
                "Accept",
                editable,
                "editing takes a person on the store host",
            )
        };
        card = card.action_enabled("Decline", true).action_tip(
            "Comment",
            has_note,
            "write a note above first",
        );
    }
    card
}

#[expect(
    clippy::too_many_arguments,
    reason = "the tab's state, data and outputs are separate borrows"
)]
fn proposals_section(
    ui: &mut egui::Ui,
    ps: &mut PracticeUiState,
    open_folds: &mut BTreeSet<String>,
    p: &FleetPractice,
    inner_w: f32,
    body_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    confirm: &mut Option<PendingConfirm>,
    out: &mut Vec<String>,
    needle: &str,
) -> Option<egui::Id> {
    let mut focused = None;
    let start = ui.cursor().top();
    ui.horizontal(|ui| {
        label(ui, "note:", 10.5, DESC_TEXT);
        let id = practice_note_input_id();
        rendered_input_ids.push(id);
        let edit = egui::TextEdit::singleline(&mut ps.answer_note)
            .id(id)
            .hint_text("comment, or why you decline…")
            .font(egui::FontId::proportional(11.0))
            .desired_width((inner_w - 60.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(id);
        }
    });
    if p.proposals.is_empty() {
        label(ui, "No proposals.", 11.5, MUTED);
        return focused;
    }
    let has_note = !ps.answer_note.trim().is_empty();
    let h = (body_h - (ui.cursor().top() - start)).max(60.0);
    let mut clicked: Option<(usize, usize)> = None;
    let mut toggled = None;
    egui::ScrollArea::vertical()
        .id_salt("wall_fleet_practice_proposals")
        .max_height(h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Open first, then the rest in the bus's order.
            let mut order: Vec<usize> = (0..p.proposals.len())
                .filter(|&i| {
                    let pr = &p.proposals[i];
                    matches(needle, &[&pr.path, &pr.what, &pr.why, &pr.proposed_by])
                })
                .collect();
            order.sort_by_key(|&i| !p.proposals[i].is_open());
            for i in order {
                let pr = &p.proposals[i];
                let resp = ui
                    .push_id(("practice_proposal", pr.id), |ui| {
                        let blocked = edit_to_accept_blocked(p, ps, pr);
                        proposal_card(pr, p.editable, has_note, open_folds, blocked.as_deref())
                            .show(ui, inner_w - 10.0)
                    })
                    .inner;
                if let Some(a) = resp.clicked {
                    clicked = Some((i, a));
                }
                if let Some(k) = resp.toggled {
                    toggled = Some(k);
                }
            }
        });
    if let Some(k) = toggled {
        if !open_folds.remove(&k) {
            open_folds.insert(k);
        }
    }
    if let Some((i, action)) = clicked {
        let pr = &p.proposals[i];
        let note = ps.answer_note.trim().to_string();
        match action {
            0 if pr.patch.trim().is_empty() => {
                // A prose proposal is accepted by the edit that carries it out. An edit with
                // changes is never replaced (the button is off then); this proposal's own draft
                // is reopened as it stands.
                if let (None, Some(item)) = (edit_to_accept_blocked(p, ps, pr), p.item(&pr.path)) {
                    let own = ps
                        .draft
                        .as_ref()
                        .is_some_and(|d| d.path == pr.path && d.proposal == pr.id);
                    if !own {
                        ps.draft = Some(PracticeDraft {
                            path: item.path.clone(),
                            base_blob: item.blob.clone(),
                            text: item.content.clone(),
                            why: pr.what.clone(),
                            proposal: pr.id,
                        });
                    }
                    ps.open_path = Some(item.path.clone());
                    ps.section = PracticeSection::Files;
                }
            }
            0 => {
                *confirm = Some(PendingConfirm {
                    tab: FleetTab::Practice,
                    item_key: ConfirmItemKey::Practice(format!("proposal:{}", pr.id)),
                    title: format!("Accept proposal #{}?", pr.id),
                    body: format!(
                        "Applies its patch to {} in one commit on {}{}",
                        clean_line(&pr.path),
                        clean_line(&p.store_host),
                        if pr.loosens_boundary_candidate {
                            ". It touches a security or approval boundary: a change that \
                             loosens it against the baseline needs a person's yes."
                        } else {
                            "."
                        }
                    ),
                    yes_label: "Accept".to_string(),
                    verb: answer_verb(pr.id, "accept", &note),
                    danger: pr.loosens_boundary_candidate,
                    expires_at_ms: None,
                });
            }
            1 => {
                // Declining closes the proposal for good: it asks first, like friction resolve.
                *confirm = Some(PendingConfirm {
                    tab: FleetTab::Practice,
                    item_key: ConfirmItemKey::Practice(format!("proposal:{}", pr.id)),
                    title: format!("Decline proposal #{}?", pr.id),
                    body: if note.is_empty() {
                        "Closes it as declined, with no note.".to_string()
                    } else {
                        format!(
                            "Closes it as declined, with the note: {}",
                            clean_line(&note)
                        )
                    },
                    yes_label: "Decline".to_string(),
                    verb: answer_verb(pr.id, "decline", &note),
                    danger: false,
                    expires_at_ms: None,
                });
            }
            2 if has_note => {
                out.push(answer_verb(pr.id, "comment", &note));
                ps.answer_note.clear();
            }
            _ => {}
        }
    }
    focused
}

fn status_section(ui: &mut egui::Ui, p: &FleetPractice, w: f32) {
    let mut card = Card::new(format!("Published v{}", p.published_ver))
        .kv("from", short(&p.published_rev).to_string())
        .kv("head", short(&p.head).to_string())
        .status(if p.unpublished.is_empty() {
            OK_GREEN
        } else {
            AMBER
        });
    for c in &p.unpublished {
        card = card.text(
            WrapText::new()
                .mono(format!("{} ", short(&c.sha)), 10.5, AMBER)
                .sans(clean_line(&c.subject), 11.0, TEXT)
                .mono(
                    format!("  {} {}", clean_line(&c.by), clean_line(&c.at)),
                    10.0,
                    MUTED,
                ),
        );
    }
    card.show(ui, w);

    let mut base = Card::new(format!("Boundary baseline {}", clean_line(&p.baseline.tag)))
        .kv("rev", short(&p.baseline.rev).to_string());
    if p.baseline.changed_boundary_paths.is_empty() {
        base = base
            .note("No boundary file differs from the baseline.", OK_GREEN)
            .status(OK_GREEN);
    } else {
        base = base.status(ERR_RED);
        for path in &p.baseline.changed_boundary_paths {
            base = base.text(WrapText::new().mono(clean_line(path), 11.0, ERR_RED));
        }
    }
    base.show(ui, w);

    let mut hosts = Card::new("Hosts").status(BLUE_ACCENT);
    for h in &p.hosts {
        let state = if !h.reachable {
            ("unreachable", MUTED)
        } else if h.drift {
            ("not applied", AMBER)
        } else {
            ("current", OK_GREEN)
        };
        hosts = hosts.text(
            WrapText::new()
                .mono(clean_line(&h.host), 11.0, TEXT)
                .mono(
                    format!("  v{} applied v{}  ", h.active_ver, h.applied_ver),
                    10.5,
                    MUTED,
                )
                .pill(state.0, 10.0, state.1, FIELD_BG),
        );
    }
    hosts.show(ui, w);

    let stale: Vec<_> = p.agents.iter().filter(|a| a.stale).collect();
    let mut agents = Card::new(format!(
        "Agents: {} current, {} stale",
        p.agents.len() - stale.len(),
        stale.len()
    ))
    .status(if stale.is_empty() { OK_GREEN } else { AMBER });
    for a in &stale {
        agents = agents.text(
            WrapText::new()
                .mono(
                    format!("{}@{}", clean_line(&a.name), clean_line(&a.host)),
                    11.0,
                    AMBER,
                )
                .mono(format!("  v{}", a.ver), 10.5, MUTED),
        );
    }
    agents.show(ui, w);

    if !p.rendered.is_empty() {
        let mut sizes = Card::new(format!("Always-on sizes (budget {})", kb(p.budget_bytes)))
            .status(BLUE_ACCENT);
        for r in &p.rendered {
            let over = p.budget_bytes > 0 && r.bytes > p.budget_bytes;
            sizes = sizes.text(
                WrapText::new()
                    .mono(
                        format!("{} ({})", clean_line(&r.set), clean_line(&r.harness)),
                        10.5,
                        TEXT,
                    )
                    .mono(
                        format!("  {}", kb(r.bytes)),
                        10.5,
                        if over { ERR_RED } else { MUTED },
                    ),
            );
        }
        sizes.show(ui, w);
    }
}

fn rubbing_section(
    ui: &mut egui::Ui,
    ps: &mut PracticeUiState,
    p: &FleetPractice,
    w: f32,
    out: &mut Vec<String>,
) {
    let mut rows: Vec<_> = p.rubbing.iter().filter(|r| !r.items.is_empty()).collect();
    if rows.is_empty() {
        label(ui, "No open friction cites a practice file.", 11.5, MUTED);
        return;
    }
    rows.sort_by(|a, b| b.open.cmp(&a.open).then_with(|| a.path.cmp(&b.path)));
    for r in rows {
        let mut card = Card::new(clean_line(&r.path))
            .header(WrapText::new().pill(format!("{} open", r.open), 10.0, AMBER, AMBER_BG))
            .status(AMBER);
        for f in &r.items {
            card = card.text(
                WrapText::new()
                    .pill(
                        format!("#{}@{}", f.id, clean_line(&f.host)),
                        10.0,
                        AMBER,
                        FIELD_BG,
                    )
                    .pill(format!("+{}", f.votes), 10.0, BLUE_ACCENT, FIELD_BG)
                    .sans(format!(" {}", clean_line(&f.summary)), 11.0, TEXT),
            );
        }
        card = card.action("Open file").action("Friction tab");
        let resp = ui
            .push_id(("practice_rubbing", r.path.as_str()), |ui| card.show(ui, w))
            .inner;
        match resp.clicked {
            Some(0) => {
                ps.open_path = Some(r.path.clone());
                ps.section = PracticeSection::Files;
            }
            Some(1) => out.push("wall.fleet.open friction".to_string()),
            _ => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use wall_core::fleet::FleetTab;
    use wall_core::input::Platform;
    use wall_core::practice::{
        FleetPractice, PracticeAgentStatus, PracticeBaseline, PracticeChangelogEntry,
        PracticeCommit, PracticeFrictionCite, PracticeHostStatus, PracticeItem, PracticeProposal,
        PracticeRubbing,
    };
    use wall_core::router::decode_call_invocation;
    use wall_core::store::{FleetPanelPlacement, PanelSide};

    use super::super::test_fixtures::sample_work_and_data;
    use super::super::test_support::{make_ctx, raw_viewport};
    use super::super::{show, FleetPanelInput, FleetPanelState};
    use super::{draft_state, DraftState, PracticeSection};
    use crate::test_support::run_headless;

    /// A small store: a plain rule, a boundary rule, a skill; one open measure; a patch proposal
    /// on the boundary rule, a prose proposal on the plain rule; friction on the plain rule.
    pub(crate) fn sample_practice() -> FleetPractice {
        let item =
            |path: &str, kind: &str, title: &str, content: &str, boundary: bool| PracticeItem {
                path: path.to_string(),
                kind: kind.to_string(),
                title: title.to_string(),
                scopes: vec!["global".to_string()],
                harnesses: vec!["claude".to_string()],
                priority: 10,
                summary: format!("{title} summary"),
                bytes: content.len() as u64,
                rendered_bytes: if kind == "rule" {
                    content.len() as u64
                } else {
                    0
                },
                content: content.to_string(),
                blob: format!("blob-{path}"),
                boundary,
                changed_since_baseline: false,
                editable: true,
            };
        FleetPractice {
            store_host: "hub".to_string(),
            store_id: "fleet-practice".to_string(),
            head: "0123456789abcdef".to_string(),
            proposals_seq: 3,
            published_ver: 8,
            published_rev: "fedcba9876543210".to_string(),
            unpublished: vec![PracticeCommit {
                sha: "0123456789abcdef".to_string(),
                by: "person".to_string(),
                at: "2026-12-09".to_string(),
                subject: "rules/10: tighten batching".to_string(),
            }],
            editable: true,
            budget_bytes: 20000,
            rendered: Vec::new(),
            items: vec![
                item(
                    "rules/10-how-to-work.md",
                    "rule",
                    "How to work",
                    "# How\nBATCH_LINE\n",
                    false,
                ),
                item(
                    "rules/30-fleet-git-and-security.md",
                    "rule",
                    "Fleet git",
                    "# Git\nGATE_LINE\n",
                    true,
                ),
                item(
                    "skills/fan-out/SKILL.md",
                    "skill",
                    "Fan out",
                    "# Fan out\n",
                    false,
                ),
            ],
            changelog: vec![PracticeChangelogEntry {
                heading: "v8 (2026-12-09)".to_string(),
                version: "v8".to_string(),
                date: "2026-12-09".to_string(),
                what: "Batch details".to_string(),
                hypothesis: "fewer rounds".to_string(),
                measure: "messages per batch".to_string(),
                measure_open: true,
                ..PracticeChangelogEntry::default()
            }],
            baseline: PracticeBaseline {
                tag: "boundary-baseline".to_string(),
                rev: "c1c0333".to_string(),
                changed_boundary_paths: Vec::new(),
            },
            proposals: vec![
                PracticeProposal {
                    id: 7,
                    status: "open".to_string(),
                    path: "rules/30-fleet-git-and-security.md".to_string(),
                    what: "PATCH_PROPOSAL".to_string(),
                    why: "less friction".to_string(),
                    patch: "--- a\n+++ b\n@@ -1 +1 @@\n-GATE_LINE\n+NEW_GATE\n".to_string(),
                    proposed_by: "builder-1".to_string(),
                    loosens_boundary_candidate: true,
                    ..PracticeProposal::default()
                },
                PracticeProposal {
                    id: 8,
                    status: "open".to_string(),
                    path: "rules/10-how-to-work.md".to_string(),
                    what: "PROSE_PROPOSAL".to_string(),
                    why: "say it shorter".to_string(),
                    proposed_by: "builder-2".to_string(),
                    ..PracticeProposal::default()
                },
            ],
            rubbing: vec![PracticeRubbing {
                path: "rules/10-how-to-work.md".to_string(),
                open: 2,
                items: vec![PracticeFrictionCite {
                    id: 14,
                    host: "laptop".to_string(),
                    summary: "RUB_SUMMARY".to_string(),
                    status: "open".to_string(),
                    votes: 3,
                }],
            }],
            hosts: vec![PracticeHostStatus {
                host: "hub".to_string(),
                reachable: true,
                active_ver: 8,
                applied_ver: 8,
                drift: false,
            }],
            agents: vec![PracticeAgentStatus {
                host: "hub".to_string(),
                name: "STALE_AGENT".to_string(),
                ver: 6,
                stale: true,
            }],
            read_error: String::new(),
        }
    }

    struct Rig {
        ctx: egui::Context,
        placement: FleetPanelPlacement,
        work: wall_core::fleet::FleetWork,
        data: wall_core::fleet::FleetPanelData,
        state: FleetPanelState,
        verbs: Vec<String>,
    }

    impl Rig {
        fn new(practice: Option<FleetPractice>) -> Self {
            let (work, mut data) = sample_work_and_data();
            data.practice = practice;
            data.loaded_tabs.push(FleetTab::Practice);
            Self {
                ctx: make_ctx(),
                placement: FleetPanelPlacement {
                    open: true,
                    side: PanelSide::Right,
                    tab: FleetTab::Practice,
                    ..FleetPanelPlacement::default()
                },
                work,
                data,
                state: FleetPanelState::default(),
                verbs: Vec::new(),
            }
        }

        /// One frame with `events`: each text painted and where.
        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<(String, egui::Rect)> {
            let input = FleetPanelInput {
                placement: &self.placement,
                work: &self.work,
                data: &self.data,
                work_gen: 1,
                data_gen: 1,
                now_ms: 0.0,
                selected: None,
                dock_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(780.0, 0.0),
                    egui::vec2(500.0, 900.0),
                )),
                platform: Platform::Mac,
            };
            let mut raw = raw_viewport(1280.0, 900.0);
            raw.events = events;
            let state = &mut self.state;
            let verbs = &mut self.verbs;
            let out = run_headless(&self.ctx, raw, |ctx| {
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
                .collect()
        }

        fn settle(&mut self) -> Vec<(String, egui::Rect)> {
            for _ in 0..4 {
                let _ = self.frame(Vec::new());
            }
            self.frame(Vec::new())
        }

        fn click(&mut self, text: &str) {
            let shown = self.settle();
            // The first exact match (a confirm box draws above the tab body), else a prefix.
            let r = shown
                .iter()
                .find(|(s, _)| s == text)
                .or_else(|| shown.iter().find(|(s, _)| s.starts_with(text)))
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("no {text:?}: {shown:#?}"));
            for pressed in [true, false] {
                let _ = self.frame(vec![
                    egui::Event::PointerMoved(r.center()),
                    egui::Event::PointerButton {
                        pos: r.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
            }
        }
    }

    fn has(shown: &[(String, egui::Rect)], t: &str) -> bool {
        shown.iter().any(|(s, _)| s.contains(t))
    }

    fn argv(verb: &str) -> Vec<String> {
        decode_call_invocation(verb.strip_prefix("call ").expect("an argv-encoded verb"))
            .expect("decodes")
    }

    #[test]
    fn practice_tab_says_when_it_is_loading_or_absent() {
        let mut rig = Rig::new(None);
        rig.data.loaded_tabs.clear();
        assert!(has(&rig.settle(), "Loading practice"));
        rig.data.loaded_tabs.push(FleetTab::Practice);
        assert!(has(&rig.settle(), "serves no practice store view"));
    }

    #[test]
    fn practice_tab_shows_the_store_with_the_bus_flags() {
        let mut rig = Rig::new(Some(sample_practice()));
        let shown = rig.settle();
        for t in [
            "1 unpublished",
            "Changelog 1",
            "Proposals 2",
            "Rubbing 2",
            "Status 1",
            "Rules",
            "Skills",
            "boundary",
            "2 friction",
            "How to work · rules/10-how-to-work.md",
        ] {
            assert!(has(&shown, t), "{t:?} in {shown:#?}");
        }
        rig.click("Changelog");
        let shown = rig.settle();
        assert!(has(&shown, "measure open") && has(&shown, "messages per batch"));
        rig.click("Status");
        let shown = rig.settle();
        assert!(has(&shown, "STALE_AGENT@hub") && has(&shown, "1 stale"));
        rig.click("Rubbing");
        let shown = rig.settle();
        assert!(has(&shown, "RUB_SUMMARY") && has(&shown, "#14@laptop"));
        rig.click("Friction tab");
        assert_eq!(rig.verbs, vec!["wall.fleet.open friction".to_string()]);
    }

    #[test]
    fn practice_edit_saves_through_a_confirm_and_ends_when_the_store_has_it() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("How to work");
        assert!(has(&rig.settle(), "BATCH_LINE"), "the file's content shows");
        rig.click("Edit");
        let draft = rig
            .state
            .practice
            .draft
            .as_mut()
            .expect("Edit opens a draft");
        assert_eq!(draft.base_blob, "blob-rules/10-how-to-work.md");
        // Nothing to save until the text changes and there is a why.
        rig.click("Save");
        assert!(rig.state.pending_confirm.is_none());
        let draft = rig.state.practice.draft.as_mut().unwrap();
        draft.text = "# How\nBATCH_LINE\nwith \"quotes\" and -- dashes\n".to_string();
        draft.why = "say how batches end".to_string();
        rig.click("Save");
        let confirm = rig.state.pending_confirm.clone().expect("Save asks first");
        assert!(!confirm.danger, "not a boundary file");
        assert_eq!(
            argv(&confirm.verb),
            [
                "wall.practice.edit",
                "rules/10-how-to-work.md",
                "--base",
                "blob-rules/10-how-to-work.md",
                "--why",
                "say how batches end",
                "--",
                "# How\nBATCH_LINE\nwith \"quotes\" and -- dashes\n",
            ]
        );
        rig.click("Save"); // the confirm's Save
        assert_eq!(rig.verbs, vec![confirm.verb.clone()]);
        assert!(
            rig.state.practice.draft.is_some(),
            "kept until the store has it"
        );
        // The bus serves the new version: the draft is done.
        let p = rig.data.practice.as_mut().unwrap();
        p.items[0].content = "# How\nBATCH_LINE\nwith \"quotes\" and -- dashes\n".to_string();
        p.items[0].blob = "blob-2".to_string();
        let _ = rig.settle();
        assert!(rig.state.practice.draft.is_none());
    }

    #[test]
    fn practice_draft_on_a_moved_file_cannot_save_until_reloaded_or_kept() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("How to work");
        rig.click("Edit");
        {
            let d = rig.state.practice.draft.as_mut().unwrap();
            d.text = "MINE".to_string();
            d.why = "mine".to_string();
        }
        rig.click("Save");
        assert!(rig.state.pending_confirm.is_some());
        // Someone else commits the file: the pending confirm drops, and Save is off.
        let p = rig.data.practice.as_mut().unwrap();
        p.items[0].content = "THEIRS".to_string();
        p.items[0].blob = "blob-theirs".to_string();
        let shown = rig.settle();
        assert!(rig.state.pending_confirm.is_none(), "a stale confirm drops");
        assert!(has(&shown, "changed on the store"), "{shown:#?}");
        let p = rig.data.practice.clone().unwrap();
        let d = rig.state.practice.draft.clone().unwrap();
        assert_eq!(draft_state(&p, &d), DraftState::Moved);
        rig.click("Save");
        assert!(rig.state.pending_confirm.is_none());
        rig.click("Keep mine");
        let d = rig.state.practice.draft.clone().unwrap();
        assert_eq!(
            (d.base_blob.as_str(), d.text.as_str()),
            ("blob-theirs", "MINE")
        );
        rig.click("Save");
        let confirm = rig
            .state
            .pending_confirm
            .clone()
            .expect("saves over the new base");
        assert_eq!(argv(&confirm.verb)[3], "blob-theirs");
    }

    #[test]
    fn practice_boundary_edit_confirms_as_danger() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("Fleet git");
        rig.click("Edit");
        let d = rig.state.practice.draft.as_mut().unwrap();
        d.text.push_str("more\n");
        d.why = "w".to_string();
        rig.click("Save");
        let c = rig.state.pending_confirm.clone().unwrap();
        assert!(c.danger && c.body.contains("needs a person's yes"), "{c:?}");
    }

    #[test]
    fn practice_proposals_accept_decline_and_edit_to_accept() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("Proposals");
        let shown = rig.settle();
        assert!(has(&shown, "PATCH_PROPOSAL") && has(&shown, "loosens a boundary?"));
        // A patch proposal: Accept asks first, as danger (it loosens a boundary).
        rig.click("Accept");
        let c = rig
            .state
            .pending_confirm
            .clone()
            .expect("Accept asks first");
        assert!(c.danger);
        assert_eq!(
            argv(&c.verb),
            ["wall.practice.answer", "7", "accept", "--", ""]
        );
        rig.state.pending_confirm = None;
        // Comment is off without a note; Decline carries the note.
        rig.click("Comment");
        assert!(rig.verbs.is_empty());
        rig.state.practice.answer_note = "not now".to_string();
        rig.click("Decline");
        let c = rig
            .state
            .pending_confirm
            .clone()
            .expect("Decline asks first");
        assert!(rig.verbs.is_empty() && c.body.contains("not now"), "{c:?}");
        rig.click("Decline"); // the confirm's
        assert_eq!(
            argv(&rig.verbs[0]),
            ["wall.practice.answer", "7", "decline", "--", "not now"]
        );
        // A prose proposal is accepted by editing: it opens the file with the proposal attached.
        rig.click("Edit to accept");
        let d = rig
            .state
            .practice
            .draft
            .clone()
            .expect("a draft for the prose proposal");
        assert_eq!(
            (d.path.as_str(), d.proposal),
            ("rules/10-how-to-work.md", 8)
        );
        assert_eq!(rig.state.practice.section, PracticeSection::Files);
        assert!(has(&rig.settle(), "Accepting proposal #8"));
    }

    #[test]
    fn practice_line_changes_and_the_filter() {
        assert_eq!(super::line_changes("a\nb\nc\n", "a\nB\nc\nd\n"), (2, 1));
        assert_eq!(super::line_changes("same\n", "same\n"), (0, 0));
        let mut rig = Rig::new(Some(sample_practice()));
        rig.state.filter = "fan".to_string();
        let shown = rig.settle();
        assert!(
            has(&shown, "Fan out") && !has(&shown, "How to work"),
            "{shown:#?}"
        );
    }

    #[test]
    fn practice_tab_hides_when_the_bus_does_not_offer_it() {
        let mut rig = Rig::new(None);
        rig.placement.tab = FleetTab::Friction;
        assert!(rig.settle().iter().any(|(s, _)| s == "Practice"));
        rig.data.unavailable_tabs.push(FleetTab::Practice);
        assert!(!rig.settle().iter().any(|(s, _)| s == "Practice"));
        // Opened anyway (`wall.fleet.open practice`): it says why it is empty.
        rig.placement.tab = FleetTab::Practice;
        assert!(has(&rig.settle(), "needs a newer rmuxai"));
    }

    /// An edit whose file is gone from the store, or that sits off screen, shows where it is
    /// with Discard, and never blocks editing another file once discarded; a changed draft
    /// turns "Edit to accept" off instead of being replaced.
    #[test]
    fn practice_draft_banner_discards_a_gone_edit_and_guards_edit_to_accept() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("How to work");
        rig.click("Edit");
        rig.state.practice.draft.as_mut().unwrap().text = "MINE".to_string();
        // Off screen (Proposals): the banner says where the edit is; Edit to accept is off.
        rig.click("Proposals");
        let shown = rig.settle();
        assert!(has(&shown, "Editing rules/10-how-to-work.md"), "{shown:#?}");
        let mut p = rig.data.practice.clone().unwrap();
        p.proposals[1].path = "skills/fan-out/SKILL.md".to_string();
        rig.data.practice = Some(p);
        rig.click("Edit to accept");
        let d = rig.state.practice.draft.clone().unwrap();
        assert_eq!(
            (d.path.as_str(), d.text.as_str()),
            ("rules/10-how-to-work.md", "MINE")
        );
        // The file disappears from the store: the banner says so and Discard clears it.
        rig.data.practice.as_mut().unwrap().items.remove(0);
        let shown = rig.settle();
        assert!(has(&shown, "gone from the store"), "{shown:#?}");
        rig.click("Discard");
        assert!(rig.state.practice.draft.is_none());
        // Editing another file works again.
        rig.click("Files");
        rig.click("Fan out");
        rig.click("Edit");
        assert_eq!(
            rig.state.practice.draft.as_ref().map(|d| d.path.as_str()),
            Some("skills/fan-out/SKILL.md")
        );
    }

    /// The file being edited, open on screen, disappears from the store: the gone-draft
    /// banner shows on that very frame.
    #[test]
    fn practice_gone_draft_banner_shows_on_the_frame_the_open_file_goes() {
        let mut rig = Rig::new(Some(sample_practice()));
        rig.click("How to work");
        rig.click("Edit");
        rig.data.practice.as_mut().unwrap().items.remove(0);
        let shown = rig.frame(Vec::new());
        assert!(has(&shown, "gone from the store"), "{shown:#?}");
    }

    #[test]
    fn practice_failed_read_shows_a_banner() {
        let mut p = sample_practice();
        p.read_error = "busy: 32 local requests already in flight".to_string();
        let mut rig = Rig::new(Some(p));
        let shown = rig.settle();
        assert!(
            has(&shown, "may be out of date") && has(&shown, "busy: 32 local"),
            "{shown:#?}"
        );
    }

    #[test]
    fn practice_read_only_wall_offers_no_edit() {
        let mut p = sample_practice();
        p.editable = false;
        let mut rig = Rig::new(Some(p));
        assert!(has(&rig.settle(), "read-only here"));
        rig.click("How to work");
        let shown = rig.settle();
        assert!(!shown.iter().any(|(s, _)| s == "Edit"), "{shown:#?}");
        assert!(has(&shown, "Propose a change"));
        rig.click("Propose a change");
        rig.state.practice.propose = Some(("shorter".to_string(), "too long".to_string()));
        rig.click("Propose");
        assert_eq!(
            argv(&rig.verbs[0]),
            [
                "wall.practice.propose",
                "rules/10-how-to-work.md",
                "--why",
                "too long",
                "--base",
                "blob-rules/10-how-to-work.md",
                "--",
                "shorter",
            ]
        );
    }
}
