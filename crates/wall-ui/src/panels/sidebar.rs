//! Native `egui` sidebar panel (`wall/Panel.jsx` + `wall/holdPress.js`),
//! backed by [`wall_core::sidebar`] and [`wall_core::dock`].
//!
//! Contract (`out/wall-port/briefs/P-panels.md`):
//! `pub fn show(ctx: &egui::Context, state: &mut SidebarState, input: &SidebarInput, out: &mut Vec<String>)`
//!
//! - Draws ONE list (2026-11-27; `wall/Sidebar.jsx` drew the terminals and
//!   then the agents): every terminal on the wall and every live agent, an
//!   agent that a terminal shows drawn in that terminal's row. A row carries
//!   its group's chip, a status dot when it has an agent (filled when the
//!   agent is on the wall, a ring when it is not: a click attaches it), the
//!   agent's status, and on hover the terminal's tools and the agent's
//!   details. Hidden terminals are dimmed and marked `"hidden"`.
//! - The header's `group | host` switch (`wall.sidebar mode group|host`)
//!   sections the list: by group (each foldable, with column `−`/`+`,
//!   `tile`/`free` toggle and ungroup tools, then `no group`), or by host.
//!   Every rule about what is listed where is [`wall_core::sidebar::build_sidebar`]'s;
//!   this module draws its rows.
//! - Docks on the left or right viewport edge (using `input.dock_rect` from
//!   [`wall_core::dock::dock_layout`]) or floats freely with draggable header
//!   persistence (`wall.sidebar float x y`).
//! - Is as wide as its edge was dragged ([`super::resize`]): `wall.sidebar
//!   width` docked, `wall.sidebar size` floating; a name is cut only when the
//!   panel is too narrow for it.
//! - A right-click on a row opens its menu (2026-11-27): a terminal's is the
//!   terminal's own, as a right-click on it gives on the canvas (and what
//!   still applies, for a hidden one); an agent's with no terminal offers to
//!   attach it. The row sends `wall.menu row <id> <x> <y>` or `wall.menu
//!   agent <name> <x> <y>`; the menu is the wall's ([`super::context_menu`]).
//! - Never steals keyboard focus from the focused terminal (`wants_keyboard` is
//!   always `false`).

mod logic;
mod rows;
mod state;
mod widgets;

pub(crate) use state::PANEL_BG;
pub use state::{sidebar_dock_rect, SidebarInput, SidebarState};

use wall_core::chord::chord_label;
use wall_core::dock::{DockSide, PanelKind};
use wall_core::sidebar::SidebarRow;

use super::resize::{self, ResizeSpec};
use super::{
    clamp_float_pos, dock_buttons, handle_head_drag, safe_viewport_rect, HeadDragSpec,
    HeadDragState,
};
use logic::{report_token, ROW_H, SECTION_GAP, SIDEBAR_AREA_ID};
use rows::{draw_entry_row, draw_group_row, draw_section_row};
use state::{fallback_dock_rect, FG_DIM, FG_STALE};
use widgets::draw_mode_toggle;

/// Draw the sidebar panel if `state.open` is true, appending any triggered
/// `wall.*` verb lines into `out`.
pub fn show(
    ctx: &egui::Context,
    state: &mut SidebarState,
    input: &SidebarInput,
    out: &mut Vec<String>,
) {
    state.wants_keyboard = false;
    state.group_fold_rects.clear();
    state.term_row_rects.clear();
    state.agent_row_rects.clear();
    state.agent_offer_rects.clear();
    state.rows_drawn.clear();
    state.stale_drawn = None;
    state.stale_rows_dimmed = 0;
    state.mode_btn_rects = [None; 2];
    if !state.open {
        state.head_drag = HeadDragState::default();
        state.hold_close = None;
        state.hold_close_latched = false;
        state.last_rect = None;
        state.header_drag_rect = None;
        state.dock_btn_rects = [None; 4];
        state.resize.reset();
        return;
    }

    let viewport = safe_viewport_rect(ctx);
    let limits = PanelKind::Sidebar.limits();
    let is_float = state.side == DockSide::Float;

    let (pos, panel_w, outer_panel_w, fixed_h, max_h) = if is_float {
        let outer_w = resize::float_width(
            &state.resize,
            &state.size,
            limits.float_default_width as f32,
            viewport,
        );
        // A drag on an edge pins the panel where the drag has it.
        if let Some(origin) = resize::float_origin(&state.resize) {
            state.float_pos = origin;
        } else if let Some(at) = state.head_drag.drag_at {
            state.float_pos = at;
        }
        let held_h = resize::float_height(&state.resize, &state.size, viewport);
        let clamped = clamp_float_pos(state.float_pos, outer_w, viewport);
        state.float_pos = clamped;
        // The floating panel's 1 px border is outside what it holds: the
        // size is the box with it.
        let rim = 2.0 * resize::FLOAT_RIM_PX;
        // Its bottom edge stays in the window, wherever it was put.
        let room = resize::room_below(clamped.y, viewport);
        let held_h = held_h.map(|h| h.min(room));
        (
            clamped,
            outer_w - rim,
            outer_w,
            held_h.map(|h| h - rim),
            held_h.map_or(((viewport.height() - 120.0).max(96.0)).min(room), |h| {
                h - rim
            }),
        )
    } else {
        let r = input
            .dock_rect
            .unwrap_or_else(|| fallback_dock_rect(viewport, state.side));
        let w = r.width().max(120.0_f32.min(viewport.width()));
        (
            r.min,
            w,
            w,
            Some(r.height().max(48.0)),
            r.height().max(48.0),
        )
    };

    egui::Area::new(egui::Id::new(SIDEBAR_AREA_ID))
        .order(super::layer::CHROME)
        .fixed_pos(pos)
        .fade_in(false)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ui.ctx().request_discard("wall_sidebar initial sizing");
            }
            let corner = if is_float {
                egui::CornerRadius::same(7)
            } else {
                egui::CornerRadius::ZERO
            };
            let stroke = if is_float {
                egui::Stroke::new(1.0, egui::Color32::from_rgb(0x2a, 0x30, 0x3c))
            } else {
                egui::Stroke::NONE
            };
            let shadow = if is_float {
                egui::Shadow {
                    offset: [0, 8],
                    blur: 28,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(115),
                }
            } else {
                egui::Shadow::NONE
            };

            let frame_resp = egui::Frame::NONE
                .fill(PANEL_BG)
                .stroke(stroke)
                .corner_radius(corner)
                .shadow(shadow)
                .show(ui, |ui| {
                    ui.set_width(panel_w);
                    ui.set_max_width(panel_w);
                    if let Some(h) = fixed_h {
                        ui.set_min_height(h);
                        ui.set_max_height(h);
                    } else {
                        ui.set_max_height(max_h);
                    }
                    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

                    // Header bar (`Sidebar.jsx:141-144` + `useHeadDrag` in `Panel.jsx:48-68`).
                    let head_h = 30.0;
                    let (head_rect, _) =
                        ui.allocate_exact_size(egui::vec2(panel_w, head_h), egui::Sense::hover());
                    let dock_btns_w = 4.0 * 19.0 + 6.0;
                    let drag_rect = egui::Rect::from_min_max(
                        head_rect.min,
                        egui::pos2(
                            (head_rect.right() - dock_btns_w).max(head_rect.left() + 16.0),
                            head_rect.bottom(),
                        ),
                    );
                    state.header_drag_rect = Some(drag_rect);
                    let drag_resp = ui.interact(
                        drag_rect,
                        ui.make_persistent_id("wall_sidebar_head_drag"),
                        if is_float {
                            egui::Sense::drag()
                        } else {
                            egui::Sense::hover()
                        },
                    );
                    if let Some(final_pos) = handle_head_drag(
                        ui,
                        &drag_resp,
                        &HeadDragSpec {
                            is_float,
                            origin: pos,
                            panel_w: outer_panel_w,
                            viewport,
                            verb: "wall.sidebar",
                        },
                        &mut state.head_drag,
                        out,
                    ) {
                        state.float_pos = final_pos;
                    } else if let Some(at) = state.head_drag.drag_at {
                        state.float_pos = at;
                    }

                    // Right to left: the dock buttons, the mode switch, and
                    // the title in what is left.
                    let strip_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            head_rect.right() - 6.0 - (4.0 * 18.0 + 6.0),
                            head_rect.center().y - 9.0,
                        ),
                        egui::vec2(4.0 * 18.0 + 6.0, 18.0),
                    );
                    for idx in 0..4 {
                        let x0 = strip_rect.left() + idx as f32 * 20.0;
                        state.dock_btn_rects[idx] = Some(egui::Rect::from_min_size(
                            egui::pos2(x0, strip_rect.top()),
                            egui::vec2(18.0, 18.0),
                        ));
                    }
                    let mut strip_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(strip_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    strip_ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                    let close_tip =
                        format!("close ({})", chord_label(input.platform, &["B"], false));
                    dock_buttons(
                        &mut strip_ui,
                        "wall.sidebar",
                        &mut state.side,
                        &mut state.open,
                        &close_tip,
                        out,
                    );

                    let toggle_left = draw_mode_toggle(
                        ui,
                        strip_rect.left() - 6.0,
                        head_rect.center().y,
                        input.model.mode,
                        state,
                        out,
                    );
                    // The title is drawn whole or not at all: the switch
                    // and the dock buttons are what the header is for.
                    let title_left = head_rect.left() + 10.0;
                    let title_color = egui::Color32::from_rgb(0x7c, 0x85, 0x96);
                    let title = ui.painter().layout_no_wrap(
                        "terminals".to_string(),
                        egui::FontId::proportional(12.5),
                        title_color,
                    );
                    state.title_shown = title_left + title.size().x + 4.0 <= toggle_left;
                    if state.title_shown {
                        ui.painter().galley(
                            egui::pos2(title_left, head_rect.center().y - title.size().y * 0.5),
                            title,
                            title_color,
                        );
                    }

                    // Header bottom divider (`1px solid #1e2430`).
                    let (div_rect, _) =
                        ui.allocate_exact_size(egui::vec2(panel_w, 1.0), egui::Sense::hover());
                    ui.painter().rect_filled(
                        div_rect,
                        egui::CornerRadius::ZERO,
                        egui::Color32::from_rgb(0x1e, 0x24, 0x30),
                    );

                    // Scrollable body: the one list.
                    let body_max_h = (max_h - head_h - 1.0).max(40.0);
                    egui::ScrollArea::vertical()
                        .id_salt("wall_sidebar_body")
                        .max_height(body_max_h)
                        .auto_shrink([false, fixed_h.is_none()])
                        .show(ui, |ui| {
                            ui.set_width(panel_w);
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                            ui.add_space(4.0);

                            if input.model.terminals_empty {
                                let (empty_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(panel_w, ROW_H),
                                    egui::Sense::hover(),
                                );
                                ui.painter().text(
                                    egui::pos2(empty_rect.left() + 10.0, empty_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    "no terminals",
                                    egui::FontId::proportional(12.5),
                                    FG_DIM,
                                );
                            }

                            // The fleet feed is down: say when the agents
                            // below were last seen, before any of them.
                            let agents_stale = input.model.agents_stale.is_some();
                            if let Some(stale) = &input.model.agents_stale {
                                let (srect, sresp) = ui.allocate_exact_size(
                                    egui::vec2(panel_w, ROW_H),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_stroke(
                                    egui::pos2(srect.left() + 12.0, srect.center().y),
                                    3.0,
                                    egui::Stroke::new(1.3, FG_STALE),
                                );
                                ui.painter().text(
                                    egui::pos2(srect.left() + 22.0, srect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    &stale.text,
                                    egui::FontId::proportional(12.0),
                                    FG_STALE,
                                );
                                let hover = match &stale.reason {
                                    Some(reason) => format!(
                                        "the agents feed is down, so the agents below are as they were then\n{reason}"
                                    ),
                                    None => "the agents feed is down, so the agents below are as they were then".to_string(),
                                };
                                let _ = sresp.on_hover_text(hover);
                                state.stale_drawn = Some(stale.text.clone());
                            }

                            // A folded group's members are skipped here as
                            // well as left out by the model, so a fold shows
                            // on the click's own frame.
                            let mut in_folded_group = false;
                            let mut first = !input.model.terminals_empty;
                            for row in &input.model.rows {
                                match row {
                                    SidebarRow::Group(g) => {
                                        if !first {
                                            ui.add_space(SECTION_GAP);
                                        }
                                        let collapsed =
                                            state.is_group_collapsed(&g.id, g.collapsed);
                                        draw_group_row(
                                            ui,
                                            panel_w,
                                            g,
                                            collapsed,
                                            input.platform,
                                            state,
                                            out,
                                        );
                                        in_folded_group =
                                            state.is_group_collapsed(&g.id, g.collapsed);
                                    }
                                    SidebarRow::Section(s) => {
                                        if !first {
                                            ui.add_space(SECTION_GAP);
                                        }
                                        draw_section_row(ui, panel_w, s);
                                        in_folded_group = false;
                                    }
                                    SidebarRow::Entry(e) => {
                                        if in_folded_group {
                                            continue;
                                        }
                                        draw_entry_row(
                                            ui,
                                            panel_w,
                                            e,
                                            agents_stale,
                                            input.platform,
                                            input.close_hold_ms,
                                            state,
                                            out,
                                        );
                                    }
                                }
                                first = false;
                                state.rows_drawn.push(report_token(row));
                            }

                            if let Some(empty) = &input.model.agents_empty {
                                let (erect, eresp) = ui.allocate_exact_size(
                                    egui::vec2(panel_w, ROW_H),
                                    egui::Sense::hover(),
                                );
                                ui.painter().text(
                                    egui::pos2(erect.left() + 10.0, erect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    empty.text,
                                    egui::FontId::proportional(12.0),
                                    FG_DIM,
                                );
                                if let Some(reason) = &empty.reason {
                                    let _ = eresp.on_hover_text(reason);
                                }
                            }
                            ui.add_space(4.0);
                        });
                });

            // Inner vertical edge border when docked (`Sidebar.jsx:134`: `1px solid #222834`).
            state.last_rect = Some(frame_resp.response.rect);
            if !is_float {
                let r = frame_resp.response.rect;
                let border_x = match state.side {
                    DockSide::Left => r.right() - 0.5,
                    DockSide::Right => r.left() + 0.5,
                    DockSide::Float => r.left(),
                };
                ui.painter().line_segment(
                    [egui::pos2(border_x, r.top()), egui::pos2(border_x, r.bottom())],
                    egui::Stroke::new(1.0, egui::Color32::from_rgb(0x22, 0x28, 0x34)),
                );
            }

            // The edges that resize it, over the rows and the scroll bar.
            resize::grips(
                ui,
                &mut state.resize,
                &ResizeSpec {
                    verb: "wall.sidebar",
                    side: state.side,
                    rect: frame_resp.response.rect,
                    limits,
                    viewport,
                    centered: false,
                },
                out,
            );
        });
    if !ctx.input(|i| i.pointer.primary_down()) {
        state.hold_close_latched = false;
    }
}

#[cfg(test)]
mod test_support {
    use std::collections::BTreeSet;
    use wall_core::config::GroupLayout;
    use wall_core::dock::{dock_layout, DockPanel, DockSide, DockState};
    use wall_core::input::Platform;
    use wall_core::sidebar::{
        build_sidebar, BusAgentInput, BusSnapshot, SidebarGroup, SidebarInput as CoreSidebarInput,
        SidebarMode, SidebarTerminal,
    };

    use super::{show, sidebar_dock_rect, SidebarInput, SidebarState};

    pub(super) fn click_at(
        ctx: &egui::Context,
        size: egui::Vec2,
        pos: egui::Pos2,
        time: f64,
        state: &mut SidebarState,
        input: &SidebarInput,
        out: &mut Vec<String>,
    ) {
        let rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size));
        let _ = crate::ui::headless_pass(
            ctx,
            egui::RawInput {
                screen_rect: rect,
                time: Some(time),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), state, input, out),
        );
        let _ = crate::ui::headless_pass(
            ctx,
            egui::RawInput {
                screen_rect: rect,
                time: Some(time + 0.016),
                events: vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), state, input, out),
        );
    }

    /// One group (`g1`: `t1`, focused), a hidden loose terminal, a local
    /// agent in its `gx-` terminal, and one with no terminal on the wall.
    pub(super) fn sample_sidebar_input(viewport: egui::Rect, mode: SidebarMode) -> SidebarInput {
        sidebar_input_of(viewport, &sample_core_input(mode))
    }

    /// [`sample_sidebar_input`]'s wall state, before it is a model.
    pub(super) fn sample_core_input(mode: SidebarMode) -> CoreSidebarInput {
        CoreSidebarInput {
            terminals: vec![
                SidebarTerminal {
                    id: "t1".to_string(),
                    name: "server".to_string(),
                    group: Some("g1".to_string()),
                    hidden: false,
                    attached: None,
                    agent_view_open: false,
                },
                SidebarTerminal {
                    id: "t2".to_string(),
                    name: "hidden-log".to_string(),
                    group: None,
                    hidden: true,
                    attached: None,
                    agent_view_open: false,
                },
                SidebarTerminal {
                    id: "gx-coder".to_string(),
                    name: "coder".to_string(),
                    group: None,
                    hidden: false,
                    attached: None,
                    agent_view_open: false,
                },
            ],
            groups: vec![SidebarGroup {
                id: "g1".to_string(),
                name: "Backend".to_string(),
                layout: GroupLayout::Stack,
                columns: 2,
                members: vec!["t1".to_string()],
            }],
            focused_id: Some("t1".to_string()),
            collapsed_groups: BTreeSet::new(),
            bus: BusSnapshot {
                host: "mac".to_string(),
                reason: String::new(),
                agents: vec![
                    BusAgentInput {
                        name: "lead".to_string(),
                        host: "mac".to_string(),
                        live: true,
                        status: "idle".to_string(),
                        attached: Some(true),
                        ..BusAgentInput::default()
                    },
                    BusAgentInput {
                        name: "coder".to_string(),
                        host: "mac".to_string(),
                        live: true,
                        status: "processing".to_string(),
                        attached: Some(true),
                        ..BusAgentInput::default()
                    },
                    BusAgentInput {
                        name: "gate".to_string(),
                        host: "linux".to_string(),
                        live: true,
                        status: "waiting".to_string(),
                        attached: None,
                        ..BusAgentInput::default()
                    },
                ],
                ..BusSnapshot::default()
            },
            mode,
        }
    }

    /// The panel's input for wall state `raw`, docked left in `viewport`.
    pub(super) fn sidebar_input_of(viewport: egui::Rect, raw: &CoreSidebarInput) -> SidebarInput {
        let dock = dock_layout(&DockState {
            sidebar: DockPanel::new(true, DockSide::Left),
            ..DockState::default()
        });
        SidebarInput {
            model: build_sidebar(raw),
            dock_rect: sidebar_dock_rect(viewport, DockSide::Left, &dock),
            platform: Platform::Mac,
            close_hold_ms: 400,
        }
    }

    /// Two passes with no input: the first sizes the `Area`, the second
    /// records every rect at the left dock (x: 0..248).
    pub(super) fn settle(
        ctx: &egui::Context,
        vp: egui::Rect,
        time: f64,
        state: &mut SidebarState,
        input: &SidebarInput,
        out: &mut Vec<String>,
    ) {
        for k in 0..2 {
            let _ = crate::ui::headless_pass(
                ctx,
                egui::RawInput {
                    screen_rect: Some(vp),
                    time: Some(time + f64::from(k) * 0.016),
                    ..egui::RawInput::default()
                },
                |ui| show(ui.ctx(), state, input, out),
            );
        }
    }

    /// A press and release of `button` at `pos` in a 1280 x 800 window, as
    /// two passes; what was sent.
    pub(super) fn press_at(
        ctx: &egui::Context,
        pos: egui::Pos2,
        button: egui::PointerButton,
        modifiers: egui::Modifiers,
        time: f64,
        state: &mut SidebarState,
        input: &SidebarInput,
    ) -> Vec<String> {
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut out = Vec::new();
        for (k, pressed) in [true, false].into_iter().enumerate() {
            // (The modifiers held arrive as an event of their own.)
            let mut events = vec![egui::Event::ModifiersChanged(modifiers)];
            if pressed {
                events.push(egui::Event::PointerMoved(pos));
            }
            events.push(egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            });
            let _ = crate::ui::headless_pass(
                ctx,
                egui::RawInput {
                    screen_rect: Some(vp),
                    time: Some(time + k as f64 * 0.016),
                    events,
                    ..egui::RawInput::default()
                },
                |ui| show(ui.ctx(), state, input, &mut out),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use wall_core::dock::DockSide;
    use wall_core::sidebar::SidebarMode;

    use super::logic::ENTRY_LINE1_OFFSET;
    use super::test_support::{
        click_at, sample_core_input, sample_sidebar_input, settle, sidebar_input_of,
    };
    use super::{show, SidebarInput, SidebarState};

    /// While the fleet feed is down the panel heads the list with when the agents
    /// were last seen and draws each agent's mark and status dimmed; the rows
    /// themselves stay, and a live list shows neither.
    #[test]
    fn a_stale_fleet_is_headed_by_when_it_was_last_seen_and_its_agents_are_dimmed() {
        let ctx = egui::Context::default();
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let mut out = Vec::new();

        let live = sample_sidebar_input(vp, SidebarMode::Group);
        let mut state = SidebarState::new(true, DockSide::Left);
        settle(&ctx, vp, 0.0, &mut state, &live, &mut out);
        assert_eq!(
            (state.stale_drawn.as_deref(), state.stale_rows_dimmed),
            (None, 0)
        );
        let live_rows = state.rows_drawn.clone();
        let live_height = state.last_rect.expect("drawn").height();
        // An agent's row is `a:<agent>=..`, or `t:<terminal>+<agent>=..` when a terminal shows it.
        let agent_rows = live_rows
            .iter()
            .filter(|r| r.starts_with("a:") || (r.starts_with("t:") && r.contains('+')))
            .count();
        assert_eq!(
            agent_rows, 3,
            "the sample lists three agents: {live_rows:?}"
        );

        let mut raw = sample_core_input(SidebarMode::Group);
        raw.bus.reason = "`agent export --follow` exited with exit status: 1".to_string();
        raw.bus.stale = Some(wall_core::sidebar::BusStale {
            since_ms: 1_795_000_000_000,
            clock: "14:32".to_string(),
        });
        let stale = sidebar_input_of(vp, &raw);
        settle(&ctx, vp, 1.0, &mut state, &stale, &mut out);
        assert_eq!(
            state.stale_drawn.as_deref(),
            Some("agents: last seen 14:32")
        );
        assert_eq!(
            state.stale_rows_dimmed, agent_rows,
            "every agent's row, merged into a terminal or not"
        );
        assert_eq!(
            state.rows_drawn, live_rows,
            "what was last known is still listed, in place"
        );
        // The notice is a row of its own: the list grew by it (a floating panel would;
        // a docked one is as tall as the window, so compare what was drawn instead).
        assert!(state.last_rect.expect("drawn").height() >= live_height);

        // The feed back: no notice, nothing dimmed.
        settle(&ctx, vp, 2.0, &mut state, &live, &mut out);
        assert_eq!(
            (state.stale_drawn.as_deref(), state.stale_rows_dimmed),
            (None, 0)
        );
        assert!(out.is_empty(), "nothing here was clicked: {out:?}");
    }

    #[test]
    fn sidebar_lays_out_at_multiple_sizes_and_draws_empty_placeholders() {
        let ctx = egui::Context::default();
        let mut state = SidebarState::new(true, DockSide::Left);
        let empty = SidebarInput::default();
        let mut out = Vec::new();

        for size in [
            egui::vec2(200.0, 140.0),
            egui::vec2(800.0, 600.0),
            egui::vec2(1600.0, 1000.0),
        ] {
            let full = crate::ui::headless_pass(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    ..egui::RawInput::default()
                },
                |ui| show(ui.ctx(), &mut state, &empty, &mut out),
            );
            assert!(
                !state.wants_keyboard(),
                "sidebar must never capture keyboard"
            );
            assert!(
                !full.shapes.is_empty(),
                "empty sidebar must draw 'no terminals' / 'no live agents' at {size:?}"
            );
        }
    }

    #[test]
    fn sidebar_row_clicks_fold_dock_buttons_and_hold_close_emit_verbs() {
        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1000.0, 700.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let input = sample_sidebar_input(vp, SidebarMode::Group);
        let mut state = SidebarState::new(true, DockSide::Left);
        let mut out = Vec::new();
        settle(&ctx, vp, 0.0, &mut state, &input, &mut out);

        // One list: the group and its member, then the rest by host. The
        // agent whose terminal is on the wall is that terminal's row.
        assert_eq!(
            state.rows_drawn,
            vec![
                "g:g1[mac=1]",
                "t:t1",
                "s:none[mac=3,linux=1]",
                "t:t2",
                "t:gx-coder+coder@mac=processing",
                "a:lead@mac=idle",
                "a:gate@linux=waiting",
            ]
        );
        // The header is 30 + a 1 px divider + 4 px of air; a group/section header
        // is 22 and an entry row is 40: g1 is 35..57 and t1 57..97. The next
        // header sits 4 px lower (101..123), so t2 is 123..163.
        let t1 = state.term_row_rects["t1"];
        assert_eq!((t1.top(), t1.bottom()), (57.0, 97.0));
        let t2 = state.term_row_rects["t2"];
        assert_eq!((t2.top(), t2.bottom()), (123.0, 163.0));
        assert!(!state.term_row_rects.contains_key("lead@mac"));
        assert_eq!(state.agent_row_rects.len(), 2);

        // 1) A terminal's row reveals it, with or without an agent in it.
        click_at(
            &ctx,
            vp_size,
            t1.center(),
            0.1,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.reveal t1"]);
        out.clear();
        let coder = state.term_row_rects["gx-coder"].center();
        click_at(&ctx, vp_size, coder, 0.15, &mut state, &input, &mut out);
        assert_eq!(out, vec!["wall.reveal gx-coder"]);

        // 2) An agent with no terminal on the wall: a click attaches it.
        out.clear();
        let lead = state.agent_row_rects["lead@mac"].center();
        click_at(&ctx, vp_size, lead, 0.2, &mut state, &input, &mut out);
        assert_eq!(out, vec!["wall.attach lead@mac"]);

        // 3) The fold chevron folds g1 at once: t1's row goes, the rest move up.
        out.clear();
        let fold = state.group_fold_rects["g1"].center();
        click_at(&ctx, vp_size, fold, 0.3, &mut state, &input, &mut out);
        assert_eq!(out, vec!["wall.sidebar.collapse g1"]);
        assert!(state.is_group_collapsed("g1", false));
        out.clear();
        settle(&ctx, vp, 0.4, &mut state, &input, &mut out);
        assert!(!state.term_row_rects.contains_key("t1"));
        assert_eq!(
            state.rows_drawn[..3],
            ["g:g1[mac=1]", "s:none[mac=3,linux=1]", "t:t2"]
        );
        let t2 = state.term_row_rects["t2"];
        assert_eq!((t2.top(), t2.bottom()), (83.0, 123.0));

        // 4) The hidden terminal's show button, second tool from the right on the
        //    primary line (close is 224..242, show 205..223) -> `wall.show t2`.
        out.clear();
        let t2_y = t2.top() + ENTRY_LINE1_OFFSET;
        click_at(
            &ctx,
            vp_size,
            egui::pos2(213.0, t2_y),
            0.5,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.show t2"]);

        // 5) Hold-to-close on t2's `×` (x = 232): pressed at t = 1.0 s it must
        //    NOT fire at 1.2 s (200 ms < 400 ms) and must at 1.5 s.
        out.clear();
        let close_pos = egui::pos2(232.0, t2_y);
        let _ = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(1.0),
                events: vec![
                    egui::Event::PointerMoved(close_pos),
                    egui::Event::PointerButton {
                        pos: close_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert!(
            out.is_empty(),
            "hold-close must not fire immediately on press"
        );

        let _ = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(1.2),
                events: vec![egui::Event::PointerMoved(close_pos)],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert!(out.is_empty(), "hold-close must wait full close_hold_ms");

        let _ = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(1.5),
                events: vec![egui::Event::PointerMoved(close_pos)],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(out, vec!["wall.close t2"]);

        // Release mouse button cleanly.
        let _ = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(1.6),
                events: vec![egui::Event::PointerButton {
                    pos: close_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );

        // 6) An agent's row has no tools: where a terminal's `×` would be,
        //    a click still attaches.
        out.clear();
        let lead_y = state.agent_row_rects["lead@mac"].center().y;
        click_at(
            &ctx,
            vp_size,
            egui::pos2(232.0, lead_y),
            1.7,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.attach lead@mac"]);

        // 7) Header close button (`×`, rightmost in 4-button strip at x = 231, y = 15) -> `wall.sidebar close` and sets `open = false`.
        out.clear();
        click_at(
            &ctx,
            vp_size,
            egui::pos2(231.0, 15.0),
            1.8,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.sidebar close"]);
        assert!(!state.open);
    }

    #[test]
    fn hold_close_fires_once_and_latches_until_pointer_release() {
        use std::time::Duration;

        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1280.0, 800.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let mut state = SidebarState::new(true, DockSide::Left);
        let input = sample_sidebar_input(vp, SidebarMode::Group);
        let mut out = Vec::new();

        // Warm up layout so row rects are populated.
        let _ = crate::ui::headless_pass(
            &ctx,
            egui::RawInput {
                screen_rect: Some(vp),
                time: Some(0.0),
                ..egui::RawInput::default()
            },
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        let t2_y = state.term_row_rects["t2"].center().y;
        let close_pos = egui::pos2(232.0, t2_y);

        let pass =
            |t: f64, events: Vec<egui::Event>, state: &mut SidebarState, out: &mut Vec<String>| {
                crate::ui::headless_pass(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(vp),
                        time: Some(t),
                        events,
                        ..egui::RawInput::default()
                    },
                    |ui| show(ui.ctx(), state, &input, out),
                )
            };

        // Settle layout + hover tooltip animation before pressing so
        // `repaint_delay` reflects only our hold-close timer.
        let _ = pass(
            0.1,
            vec![egui::Event::PointerMoved(close_pos)],
            &mut state,
            &mut out,
        );
        let _ = pass(0.4, vec![], &mut state, &mut out);
        let _ = pass(0.8, vec![], &mut state, &mut out);

        // Press at t = 1.0 s (close_hold_ms = 400 ms).
        let _ = pass(
            1.0,
            vec![egui::Event::PointerButton {
                pos: close_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        assert!(out.is_empty());

        // Let egui's press-dismiss tooltip fade (~83 ms) settle, then sample mid-hold at t = 1.25 s:
        // actively repainting (<= 16 ms cadence) and faint track ring drawn.
        let _ = pass(1.10, vec![], &mut state, &mut out);
        let mid = pass(1.25, vec![], &mut state, &mut out);
        assert!(out.is_empty());
        let mid_delay = mid
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap_or(Duration::MAX);
        assert!(
            mid_delay <= Duration::from_millis(16),
            "expected <= 16ms repaint cadence while holding, got {mid_delay:?}"
        );
        let want_track = crate::panels::hold_ring_track_color();
        let has_track = mid.shapes.iter().any(|cs| match &cs.shape {
            egui::Shape::Circle(c) => c.stroke.color == want_track,
            egui::Shape::Vec(v) => v
                .iter()
                .any(|s| matches!(s, egui::Shape::Circle(c) if c.stroke.color == want_track)),
            _ => false,
        });
        assert!(
            has_track,
            "expected faint #e5534b alpha-48 track ring while holding"
        );

        // Complete at t = 1.45 s: fires once.
        let _ = pass(1.45, vec![], &mut state, &mut out);
        assert_eq!(out, vec!["wall.close t2"]);

        // Keep holding past another full hold_ms (1.6 s, 2.0 s, 2.5 s): must NOT restart,
        // must NOT fire again, and must stop requesting repaints once settled.
        out.clear();
        let mut last_delay = Duration::ZERO;
        for t in [1.6, 2.0, 2.5] {
            let held = pass(t, vec![], &mut state, &mut out);
            assert!(
                out.is_empty(),
                "latched hold must not fire again at t={t}, got {out:?}"
            );
            assert!(
                state.hold_close.is_none(),
                "latched hold must not restart hold_close at t={t}"
            );
            last_delay = held
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
        }
        assert!(
            last_delay >= Duration::from_secs(3600),
            "latched hold must stop requesting repaints, got {last_delay:?}"
        );

        // Release pointer at t = 2.6 s, then press and hold again: fires once more.
        let _ = pass(
            2.6,
            vec![egui::Event::PointerButton {
                pos: close_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        let _ = pass(
            3.0,
            vec![egui::Event::PointerButton {
                pos: close_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        let _ = pass(3.45, vec![], &mut state, &mut out);
        assert_eq!(out, vec!["wall.close t2"]);
    }

    #[test]
    fn floating_header_drag_ignores_secondary_button_and_clamps_every_edge() {
        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1000.0, 600.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let mut state = SidebarState::new(true, DockSide::Float);
        state.float_pos = egui::pos2(200.0, 120.0);
        let input = sample_sidebar_input(vp, SidebarMode::Group);
        let mut out = Vec::new();

        let pass =
            |t: f64, events: Vec<egui::Event>, state: &mut SidebarState, out: &mut Vec<String>| {
                crate::ui::headless_pass(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(vp),
                        time: Some(t),
                        events,
                        ..egui::RawInput::default()
                    },
                    |ui| show(ui.ctx(), state, &input, out),
                )
            };

        let _ = pass(0.0, vec![], &mut state, &mut out);
        let drag_rect = state.header_drag_rect.expect("header drag rect");
        let panel_w = state.last_rect.expect("panel rect").width();
        let grab = drag_rect.center();

        // Hover sets Grab cursor.
        let hovered = pass(
            0.1,
            vec![egui::Event::PointerMoved(grab)],
            &mut state,
            &mut out,
        );
        assert_eq!(hovered.platform_output.cursor_icon, egui::CursorIcon::Grab);

        // Secondary-button drag must do nothing.
        let _ = pass(
            0.2,
            vec![egui::Event::PointerButton {
                pos: grab,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        let target_sec = grab + egui::vec2(80.0, 60.0);
        let _ = pass(
            0.3,
            vec![egui::Event::PointerMoved(target_sec)],
            &mut state,
            &mut out,
        );
        let _ = pass(
            0.4,
            vec![egui::Event::PointerButton {
                pos: target_sec,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "secondary-button drag must emit nothing, got {out:?}"
        );
        assert_eq!(
            state.float_pos,
            egui::pos2(200.0, 120.0),
            "secondary-button drag must not move sidebar"
        );

        // Primary drag past left + top clamps to (0, 0).
        let _ = pass(
            0.5,
            vec![
                egui::Event::PointerMoved(grab),
                egui::Event::PointerButton {
                    pos: grab,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut state,
            &mut out,
        );
        let past_lt = egui::pos2(-300.0, -200.0);
        let _ = pass(
            0.6,
            vec![egui::Event::PointerMoved(past_lt)],
            &mut state,
            &mut out,
        );
        let _ = pass(
            0.7,
            vec![egui::Event::PointerButton {
                pos: past_lt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        assert_eq!(out, vec!["wall.sidebar float 0 0"]);
        assert_eq!(state.float_pos, egui::pos2(0.0, 0.0));

        // Primary drag past right + bottom clamps to (vp.right() - panel_w, vp.bottom() - 48).
        out.clear();
        let _ = pass(0.8, vec![], &mut state, &mut out);
        let grab2 = state.header_drag_rect.expect("header drag rect").center();
        let _ = pass(
            0.9,
            vec![
                egui::Event::PointerMoved(grab2),
                egui::Event::PointerButton {
                    pos: grab2,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut state,
            &mut out,
        );
        let past_rb = egui::pos2(1500.0, 1200.0);
        let _ = pass(
            1.0,
            vec![egui::Event::PointerMoved(past_rb)],
            &mut state,
            &mut out,
        );
        let _ = pass(
            1.1,
            vec![egui::Event::PointerButton {
                pos: past_rb,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &mut out,
        );
        let want_x = (vp.right() - panel_w).round() as i64;
        let want_y = (vp.bottom() - 48.0).round() as i64;
        assert_eq!(out, vec![format!("wall.sidebar float {want_x} {want_y}")]);
    }
}
