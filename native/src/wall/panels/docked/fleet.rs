//! Docked/floating Fleet panel (`Tasks`, `Decisions`, `Sessions`, `Friction`, `History`, `Data`,
//! `Usage`) driven by plain-data snapshots built in `wall_core::fleet` and projected by
//! `wall::agents` (never borrowing `agent_manager_core::Model` into egui).
//!
//! Stateless draw contract: `show(ctx, state, input, out) -> bool` reads `FleetPanelInput`, keeps
//! view-only filter/draft/confirm state in `FleetPanelState`, and emits first-class `wall.*`
//! verbs (`wall.fleet.*`, `wall.task.*`, `wall.decision.answer`, `wall.friction.resolve`).

use std::collections::{BTreeMap, BTreeSet};

use wall_core::dock::{PanelKind, DOCK_WIDTHS};
use wall_core::fleet::{
    FleetDataLine, FleetDecision, FleetDecisionDetail, FleetPanelData, FleetTab, FleetTask,
    FleetTaskDetail, FleetUsageLevel, FleetUsageLine, FleetWork, OfferState,
};
use wall_core::input::Platform;
use wall_core::store::{FleetPanelPlacement, PanelSide};

use super::super::resize::{self, ResizeSpec, ResizeState};
use super::{
    dock_buttons_rtl, handle_head_drag, panel_viewport_rect, resolve_panel_box, HeadDragState,
    ACTIVE_ROW_BG, AMBER, BORDER, BRIGHT, BTN_ON_BG, DESC_TEXT, ERR_RED, FIELD_BG, HEAD_BORDER,
    LABEL, MUTED, NOTICE_BG, OK_GREEN, TEXT,
};

/// Opaque `#10141c` background for the Fleet panel so terminals behind it never ghost through.
pub(crate) fn fleet_panel_bg() -> egui::Color32 {
    egui::Color32::from_rgb(16, 20, 28)
}

const AMBER_BG: egui::Color32 = egui::Color32::from_rgb(0x33, 0x26, 0x10);
const RED_BG: egui::Color32 = egui::Color32::from_rgb(0x36, 0x18, 0x1a);
const GREEN_BG: egui::Color32 = egui::Color32::from_rgb(0x14, 0x33, 0x24);
const BLUE_ACCENT: egui::Color32 = egui::Color32::from_rgb(0x74, 0xb9, 0xff);
const BAR_TRACK_BG: egui::Color32 = egui::Color32::from_rgb(0x1a, 0x20, 0x2c);

const ALL_TABS: &[FleetTab] = &[
    FleetTab::Tasks,
    FleetTab::Decisions,
    FleetTab::Sessions,
    FleetTab::Friction,
    FleetTab::History,
    FleetTab::Data,
    FleetTab::Usage,
];

/// Inline note shown when confirming a terminal-staged decision answer (`TASKS.md §5`).
pub const DECIDE_ANSWER_PERSON_NOTE: &str =
    "Decision answers require direct person proof in a clean terminal. Confirming stages the exact `agent decide answer` command in a display terminal for you to inspect and press Enter.";

/// Pending inline confirmation for destructive or terminal-staged fleet actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingConfirm {
    pub title: String,
    pub body: String,
    pub yes_label: String,
    pub verb: String,
    pub danger: bool,
}

/// Plain-data inputs read by [`show`].
#[derive(Clone, Debug)]
pub struct FleetPanelInput<'a> {
    pub placement: &'a FleetPanelPlacement,
    pub work: &'a FleetWork,
    pub data: &'a FleetPanelData,
    pub selected: Option<&'a str>,
    pub dock_rect: Option<egui::Rect>,
    pub platform: Platform,
}

/// Persistent view-only state for the Fleet panel across frames.
#[derive(Clone, Debug)]
pub struct FleetPanelState {
    pub wants_keyboard: bool,
    pub head_drag: HeadDragState,
    pub resize: ResizeState,
    pub last_rect: Option<egui::Rect>,
    pub header_drag_rect: Option<egui::Rect>,
    /// Last rendered tab button rectangles keyed by `tab.as_str()`.
    pub tab_rects: BTreeMap<&'static str, egui::Rect>,
    pub filter: String,
    pub show_closed_tasks: bool,
    pub show_answered_decisions: bool,
    pub block_reason: String,
    pub decision_option: String,
    pub decision_answer_text: String,
    pub friction_note: String,
    pub prune_days: String,
    pub collapsed_hosts: BTreeSet<String>,
    pub pending_confirm: Option<PendingConfirm>,
    last_selected_task: Option<String>,
    last_selected_decision: Option<String>,
    blurred: bool,
}

impl Default for FleetPanelState {
    fn default() -> Self {
        Self {
            wants_keyboard: false,
            head_drag: HeadDragState::default(),
            resize: ResizeState::default(),
            last_rect: None,
            header_drag_rect: None,
            tab_rects: BTreeMap::new(),
            filter: String::new(),
            show_closed_tasks: false,
            show_answered_decisions: false,
            block_reason: String::new(),
            decision_option: String::new(),
            decision_answer_text: String::new(),
            friction_note: String::new(),
            prune_days: "30".to_string(),
            collapsed_hosts: BTreeSet::new(),
            pending_confirm: None,
            last_selected_task: None,
            last_selected_decision: None,
            blurred: false,
        }
    }
}

impl FleetPanelState {
    /// Whether an inline text input in the Fleet panel currently claims keyboard events.
    pub const fn wants_keyboard(&self) -> bool {
        self.wants_keyboard
    }

    /// Release keyboard focus from any inline Fleet text input (for example when clicking the canvas).
    pub fn blur(&mut self) {
        self.blurred = true;
        self.wants_keyboard = false;
    }
}

/// Quote a single argument for a wall command line (`wall_core::commands::split_args`).
fn quote_verb_arg(raw: &str) -> String {
    if !raw.is_empty()
        && !raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn tab_label(tab: FleetTab) -> &'static str {
    match tab {
        FleetTab::Tasks => "Tasks",
        FleetTab::Decisions => "Decisions",
        FleetTab::Sessions => "Sessions",
        FleetTab::Friction => "Friction",
        FleetTab::History => "History",
        FleetTab::Data => "Data",
        FleetTab::Usage => "Usage",
    }
}

fn task_state_color(state: &str) -> egui::Color32 {
    match state {
        "in_progress" => BLUE_ACCENT,
        "review" | "green" => OK_GREEN,
        "blocked" => ERR_RED,
        "open" => AMBER,
        _ => MUTED,
    }
}

fn task_state_rank(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "in_progress" => 1,
        "review" => 2,
        "green" => 3,
        "open" => 4,
        _ => 5,
    }
}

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

    if !input.placement.open {
        state.last_rect = None;
        state.header_drag_rect = None;
        state.head_drag = HeadDragState::default();
        state.resize = ResizeState::default();
        state.pending_confirm = None;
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
    let mut any_text_focused = false;
    let do_blur = std::mem::take(&mut state.blurred);
    if do_blur {
        ctx.memory_mut(|m| m.surrender_focus(egui::Id::new("wall_fleet_filter")));
    }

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
                                    title.push_str(&input.work.tasks_host);
                                }
                                if input.work.stale {
                                    title.push_str(" · stale");
                                }
                                let title_col = if input.work.stale { AMBER } else { BRIGHT };
                                let galley = ui.painter().layout_no_wrap(
                                    title,
                                    egui::FontId::monospace(12.0),
                                    title_col,
                                );
                                let avail = ui.available_width().max(galley.size().x + 8.0);
                                let (title_rect, title_resp) = ui.allocate_exact_size(
                                    egui::vec2(avail, 18.0),
                                    if side == PanelSide::Float {
                                        egui::Sense::drag()
                                    } else {
                                        egui::Sense::hover()
                                    },
                                );
                                ui.painter().galley(
                                    egui::pos2(
                                        title_rect.left(),
                                        title_rect.center().y - galley.size().y * 0.5,
                                    ),
                                    galley,
                                    title_col,
                                );
                                state.header_drag_rect = Some(title_rect);
                                handle_head_drag(
                                    ui,
                                    &title_resp,
                                    side,
                                    origin,
                                    &mut state.head_drag,
                                    "wall.fleet",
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
                                        .font(egui::FontId::monospace(11.0))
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
                            let edit = egui::TextEdit::singleline(&mut state.filter)
                                .id(egui::Id::new("wall_fleet_filter"))
                                .hint_text("filter…")
                                .font(egui::FontId::monospace(11.5))
                                .desired_width((width - 140.0).max(90.0))
                                .background_color(FIELD_BG);
                            let r = ui.add(edit);
                            if r.has_focus() {
                                any_text_focused = true;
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
                                            .font(egui::FontId::monospace(11.0))
                                            .color(DESC_TEXT),
                                    );
                                }
                                FleetTab::Decisions => {
                                    ui.checkbox(
                                        &mut state.show_answered_decisions,
                                        egui::RichText::new("answered")
                                            .font(egui::FontId::monospace(11.0))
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
                    draw_banner(ui, width, &input.data.error, ERR_RED, RED_BG);
                }
                if let Some(msg) = input
                    .data
                    .last_action_output
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let is_err = msg.contains("failed:") || msg.starts_with("ERR");
                    let (fg, bg) = if is_err {
                        (ERR_RED, RED_BG)
                    } else {
                        (OK_GREEN, GREEN_BG)
                    };
                    draw_banner(ui, width, msg, fg, bg);
                }
                if let Some(confirm) = state.pending_confirm.clone() {
                    draw_confirm_box(ui, width, &confirm, &mut state.pending_confirm, out);
                }

                // ── Active tab body ──────────────────────────────────────
                let body_h = (max_height - (ui.cursor().top() - origin.y) - 6.0).max(80.0);
                egui::ScrollArea::vertical()
                    .id_salt(("wall_fleet_body", active_tab.as_str()))
                    .max_height(body_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                let inner_w = (width - 28.0).max(120.0);
                                ui.set_width(inner_w);
                                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                match active_tab {
                                    FleetTab::Tasks => {
                                        any_text_focused |=
                                            show_tasks_tab(ui, state, input, inner_w, out);
                                    }
                                    FleetTab::Decisions => {
                                        any_text_focused |=
                                            show_decisions_tab(ui, state, input, inner_w, out);
                                    }
                                    FleetTab::Sessions => {
                                        show_sessions_tab(ui, state, input, out);
                                    }
                                    FleetTab::Friction => {
                                        any_text_focused |=
                                            show_friction_tab(ui, state, input, inner_w, out);
                                    }
                                    FleetTab::History => {
                                        show_history_tab(ui, state, input);
                                    }
                                    FleetTab::Data => {
                                        any_text_focused |=
                                            show_data_tab(ui, state, input, inner_w, out);
                                    }
                                    FleetTab::Usage => {
                                        show_usage_tab(ui, state, input, inner_w);
                                    }
                                }
                            });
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

    state.wants_keyboard = any_text_focused;
    state.wants_keyboard
}

fn draw_pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), egui::FontId::monospace(10.0), fg);
    let pad = egui::vec2(10.0, 2.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + pad, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(3), bg);
        ui.painter().galley(
            egui::pos2(rect.min.x + 5.0, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
    }
}

fn small_button(ui: &mut egui::Ui, label: &str, fg: egui::Color32, bg: egui::Color32) -> bool {
    ui.add(
        egui::Button::new(
            egui::RichText::new(label)
                .font(egui::FontId::monospace(11.0))
                .color(fg),
        )
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

fn offer_button(
    ui: &mut egui::Ui,
    label: &str,
    offer: &OfferState,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(egui::FontId::monospace(11.0))
            .color(if offer.ready { fg } else { MUTED }),
    )
    .fill(if offer.ready { bg } else { NOTICE_BG })
    .stroke(egui::Stroke::new(
        1.0,
        if offer.ready { fg } else { BORDER },
    ))
    .corner_radius(egui::CornerRadius::same(4));
    let resp = ui.add_enabled(offer.ready, btn);
    let resp = if !offer.why_off.is_empty() {
        resp.on_disabled_hover_text(&offer.why_off)
            .on_hover_text(&offer.why_off)
    } else {
        resp
    };
    offer.ready && resp.clicked()
}

fn draw_banner(ui: &mut egui::Ui, width: f32, text: &str, fg: egui::Color32, bg: egui::Color32) {
    egui::Frame::NONE
        .fill(bg)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.label(
                egui::RichText::new(text)
                    .font(egui::FontId::monospace(11.0))
                    .color(fg),
            );
        });
}

fn draw_confirm_box(
    ui: &mut egui::Ui,
    width: f32,
    confirm: &PendingConfirm,
    slot: &mut Option<PendingConfirm>,
    out: &mut Vec<String>,
) {
    let (accent, bg) = if confirm.danger {
        (ERR_RED, RED_BG)
    } else {
        (AMBER, AMBER_BG)
    };
    egui::Frame::NONE
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, accent))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            ui.label(
                egui::RichText::new(&confirm.title)
                    .font(egui::FontId::monospace(11.5))
                    .strong()
                    .color(accent),
            );
            ui.label(
                egui::RichText::new(&confirm.body)
                    .font(egui::FontId::monospace(10.5))
                    .color(TEXT),
            );
            ui.horizontal(|ui| {
                if small_button(ui, &confirm.yes_label, BRIGHT, accent) {
                    out.push(confirm.verb.clone());
                    *slot = None;
                }
                if small_button(ui, "Cancel", TEXT, BTN_ON_BG) {
                    *slot = None;
                }
            });
        });
}

fn show_tasks_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
    if !input.data.tasks_error.is_empty() {
        draw_banner(ui, inner_w, &input.data.tasks_error, ERR_RED, RED_BG);
    }
    if !input.work.known && input.work.tasks.is_empty() {
        ui.label(
            egui::RichText::new("Loading tasks…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return false;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    let mut rows: Vec<&FleetTask> = input
        .work
        .tasks
        .iter()
        .filter(|t| state.show_closed_tasks || t.is_open())
        .filter(|t| {
            needle.is_empty()
                || t.id.to_ascii_lowercase().contains(&needle)
                || t.title.to_ascii_lowercase().contains(&needle)
                || t.owner.to_ascii_lowercase().contains(&needle)
                || t.state.to_ascii_lowercase().contains(&needle)
                || t.source.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    rows.sort_by(|a, b| {
        task_state_rank(&a.state)
            .cmp(&task_state_rank(&b.state))
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.id.cmp(&b.id))
    });

    if rows.is_empty() {
        ui.label(
            egui::RichText::new("No matching tasks.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return false;
    }

    let selected_id = input
        .selected
        .filter(|id| rows.iter().any(|t| t.id == *id))
        .or_else(|| rows.first().map(|t| t.id.as_str()));

    if state.last_selected_task.as_deref() != selected_id {
        state.last_selected_task = selected_id.map(str::to_string);
        state.block_reason.clear();
    }

    for task in &rows {
        let is_selected = selected_id == Some(task.id.as_str());
        let row_bg = if is_selected {
            ACTIVE_ROW_BG
        } else {
            NOTICE_BG
        };
        let resp = egui::Frame::NONE
            .fill(row_bg)
            .stroke(egui::Stroke::new(
                1.0,
                if is_selected {
                    BLUE_ACCENT
                } else {
                    HEAD_BORDER
                },
            ))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.set_width((inner_w - 16.0).max(80.0));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                    draw_pill(ui, &task.state, task_state_color(&task.state), FIELD_BG);
                    ui.label(
                        egui::RichText::new(format!("p{}", task.priority))
                            .font(egui::FontId::monospace(10.5))
                            .color(MUTED),
                    );
                    ui.label(
                        egui::RichText::new(&task.id)
                            .font(egui::FontId::monospace(11.0))
                            .strong()
                            .color(BRIGHT),
                    );
                    ui.label(
                        egui::RichText::new(&task.title)
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                    if !task.owner.is_empty() {
                        draw_pill(ui, &task.owner, BLUE_ACCENT, FIELD_BG);
                    }
                    if task.blocked_by_decision {
                        draw_pill(ui, "decision", AMBER, AMBER_BG);
                    }
                });
            })
            .response
            .interact(egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            state.pending_confirm = None;
            out.push(format!("wall.fleet.open tasks {}", task.id));
        }
    }

    if let Some(sel_id) = selected_id {
        if let Some(task) = rows.iter().find(|t| t.id == sel_id) {
            ui.add_space(6.0);
            focused |= show_task_detail_card(
                ui,
                state,
                task,
                input.data.task_details.get(sel_id),
                &input.work.decisions,
                inner_w,
                out,
            );
        }
    }
    focused
}

fn show_task_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    task: &FleetTask,
    detail: Option<&FleetTaskDetail>,
    decisions: &[FleetDecision],
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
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
                egui::RichText::new(format!("{} · {}", task.id, task.title))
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
                    egui::RichText::new(format!("blocked: {}", task.blocked_reason))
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
                        offers.cancel_confirm.clone()
                    } else {
                        format!("Cancel task {}? This closes it.", task.id)
                    };
                    state.pending_confirm = Some(PendingConfirm {
                        title: format!("Cancel {}", task.id),
                        body,
                        yes_label: "Cancel task".to_string(),
                        verb: format!("wall.task.update {} --state cancelled", task.id),
                        danger: true,
                    });
                }
            });

            if task.is_open() && task.state != "blocked" {
                ui.horizontal(|ui| {
                    let edit = egui::TextEdit::singleline(&mut state.block_reason)
                        .hint_text("block reason…")
                        .font(egui::FontId::monospace(11.0))
                        .desired_width((inner_w - 110.0).max(80.0))
                        .background_color(FIELD_BG);
                    if ui.add(edit).has_focus() {
                        focused = true;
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
                        out.push(format!("wall.task.update {} --block --note {q}", task.id));
                        state.block_reason.clear();
                    }
                });
            }

            if let Some(d) = detail {
                if !d.body.is_empty() {
                    ui.label(
                        egui::RichText::new(&d.body)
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
                            egui::RichText::new(format!("  {summary}"))
                                .font(egui::FontId::monospace(10.5))
                                .color(LABEL),
                        );
                    }
                }
                if !d.deps.is_empty() {
                    ui.label(
                        egui::RichText::new(format!("deps: {}", d.deps.join(", ")))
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
                                n.created_at, n.author, n.body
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
                                a.kind, a.ref_value, a.host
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

fn show_decisions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
    if !input.data.decisions_error.is_empty() {
        draw_banner(ui, inner_w, &input.data.decisions_error, ERR_RED, RED_BG);
    }
    if !input.work.known && input.work.decisions.is_empty() {
        ui.label(
            egui::RichText::new("Loading decisions…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return false;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    let mut rows: Vec<&FleetDecision> = input
        .work
        .decisions
        .iter()
        .filter(|d| state.show_answered_decisions || d.is_open())
        .filter(|d| {
            needle.is_empty()
                || d.id.to_ascii_lowercase().contains(&needle)
                || d.question.to_ascii_lowercase().contains(&needle)
                || d.item_id.to_ascii_lowercase().contains(&needle)
                || d.kind.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    rows.sort_by(|a, b| {
        let a_open = u8::from(!a.is_open());
        let b_open = u8::from(!b.is_open());
        a_open
            .cmp(&b_open)
            .then_with(|| b.blocking.cmp(&a.blocking))
            .then_with(|| a.id.cmp(&b.id))
    });

    if rows.is_empty() {
        ui.label(
            egui::RichText::new("No matching decisions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return false;
    }

    let selected_id = input
        .selected
        .filter(|id| rows.iter().any(|d| d.id == *id))
        .or_else(|| rows.first().map(|d| d.id.as_str()));

    if state.last_selected_decision.as_deref() != selected_id {
        state.last_selected_decision = selected_id.map(str::to_string);
        state.decision_option.clear();
        state.decision_answer_text.clear();
    }

    for dec in &rows {
        let is_selected = selected_id == Some(dec.id.as_str());
        let row_bg = if is_selected {
            ACTIVE_ROW_BG
        } else {
            NOTICE_BG
        };
        let status_col = if dec.is_open() { AMBER } else { OK_GREEN };
        let resp = egui::Frame::NONE
            .fill(row_bg)
            .stroke(egui::Stroke::new(
                1.0,
                if is_selected { AMBER } else { HEAD_BORDER },
            ))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.set_width((inner_w - 16.0).max(80.0));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                    draw_pill(ui, &dec.status, status_col, FIELD_BG);
                    if dec.blocking {
                        draw_pill(ui, "blocking", ERR_RED, RED_BG);
                    }
                    if !dec.kind.is_empty() {
                        draw_pill(ui, &dec.kind, DESC_TEXT, FIELD_BG);
                    }
                    ui.label(
                        egui::RichText::new(&dec.id)
                            .font(egui::FontId::monospace(11.0))
                            .strong()
                            .color(BRIGHT),
                    );
                    ui.label(
                        egui::RichText::new(&dec.question)
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                });
            })
            .response
            .interact(egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            state.pending_confirm = None;
            out.push(format!("wall.fleet.open decisions {}", dec.id));
        }
    }

    if let Some(sel_id) = selected_id {
        if let Some(dec) = rows.iter().find(|d| d.id == sel_id) {
            ui.add_space(6.0);
            focused |= show_decision_detail_card(
                ui,
                state,
                dec,
                input.data.decision_details.get(sel_id),
                inner_w,
                out,
            );
        }
    }
    focused
}

fn show_decision_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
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
                egui::RichText::new(format!("{} · {}", dec.id, dec.question))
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
                        egui::RichText::new(format!("recommended: {}", d.recommendation))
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
                                opt.label.clone()
                            } else {
                                format!("{} — {}", opt.label, opt.detail)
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
                                    egui::RichText::new(format!("option: {}", d.chosen_option))
                                        .font(egui::FontId::monospace(10.5))
                                        .color(OK_GREEN),
                                );
                            }
                            if !d.answer_verbatim.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("answer: {}", d.answer_verbatim))
                                        .font(egui::FontId::monospace(11.0))
                                        .color(BRIGHT),
                                );
                            }
                            let mut meta_parts = Vec::new();
                            if !d.answered_by.is_empty() {
                                meta_parts.push(format!("by {}", d.answered_by));
                            }
                            if !d.answered_host.is_empty() {
                                meta_parts.push(format!("on {}", d.answered_host));
                            }
                            if !d.answered_at.is_empty() {
                                meta_parts.push(format!("at {}", d.answered_at));
                            }
                            if !d.relayed_from_host.is_empty() {
                                meta_parts.push(format!("relayed from {}", d.relayed_from_host));
                            }
                            if !d.relayed_msg_ref.is_empty() {
                                meta_parts.push(format!("msg {}", d.relayed_msg_ref));
                            }
                            if !d.relayed_msg_at.is_empty() {
                                meta_parts.push(format!("msg_at {}", d.relayed_msg_at));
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
                                n.created_at, n.author, n.body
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
                let edit = egui::TextEdit::singleline(&mut state.decision_answer_text)
                    .hint_text("verbatim answer text…")
                    .font(egui::FontId::monospace(11.0))
                    .desired_width((inner_w - 30.0).max(80.0))
                    .background_color(FIELD_BG);
                if ui.add(edit).has_focus() {
                    focused = true;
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
                    let verb = if opt.is_empty() {
                        format!("wall.decision.answer {} {}", dec.id, quote_verb_arg(text))
                    } else {
                        format!(
                            "wall.decision.answer {} --option {} {}",
                            dec.id,
                            quote_verb_arg(opt),
                            quote_verb_arg(text)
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
                        title: format!("Stage answer for {}", dec.id),
                        body: format!("{DECIDE_ANSWER_PERSON_NOTE}\n\n{cli_preview}"),
                        yes_label: "Stage in terminal".to_string(),
                        verb,
                        danger: false,
                    });
                }
            }
        });
    focused
}

fn show_sessions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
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
    let needle = state.filter.trim().to_ascii_lowercase();
    let rows: Vec<_> = input
        .data
        .sessions
        .iter()
        .filter(|s| {
            needle.is_empty()
                || s.session_id.to_ascii_lowercase().contains(&needle)
                || s.host.to_ascii_lowercase().contains(&needle)
                || s.agent.to_ascii_lowercase().contains(&needle)
                || s.project.to_ascii_lowercase().contains(&needle)
                || s.title.to_ascii_lowercase().contains(&needle)
                || s.harness.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    if rows.is_empty() {
        ui.label(
            egui::RichText::new("No matching sessions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    for s in rows {
        let key = s.key();
        egui::Frame::NONE
            .fill(NOTICE_BG)
            .stroke(egui::Stroke::new(1.0, HEAD_BORDER))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                    draw_pill(ui, &s.harness, BLUE_ACCENT, FIELD_BG);
                    draw_pill(
                        ui,
                        if s.state.is_empty() { "—" } else { &s.state },
                        if s.state == "live" { OK_GREEN } else { MUTED },
                        FIELD_BG,
                    );
                    if !s.host.is_empty() {
                        draw_pill(ui, &s.host, DESC_TEXT, FIELD_BG);
                    }
                    if !s.agent.is_empty() {
                        ui.label(
                            egui::RichText::new(&s.agent)
                                .font(egui::FontId::monospace(11.0))
                                .strong()
                                .color(BRIGHT),
                        );
                    }
                    let summary = if !s.title.is_empty() {
                        &s.title
                    } else if !s.project.is_empty() {
                        &s.project
                    } else {
                        &s.session_id
                    };
                    ui.label(
                        egui::RichText::new(summary)
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                    if !s.tokens_display.is_empty() {
                        draw_pill(ui, &s.tokens_display, MUTED, FIELD_BG);
                    }
                    if !s.size_display.is_empty() {
                        draw_pill(ui, &s.size_display, MUTED, FIELD_BG);
                    }
                    if !s.age.is_empty() {
                        draw_pill(ui, &s.age, MUTED, FIELD_BG);
                    }
                    if s.stale {
                        draw_pill(ui, "stale", AMBER, AMBER_BG);
                    }
                    if s.untracked {
                        draw_pill(ui, "untracked", AMBER, AMBER_BG);
                    }
                    if s.local && !s.session_id.is_empty() {
                        if s.untracked {
                            if small_button(ui, "Track", OK_GREEN, GREEN_BG) {
                                out.push(format!("wall.fleet.track {}", quote_verb_arg(&key)));
                            }
                        } else if small_button(ui, "Untrack", AMBER, AMBER_BG) {
                            state.pending_confirm = Some(PendingConfirm {
                                title: format!("Untrack session {key}"),
                                body: "Remove this session from tracked agent records (the transcript file on disk is kept).".to_string(),
                                yes_label: "Untrack".to_string(),
                                verb: format!("wall.fleet.untrack {}", quote_verb_arg(&key)),
                                danger: false,
                            });
                        }
                    }
                });
            });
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

fn show_friction_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
    if !input.data.is_tab_loaded(FleetTab::Friction) && input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("Loading friction…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return false;
    }
    let needle = state.filter.trim().to_ascii_lowercase();

    // Inline resolve note box for local open friction rows.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("resolve note:")
                .font(egui::FontId::monospace(10.5))
                .color(DESC_TEXT),
        );
        let edit = egui::TextEdit::singleline(&mut state.friction_note)
            .hint_text("how it was fixed…")
            .font(egui::FontId::monospace(11.0))
            .desired_width((inner_w - 110.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = true;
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

    for host in &input.data.friction {
        let is_local = host.local;
        ui.label(
            egui::RichText::new(if is_local {
                format!("{} (local)", host.host)
            } else {
                host.host.clone()
            })
            .font(egui::FontId::monospace(11.5))
            .strong()
            .color(BRIGHT),
        );
        if !host.error.is_empty() {
            draw_banner(ui, inner_w, &host.error, ERR_RED, RED_BG);
        }
        let mut rows: Vec<_> = host
            .entries
            .iter()
            .filter(|r| {
                needle.is_empty()
                    || r.summary.to_ascii_lowercase().contains(&needle)
                    || r.kind.to_ascii_lowercase().contains(&needle)
                    || r.id.to_string().contains(&needle)
            })
            .collect();
        rows.sort_by_key(|r| (u8::from(!r.is_open()), std::cmp::Reverse(r.votes), r.id));

        for r in rows {
            egui::Frame::NONE
                .fill(NOTICE_BG)
                .stroke(egui::Stroke::new(1.0, HEAD_BORDER))
                .corner_radius(egui::CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                        draw_pill(
                            ui,
                            &format!("#{}", r.id),
                            if r.is_open() { AMBER } else { MUTED },
                            FIELD_BG,
                        );
                        draw_pill(ui, &r.kind, DESC_TEXT, FIELD_BG);
                        draw_pill(ui, &format!("+{}", r.votes), BLUE_ACCENT, FIELD_BG);
                        ui.label(
                            egui::RichText::new(&r.summary)
                                .font(egui::FontId::monospace(11.0))
                                .color(if r.is_open() { TEXT } else { MUTED }),
                        );
                        if !r.links.is_empty() {
                            draw_pill(
                                ui,
                                &format!("links: {}", r.links.join(",")),
                                MUTED,
                                FIELD_BG,
                            );
                        }
                        if !r.resolution.is_empty() {
                            draw_pill(ui, &r.resolution, OK_GREEN, GREEN_BG);
                        }
                        if is_local && r.is_open() {
                            let note = state.friction_note.trim();
                            let can_resolve = !note.is_empty();
                            let resp = ui.add_enabled(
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
                                let verb = format!(
                                    "wall.friction.resolve {} {}",
                                    r.id,
                                    quote_verb_arg(note)
                                );
                                if !r.links.is_empty() {
                                    state.pending_confirm = Some(PendingConfirm {
                                        title: format!("Resolve #{} (linked across hosts)", r.id),
                                        body: format!(
                                            "Linked records: {}. Resolving locally with note: {note}",
                                            r.links.join(", ")
                                        ),
                                        yes_label: "Resolve".to_string(),
                                        verb,
                                        danger: false,
                                    });
                                } else {
                                    out.push(verb);
                                    state.friction_note.clear();
                                }
                            }
                        }
                    });
                });
        }
    }
    focused
}

fn show_history_tab(ui: &mut egui::Ui, state: &FleetPanelState, input: &FleetPanelInput<'_>) {
    if !input.data.is_tab_loaded(FleetTab::History) && input.data.history.is_empty() {
        ui.label(
            egui::RichText::new("Loading command history…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    let needle = state.filter.trim().to_ascii_lowercase();
    let rows: Vec<_> = input
        .data
        .history
        .iter()
        .filter(|h| {
            needle.is_empty()
                || h.command_line.to_ascii_lowercase().contains(&needle)
                || h.host.to_ascii_lowercase().contains(&needle)
                || h.agent.to_ascii_lowercase().contains(&needle)
                || h.error.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    if rows.is_empty() {
        ui.label(
            egui::RichText::new("No command history.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    for h in rows {
        let code_col = if h.exit_code == 0 { OK_GREEN } else { ERR_RED };
        egui::Frame::NONE
            .fill(NOTICE_BG)
            .stroke(egui::Stroke::new(1.0, HEAD_BORDER))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                    if !h.age.is_empty() {
                        draw_pill(ui, &h.age, MUTED, FIELD_BG);
                    }
                    if !h.host.is_empty() {
                        draw_pill(ui, &h.host, DESC_TEXT, FIELD_BG);
                    }
                    if !h.agent.is_empty() {
                        draw_pill(ui, &h.agent, BLUE_ACCENT, FIELD_BG);
                    }
                    draw_pill(ui, &format!("exit {}", h.exit_code), code_col, FIELD_BG);
                    if !h.duration.is_empty() {
                        draw_pill(ui, &h.duration, MUTED, FIELD_BG);
                    }
                    ui.label(
                        egui::RichText::new(&h.command_line)
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                    if !h.error.is_empty() {
                        ui.label(
                            egui::RichText::new(&h.error)
                                .font(egui::FontId::monospace(10.5))
                                .color(ERR_RED),
                        );
                    }
                });
            });
    }
}

fn show_data_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    out: &mut Vec<String>,
) -> bool {
    let mut focused = false;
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
        let edit = egui::TextEdit::singleline(&mut state.prune_days)
            .font(egui::FontId::monospace(11.0))
            .desired_width(44.0)
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = true;
        }
        let days = state.prune_days.trim().parse::<u32>().ok().filter(|&d| d > 0);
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
                state.pending_confirm = Some(PendingConfirm {
                    title: format!("Prune old fleet data (> {d} days)"),
                    body: format!("Delete ended session logs and old records older than {d} days on this host?"),
                    yes_label: "Prune".to_string(),
                    verb: format!("wall.fleet.prune {d}"),
                    danger: true,
                });
            }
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
    for line in &input.data.data {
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
                ui.horizontal_wrapped(|ui| {
                    if small_button(ui, &format!("{arrow} {name}{suffix}"), fg, BTN_ON_BG) {
                        if collapsed {
                            state.collapsed_hosts.remove(&key);
                        } else {
                            state.collapsed_hosts.insert(key);
                        }
                    }
                    if !note.is_empty() {
                        ui.label(
                            egui::RichText::new(note)
                                .font(egui::FontId::monospace(10.5))
                                .color(DESC_TEXT),
                        );
                    }
                });
            }
            FleetDataLine::Heading { title, summary } => {
                if current_collapsed {
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(title)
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
                                egui::RichText::new(name)
                                    .font(egui::FontId::monospace(11.0))
                                    .color(if *top { BRIGHT } else { TEXT }),
                            );
                            if !value.is_empty() {
                                draw_pill(ui, value, BLUE_ACCENT, FIELD_BG);
                            }
                            if !detail.is_empty() {
                                ui.label(
                                    egui::RichText::new(detail)
                                        .font(egui::FontId::monospace(10.0))
                                        .color(DESC_TEXT),
                                );
                            }
                        });
                        if let Some(frac) = share {
                            draw_progress_bar(ui, (inner_w - 36.0).max(60.0), *frac, BLUE_ACCENT);
                        }
                    });
                });
            }
            FleetDataLine::Note { text } => {
                if current_collapsed {
                    continue;
                }
                ui.label(
                    egui::RichText::new(format!("  {text}"))
                        .font(egui::FontId::monospace(10.5))
                        .color(AMBER),
                );
            }
        }
    }
    focused
}

fn show_usage_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
) {
    if !input.data.is_tab_loaded(FleetTab::Usage) && input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("Loading usage…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    if input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("No usage data reported.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    let mut current_collapsed = false;
    for line in &input.data.usage {
        match line {
            FleetUsageLine::Host {
                name,
                note,
                warn,
                reachable,
            } => {
                let key = format!("usage:{name}");
                let collapsed = state.collapsed_hosts.contains(&key);
                current_collapsed = collapsed;
                let arrow = if collapsed { "▸" } else { "▾" };
                let fg = if !*reachable {
                    ERR_RED
                } else if *warn {
                    AMBER
                } else {
                    BRIGHT
                };
                ui.horizontal_wrapped(|ui| {
                    if small_button(ui, &format!("{arrow} {name}"), fg, BTN_ON_BG) {
                        if collapsed {
                            state.collapsed_hosts.remove(&key);
                        } else {
                            state.collapsed_hosts.insert(key);
                        }
                    }
                    if !note.is_empty() {
                        ui.label(
                            egui::RichText::new(note)
                                .font(egui::FontId::monospace(10.5))
                                .color(if *warn { AMBER } else { DESC_TEXT }),
                        );
                    }
                });
            }
            FleetUsageLine::Heading { title, summary } => {
                if current_collapsed {
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(title)
                            .font(egui::FontId::monospace(11.0))
                            .strong()
                            .color(LABEL),
                    );
                    if !summary.is_empty() {
                        draw_pill(ui, summary, MUTED, FIELD_BG);
                    }
                });
            }
            FleetUsageLine::Limit {
                label,
                value,
                share,
                level,
                resets,
                resets_in,
            } => {
                if current_collapsed {
                    continue;
                }
                if !needle.is_empty() && !label.to_ascii_lowercase().contains(&needle) {
                    continue;
                }
                let bar_col = match level {
                    FleetUsageLevel::Ok => OK_GREEN,
                    FleetUsageLevel::Warn => AMBER,
                    FleetUsageLevel::Over => ERR_RED,
                };
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(label)
                                    .font(egui::FontId::monospace(11.0))
                                    .color(BRIGHT),
                            );
                            if !value.is_empty() {
                                draw_pill(ui, value, bar_col, FIELD_BG);
                            }
                            if !resets_in.is_empty() {
                                draw_pill(ui, resets_in, MUTED, FIELD_BG);
                            } else if !resets.is_empty() {
                                draw_pill(ui, resets, MUTED, FIELD_BG);
                            }
                        });
                        draw_progress_bar(ui, (inner_w - 36.0).max(60.0), *share, bar_col);
                    });
                });
            }
            FleetUsageLine::Item {
                name,
                value,
                detail,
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
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(14.0);
                    ui.label(
                        egui::RichText::new(name)
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                    if !value.is_empty() {
                        draw_pill(ui, value, BLUE_ACCENT, FIELD_BG);
                    }
                    if !detail.is_empty() {
                        ui.label(
                            egui::RichText::new(detail)
                                .font(egui::FontId::monospace(10.0))
                                .color(DESC_TEXT),
                        );
                    }
                });
            }
            FleetUsageLine::Note { text, bad } => {
                if current_collapsed {
                    continue;
                }
                ui.label(
                    egui::RichText::new(format!("  {text}"))
                        .font(egui::FontId::monospace(10.5))
                        .color(if *bad { ERR_RED } else { AMBER }),
                );
            }
        }
    }
}

fn draw_progress_bar(ui: &mut egui::Ui, width: f32, fraction: f32, color: egui::Color32) {
    let clamped = fraction.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 5.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, egui::CornerRadius::same(2), BAR_TRACK_BG);
        if clamped > 0.0 {
            let fill = egui::Rect::from_min_size(
                rect.min,
                egui::vec2((rect.width() * clamped).max(2.0), rect.height()),
            );
            p.rect_filled(fill, egui::CornerRadius::same(2), color);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use wall_core::fleet::{
        FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote, FleetDecisionOption,
        FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData, FleetSessionRow,
        FleetTask, FleetTaskArtifact, FleetTaskDetail, FleetTaskNote, FleetTaskRef,
        FleetUsageLevel, FleetUsageLine, FleetWork, OfferState, TaskOffers,
    };

    use super::ALL_TABS;

    pub(crate) fn sample_work_and_data() -> (FleetWork, FleetPanelData) {
        let work = FleetWork {
            tasks_host: "monolith1".to_string(),
            tasks: vec![
                FleetTask {
                    id: "monolith1-t8".to_string(),
                    title: "Docked Fleet panel".to_string(),
                    state: "in_progress".to_string(),
                    priority: 1,
                    owner: "wall-ui-agy@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T09:00:00Z".to_string(),
                },
                FleetTask {
                    id: "monolith1-t31".to_string(),
                    title: "Shared fleet base".to_string(),
                    state: "done".to_string(),
                    priority: 2,
                    owner: "wall-ui-agy@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T08:00:00Z".to_string(),
                },
            ],
            decisions: vec![
                FleetDecision {
                    id: "monolith1-d17".to_string(),
                    item_id: "monolith1-t8".to_string(),
                    kind: "design".to_string(),
                    blocking: true,
                    question: "Topbar badge stale rule?".to_string(),
                    status: "open".to_string(),
                },
                FleetDecision {
                    id: "monolith1-d10".to_string(),
                    item_id: "monolith1-t31".to_string(),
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
            data_local_host: "IL-Air-M2".to_string(),
            ..FleetPanelData::default()
        };
        data.task_details.insert(
            "monolith1-t8".to_string(),
            FleetTaskDetail {
                body: "Build the docked Fleet panel with 7 tabs.".to_string(),
                refs: vec![FleetTaskRef {
                    source: "glyph3d-rs".to_string(),
                    line: "wall-agy-fleet-panel".to_string(),
                    revision: "abc1234".to_string(),
                    subject: "Fleet panel".to_string(),
                    verified_on: "IL-Air-M2".to_string(),
                    published: false,
                    is_head: true,
                }],
                deps: vec!["monolith1-t31".to_string()],
                notes: vec![FleetTaskNote {
                    kind: "note".to_string(),
                    author: "m2-lead".to_string(),
                    body: "looks good".to_string(),
                    created_at: "09:01".to_string(),
                }],
                artifacts: vec![FleetTaskArtifact {
                    id: 1,
                    kind: "png".to_string(),
                    host: "IL-Air-M2".to_string(),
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
                    cancel_confirm: "Cancel monolith1-t8 permanently?".to_string(),
                },
                ..FleetTaskDetail::default()
            },
        );
        data.decision_details.insert(
            "monolith1-d17".to_string(),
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
                    host: "IL-Air-M2".to_string(),
                    body: "waiting on Ivan".to_string(),
                    created_at: "08:40".to_string(),
                }],
                ..FleetDecisionDetail::default()
            },
        );
        data.decision_details.insert(
            "monolith1-d10".to_string(),
            FleetDecisionDetail {
                needs: "person".to_string(),
                proof_kind: "relayed".to_string(),
                answer_kind: "verbatim".to_string(),
                answer_verbatim: "Always show provenance".to_string(),
                chosen_option: "A".to_string(),
                answered_by: "ivan".to_string(),
                answered_host: "monolith1".to_string(),
                answered_at: "2026-12-04T20:00:00Z".to_string(),
                relayed_from_host: "monolith1".to_string(),
                relayed_msg_ref: "msg-42".to_string(),
                relayed_msg_at: "2026-12-04T19:59:00Z".to_string(),
                recorded_after_fact: true,
                ..FleetDecisionDetail::default()
            },
        );
        data.sessions.push(FleetSessionRow {
            host: "IL-Air-M2".to_string(),
            local: true,
            session_id: "sess-1".to_string(),
            harness: "agy".to_string(),
            state: "live".to_string(),
            agent: "wall-ui-agy".to_string(),
            project: "glyph3d-rs".to_string(),
            title: "Fleet panel".to_string(),
            tokens_display: "42k".to_string(),
            size_display: "1.2 MB".to_string(),
            age: "3m".to_string(),
            ..FleetSessionRow::default()
        });
        data.friction.push(FleetFrictionHost {
            host: "IL-Air-M2".to_string(),
            local: true,
            reachable: true,
            error: String::new(),
            entries: vec![FleetFrictionRow {
                id: 14,
                kind: "bug".to_string(),
                status: "open".to_string(),
                summary: "Reap finished reads race".to_string(),
                votes: 3,
                links: vec!["14@monolith1".to_string()],
                ..FleetFrictionRow::default()
            }],
        });
        data.history.push(FleetHistoryRow {
            host: "IL-Air-M2".to_string(),
            at: "2026-12-05T09:00:00Z".to_string(),
            age: "1m".to_string(),
            agent: "wall-ui-agy".to_string(),
            command_line: "agent task update monolith1-t31 --state review".to_string(),
            exit_code: 0,
            duration: "48ms".to_string(),
            error: String::new(),
        });
        data.data = vec![
            FleetDataLine::Host {
                name: "IL-Air-M2".to_string(),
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
                name: "IL-Air-M2".to_string(),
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
mod tests {
    use super::test_fixtures::sample_work_and_data;
    use super::*;

    fn make_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());
        ctx
    }

    fn raw_viewport(w: f32, h: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w, h),
            )),
            ..egui::RawInput::default()
        }
    }

    fn run_headless(
        ctx: &egui::Context,
        raw: egui::RawInput,
        mut f: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let mut out = ctx.run_ui(raw, |ui| f(ui.ctx()));
        out.textures_delta.clear();
        out
    }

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
        let mut press = raw_viewport(1280.0, 800.0);
        press.events = vec![
            egui::Event::PointerMoved(dec_pos),
            egui::Event::PointerButton {
                pos: dec_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = run_headless(&ctx, press, |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let mut release = raw_viewport(1280.0, 800.0);
        release.events = vec![egui::Event::PointerButton {
            pos: dec_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let _ = run_headless(&ctx, release, |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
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

    #[test]
    fn decision_provenance_always_rendered_and_destructive_or_staged_actions_require_confirm() {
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

        // 2. Open decision: select `monolith1-d17`, fill option + verbatim answer, then click
        //    "Stage answer" -> opens PendingConfirm with person-proof note (no verb emitted yet).
        let open_input = FleetPanelInput {
            selected: Some("monolith1-d17"),
            ..input
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        state.decision_option = "A".to_string();
        state.decision_answer_text = "Option A stands".to_string();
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
        for pressed in [true, false] {
            let mut raw = raw_viewport(1280.0, 820.0);
            raw.events = vec![
                egui::Event::PointerMoved(stage_pos),
                egui::Event::PointerButton {
                    pos: stage_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = run_headless(&ctx, raw, |ctx| {
                let _ = show(ctx, &mut state, &open_input, &mut verbs);
            });
        }
        assert!(
            verbs.is_empty(),
            "Stage answer must confirm before emitting verb: {verbs:?}"
        );
        let confirm = state
            .pending_confirm
            .as_ref()
            .expect("Stage answer must open PendingConfirm");
        assert!(confirm.body.contains(DECIDE_ANSWER_PERSON_NOTE));
        assert!(confirm
            .body
            .contains("agent decide answer --option=A -- monolith1-d17"));
        assert_eq!(
            confirm.verb,
            "wall.decision.answer monolith1-d17 --option A \"Option A stands\""
        );
    }
}
