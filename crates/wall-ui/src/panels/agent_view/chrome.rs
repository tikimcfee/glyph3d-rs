//! Agent View card chrome: far-zoom badge, header, toolbar, category chips, follow-tail bar, and outer edge resize grip.

use std::collections::BTreeMap;

use wall_core::agent_view::{
    category_by_id, category_hue, is_default_filter, is_exact_filter, CATEGORY_IDS,
};
use wall_core::agent_views::{dial_from_edge_drag, edge_knob, AgentViewDescriptor};
use wall_core::config::AgentSide;

use crate::panels::{parse_hex_color, rgb_hex};

use super::logic::{CardMetrics, EDGE_GRIP_PX};
use super::state::{
    brighten, mini_button, scroll_card_to_tail, status_dot, with_alpha, AgentViewCardInput,
    AgentViewPanelState, BtnColors, EdgeResize, HeaderDragState,
};
use crate::panels::text::elide_line;

/// The card's resize grip (2026-11-27): a strip along its outer edge, the
/// one away from its terminal. A card is as wide (beside its terminal) or
/// as tall (above or below it) as a knob says, the same for every card, so
/// the drag dials that knob: `wall.config agentViewWidth|agentViewHeight
/// <value>` each time the value moves, the wall laying the card out again
/// under the pointer. A double click puts the knob's default back. What the
/// value is for a drag is `wall_core::agent_views::dial_from_edge_drag`.
pub(super) fn card_edge_grip(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    card: &AgentViewCardInput,
    outer_rect: egui::Rect,
    out: &mut Vec<String>,
) {
    let id = &card.view.id;
    let side = card.view.side;
    let world = card.placement.world_rect;
    let (world_len, screen_len, strip) = match side {
        AgentSide::Right => (
            world.max_x - world.min_x,
            outer_rect.width(),
            egui::Rect::from_min_max(
                egui::pos2(outer_rect.right() - EDGE_GRIP_PX, outer_rect.top()),
                outer_rect.max,
            ),
        ),
        AgentSide::Left => (
            world.max_x - world.min_x,
            outer_rect.width(),
            egui::Rect::from_min_max(
                outer_rect.min,
                egui::pos2(outer_rect.left() + EDGE_GRIP_PX, outer_rect.bottom()),
            ),
        ),
        AgentSide::Top => (
            world.max_y - world.min_y,
            outer_rect.height(),
            egui::Rect::from_min_max(
                outer_rect.min,
                egui::pos2(outer_rect.right(), outer_rect.top() + EDGE_GRIP_PX),
            ),
        ),
        AgentSide::Bottom => (
            world.max_y - world.min_y,
            outer_rect.height(),
            egui::Rect::from_min_max(
                egui::pos2(outer_rect.left(), outer_rect.bottom() - EDGE_GRIP_PX),
                outer_rect.max,
            ),
        ),
    };
    if world_len <= 0.0 || screen_len <= 0.0 {
        return;
    }
    state.hit_rects.insert(format!("{id}:resize"), strip);
    let resp = ui.interact(
        strip,
        egui::Id::new(("wall_agent_view_resize", id)),
        egui::Sense::click_and_drag(),
    );

    if resp.drag_started_by(egui::PointerButton::Primary) {
        let from = ui
            .input(|i| {
                i.pointer
                    .press_origin()
                    .or_else(|| i.pointer.interact_pos())
            })
            .unwrap_or_else(|| strip.center());
        state.resize = Some(EdgeResize {
            id: id.clone(),
            side,
            start: world_len,
            from,
            zoom: f64::from(screen_len) / world_len,
            sent: world_len,
        });
    }
    let mine = state.resize.as_ref().is_some_and(|r| &r.id == id);
    if mine && resp.dragged_by(egui::PointerButton::Primary) {
        if let (Some(pointer), Some(drag)) = (
            ui.input(|i| i.pointer.interact_pos()),
            state.resize.as_mut(),
        ) {
            let moved = pointer - drag.from;
            let dial = dial_from_edge_drag(
                drag.side,
                drag.start,
                (f64::from(moved.x), f64::from(moved.y)),
                drag.zoom,
            );
            if dial.value != drag.sent {
                drag.sent = dial.value;
                out.push(format!("wall.config {} {}", dial.knob, dial.value));
            }
        }
    }
    if mine && resp.drag_stopped() {
        state.resize = None;
    }
    if crate::panels::resize::grip_double_clicked(&resp) {
        state.resize = None;
        out.push(format!("wall.config {} default", edge_knob(side)));
    }

    if resp.hovered() || mine {
        state.wants_pointer = true;
        let stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(0x8a, 0xb4, 0xf8));
        let painter = ui.painter();
        match side {
            AgentSide::Right => {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                painter.vline(outer_rect.right() - 1.0, outer_rect.y_range(), stroke);
            }
            AgentSide::Left => {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                painter.vline(outer_rect.left() + 1.0, outer_rect.y_range(), stroke);
            }
            AgentSide::Top => {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                painter.hline(outer_rect.x_range(), outer_rect.top() + 1.0, stroke);
            }
            AgentSide::Bottom => {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                painter.hline(outer_rect.x_range(), outer_rect.bottom() - 1.0, stroke);
            }
        }
    }
    let _ = resp.on_hover_text(
        "drag to resize every agent view on this side · double-click for the default size",
    );
}

pub(super) fn render_badge(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    outer_rect: egui::Rect,
    focused: bool,
    out: &mut Vec<String>,
) {
    let dot = status_dot(view);
    let bg = if focused {
        rgb_hex(0x11261c)
    } else {
        rgb_hex(0x121622)
    };
    let border = if focused {
        rgb_hex(0x4ade80)
    } else {
        rgb_hex(0x4a5568)
    };

    let (_, rect) = ui.allocate_space(outer_rect.size());
    let resp = ui.interact(
        rect,
        egui::Id::new(("av_badge", &view.id)),
        egui::Sense::click(),
    );
    hits.insert(format!("{}:badge", view.id), outer_rect);

    let painter = ui.painter_at(outer_rect);
    let hovered = resp.hovered();
    painter.rect_filled(outer_rect, 0.0, if hovered { brighten(bg, 14) } else { bg });
    painter.rect_stroke(
        outer_rect,
        0.0,
        egui::Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );

    let font_px = (outer_rect.height() * 0.52).clamp(8.5, 11.0);
    let font = egui::FontId::monospace(font_px);
    let inner = outer_rect.shrink2(egui::vec2(4.0, 1.0));

    let dot_galley = painter.layout_no_wrap(dot.glyph.to_string(), font.clone(), dot.color);
    let count_str = if inner.width() >= 58.0 && view.unread_count > 0 {
        format!("≡ {} +{}", view.total_count, view.unread_count)
    } else if inner.width() >= 34.0 {
        format!("≡ {}", view.total_count)
    } else {
        format!("{}", view.total_count)
    };
    let text_col = if view.unread_count > 0 {
        rgb_hex(0x8ef0b8)
    } else {
        rgb_hex(0xc4ccd8)
    };
    // Structural: the count badge is one line in a fixed-size pill.
    let count_trimmed = elide_line(
        &painter,
        &count_str,
        &font,
        (inner.width() - dot_galley.size().x - 4.0).max(0.0),
    );
    let count_galley = painter.layout_no_wrap(count_trimmed, font, text_col);

    let total_w = dot_galley.size().x
        + if count_galley.size().x > 0.0 {
            4.0 + count_galley.size().x
        } else {
            0.0
        };
    let start_x = (outer_rect.center().x - total_w * 0.5).max(inner.min.x);
    painter.galley(
        egui::pos2(start_x, outer_rect.center().y - dot_galley.size().y * 0.5),
        dot_galley.clone(),
        dot.color,
    );
    if count_galley.size().x > 0.0 {
        painter.galley(
            egui::pos2(
                start_x + dot_galley.size().x + 4.0,
                outer_rect.center().y - count_galley.size().y * 0.5,
            ),
            count_galley,
            text_col,
        );
    }

    let tip = format!(
        "{} ({} events{}) — click to frame",
        view.session_label,
        view.visible_count,
        if view.unread_count > 0 {
            format!(", {} unread", view.unread_count)
        } else {
            String::new()
        }
    );
    if resp.on_hover_text(tip).clicked() {
        out.push(format!("wall.reveal {}", view.id));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "header lays out status, session title, scrollback live chip, unread badge, L/R/T/B side buttons, and close button"
)]
pub(super) fn render_header(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    card: &AgentViewCardInput,
    rect: egui::Rect,
    m: CardMetrics,
    focused: bool,
    unread_count: usize,
    out: &mut Vec<String>,
) {
    let view = card.view.as_ref();
    let s = m.s;
    let bg = if focused {
        rgb_hex(0x16402c)
    } else {
        rgb_hex(0x1e2536)
    };
    let border_col = if focused {
        rgb_hex(0x265c40)
    } else {
        rgb_hex(0x313b52)
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, bg);
    painter.line_segment(
        [
            egui::pos2(rect.min.x, rect.max.y - m.hairline * 0.5),
            egui::pos2(rect.max.x, rect.max.y - m.hairline * 0.5),
        ],
        egui::Stroke::new(m.hairline, border_col),
    );

    let pad_x = (5.0 * s).max(3.0);
    let inner = rect.shrink2(egui::vec2(pad_x, 1.0));

    // Render right-pinned buttons first (`right_to_left`) so we know exact remaining width for the title.
    let mut hdr_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_hdr_rhs", &view.id))
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    hdr_ui.spacing_mut().item_spacing.x = (2.0 * s).max(1.0);

    // Close button `×`
    let close_fg = if focused {
        rgb_hex(0x8ef0b8)
    } else {
        rgb_hex(0xcbd3e1)
    };
    if mini_button(
        &mut hdr_ui,
        &mut state.hit_rects,
        &view.id,
        "close",
        "×",
        (12.5 * s).max(8.0),
        egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
        BtnColors {
            bg: egui::Color32::TRANSPARENT,
            fg: close_fg,
            border: egui::Color32::TRANSPARENT,
        },
        0.0,
        true,
        "Close Agent View (terminal keeps running)",
    )
    .clicked()
    {
        out.push(format!("wall.agent {} close", view.id));
    }

    // Side buttons (`L`, `R`, `T`, `B`) in reverse order because layout is right_to_left -> displays `L R T B`!
    if inner.width() >= 96.0 * s {
        for side in [
            AgentSide::Left,
            AgentSide::Right,
            AgentSide::Top,
            AgentSide::Bottom,
        ]
        .into_iter()
        .rev()
        {
            let active = view.side == side;
            let letter = match side {
                AgentSide::Left => "L",
                AgentSide::Right => "R",
                AgentSide::Top => "T",
                AgentSide::Bottom => "B",
            };
            let hit_key = format!("side-{}", side.as_str());
            let tip = format!("Attach Agent View on {}", side.as_str());
            if mini_button(
                &mut hdr_ui,
                &mut state.hit_rects,
                &view.id,
                &hit_key,
                letter,
                m.font_tiny,
                egui::vec2((2.5 * s).max(1.5), (0.8 * s).max(0.5)),
                if active {
                    BtnColors {
                        bg: rgb_hex(0x203c32),
                        fg: rgb_hex(0x95f3be),
                        border: rgb_hex(0x3d855f),
                    }
                } else {
                    BtnColors {
                        bg: rgb_hex(0x161d2e),
                        fg: rgb_hex(0x858fa3),
                        border: rgb_hex(0x2d384f),
                    }
                },
                m.hairline,
                true,
                &tip,
            )
            .clicked()
                && !active
            {
                out.push(format!("wall.agent.side {} {}", view.id, side.as_str()));
            }
        }
    }

    // Terminal scrollback live chip (`↑{view_offset} · live`)
    if view.view_offset > 0 && inner.width() >= 120.0 * s {
        let label = format!("↑{}·live", view.view_offset);
        if mini_button(
            &mut hdr_ui,
            &mut state.hit_rects,
            &view.id,
            "jump-live",
            &label,
            m.font_small,
            egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
            BtnColors {
                bg: rgb_hex(0x1a3026),
                fg: rgb_hex(0x8ef0b8),
                border: rgb_hex(0x356b4f),
            },
            m.hairline,
            true,
            "Return attached terminal from scrollback to live output",
        )
        .clicked()
        {
            out.push(format!("wall.agent.jump {} live", view.id));
        }
    }

    // Unread count pill (`+{unread}`) when scrolled up in the event stream
    if unread_count > 0 && inner.width() >= 110.0 * s {
        let label = format!("+{unread_count}");
        if mini_button(
            &mut hdr_ui,
            &mut state.hit_rects,
            &view.id,
            "unread-pill",
            &label,
            m.font_tiny,
            egui::vec2((3.0 * s).max(2.0), (0.8 * s).max(0.5)),
            BtnColors {
                bg: rgb_hex(0x173a29),
                fg: rgb_hex(0x93f2bc),
                border: rgb_hex(0x3d855f),
            },
            m.hairline,
            true,
            "Unread live events — click to jump to latest",
        )
        .clicked()
        {
            scroll_card_to_tail(state, &view.id);
        }
    }

    // Remaining left span of the header holds the status dot + session label (and drag handle).
    let right_used_min_x = hdr_ui.min_rect().min.x;
    let left_max_x = if hdr_ui.min_rect().width() > 0.0 {
        (right_used_min_x - 4.0 * s).max(inner.min.x)
    } else {
        inner.max.x
    };
    let title_rect = egui::Rect::from_min_max(
        egui::pos2(inner.min.x, rect.min.y),
        egui::pos2(left_max_x, rect.max.y),
    );

    if title_rect.width() > 4.0 {
        let sense = if card.terminal_screen_rect.is_some() {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        };
        let drag_resp =
            hdr_ui.interact(title_rect, egui::Id::new(("av_hdr_drag", &view.id)), sense);
        state
            .hit_rects
            .insert(format!("{}:header", view.id), title_rect);

        if card.terminal_screen_rect.is_some()
            && state.drag.is_none()
            && (drag_resp.drag_started() || drag_resp.is_pointer_button_down_on())
        {
            let origin = hdr_ui.ctx().input(|i| {
                i.pointer
                    .press_origin()
                    .or_else(|| i.pointer.interact_pos())
            });
            if let Some(pos) = origin.or_else(|| drag_resp.interact_pointer_pos()) {
                state.drag = Some(HeaderDragState {
                    id: view.id.clone(),
                    start_pos: pos,
                    dragging: false,
                    current_side: view.side,
                });
            }
        }

        let dot = status_dot(view);
        let font = egui::FontId::proportional(m.font_header);
        let dot_galley = painter.layout_no_wrap(dot.glyph.to_string(), font.clone(), dot.color);
        painter.galley(
            egui::pos2(
                title_rect.min.x,
                rect.center().y - dot_galley.size().y * 0.5,
            ),
            dot_galley.clone(),
            dot.color,
        );

        let (label_text, label_color, hover_tip) = if let Some(sid) = &view.session_id {
            let via_note = if view.session_via == Some(wall_core::agent_view::ResolveVia::Directory)
            {
                " (the only live agent in this terminal's directory)"
            } else {
                ""
            };
            (
                view.session_label.as_str(),
                if focused {
                    rgb_hex(0xb8f7d2)
                } else {
                    rgb_hex(0xd4d9e4)
                },
                format!(
                    "{} · {sid}{via_note} (status: {})",
                    view.session_label, dot.label
                ),
            )
        } else {
            (
                "no agent found",
                rgb_hex(0xf0b089),
                view.missing
                    .clone()
                    .unwrap_or_else(|| "no agent session for this terminal".to_string()),
            )
        };

        let text_start_x = title_rect.min.x + dot_galley.size().x + (4.0 * s).max(2.0);
        let avail_w = (title_rect.max.x - text_start_x).max(0.0);
        // Structural: the card's title bar is one fixed-height line; the hover tip below
        // carries the whole title when it is cut.
        let truncated = elide_line(&painter, label_text, &font, avail_w);
        let title_cut = truncated != label_text;
        if !truncated.is_empty() {
            let tg = painter.layout_no_wrap(truncated, font, label_color);
            painter.galley(
                egui::pos2(text_start_x, rect.center().y - tg.size().y * 0.5),
                tg,
                label_color,
            );
        }
        if title_cut {
            drag_resp.on_hover_text(format!("{label_text}\n{hover_tip}"));
        } else {
            drag_resp.on_hover_text(hover_tip);
        }
    }
}

pub(super) fn render_toolbar(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    rect: egui::Rect,
    m: CardMetrics,
    menu_open: bool,
    out: &mut Vec<String>,
) -> egui::Rect {
    let s = m.s;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, rgb_hex(0x0e1224));
    painter.line_segment(
        [
            egui::pos2(rect.min.x, rect.max.y - m.hairline * 0.5),
            egui::pos2(rect.max.x, rect.max.y - m.hairline * 0.5),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x263149)),
    );

    let pad_x = (5.0 * s).max(3.0);
    let inner = rect.shrink2(egui::vec2(pad_x, 1.0));
    let compact = inner.width() < 175.0 * s;

    // Right-side expand/collapse buttons first so they never clip.
    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_toolbar_rhs", &view.id))
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = (3.0 * s).max(1.5);

    let filtered = !is_default_filter(&view.filters);
    let collapse_label = if compact { "−" } else { "− collapse" };
    if mini_button(
        &mut right_ui,
        &mut state.hit_rects,
        &view.id,
        "collapse-all",
        collapse_label,
        m.font_small,
        egui::vec2((4.5 * s).max(2.0), (1.5 * s).max(1.0)),
        if view.expanded_count > 0 {
            BtnColors {
                bg: rgb_hex(0x1b2640),
                fg: rgb_hex(0xdce5f5),
                border: rgb_hex(0x4a5f88),
            }
        } else {
            BtnColors {
                bg: rgb_hex(0x141b30),
                fg: rgb_hex(0xb8c2d4),
                border: rgb_hex(0x34415c),
            }
        },
        m.hairline,
        true,
        "Collapse all expanded events",
    )
    .clicked()
    {
        out.push(format!("wall.agent.collapse {} all", view.id));
    }

    let expand_label = if compact { "+" } else { "+ expand" };
    let expand_tip = if filtered {
        format!("Expand all visible ({}) events", view.filter_label)
    } else {
        "Expand all visible events".to_string()
    };
    if mini_button(
        &mut right_ui,
        &mut state.hit_rects,
        &view.id,
        "expand-all",
        expand_label,
        m.font_small,
        egui::vec2((4.5 * s).max(2.0), (1.5 * s).max(1.0)),
        BtnColors {
            bg: rgb_hex(0x141b30),
            fg: rgb_hex(0xb8c2d4),
            border: rgb_hex(0x34415c),
        },
        m.hairline,
        true,
        &expand_tip,
    )
    .clicked()
    {
        out.push(format!("wall.agent.expand {} all", view.id));
    }

    let left_max_x = (right_ui.min_rect().min.x - 4.0 * s).max(inner.min.x);
    let left_rect = egui::Rect::from_min_max(
        egui::pos2(inner.min.x, inner.min.y),
        egui::pos2(left_max_x, inner.max.y),
    );
    let mut left_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_toolbar_lhs", &view.id))
            .max_rect(left_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    left_ui.spacing_mut().item_spacing.x = (4.0 * s).max(2.0);

    let noise_on = view.filters.get("noise").copied().unwrap_or(false);
    let denom = if noise_on {
        view.total_count
    } else {
        view.standard_count
    };
    let count_text = if filtered && denom != view.visible_count {
        format!("{}/{}", view.visible_count, denom)
    } else {
        format!("{}", view.visible_count)
    };
    let arrow = if menu_open { "▴" } else { "▾" };
    let filter_name = if view.filter_label.is_empty() {
        "all actions"
    } else {
        view.filter_label.as_str()
    };
    let raw_trigger = format!("{arrow} {filter_name} {count_text}");
    let trigger_font = egui::FontId::proportional(m.font_small);
    let max_trigger_w = (left_rect.width() - if view.following { 38.0 * s } else { 2.0 }).max(24.0);
    // Structural: the filter trigger is a one-line button in the toolbar.
    let trigger_label = elide_line(
        &painter,
        &raw_trigger,
        &trigger_font,
        (max_trigger_w - 10.0 * s).max(16.0),
    );

    let trigger_colors = if menu_open {
        BtnColors {
            bg: rgb_hex(0x1d2b49),
            fg: rgb_hex(0xe6f0ff),
            border: rgb_hex(0x6992d6),
        }
    } else if filtered {
        BtnColors {
            bg: rgb_hex(0x172540),
            fg: rgb_hex(0xe6f0ff),
            border: rgb_hex(0x4c74b4),
        }
    } else {
        BtnColors {
            bg: rgb_hex(0x151c33),
            fg: rgb_hex(0xd8dfec),
            border: rgb_hex(0x384562),
        }
    };

    let trigger_resp = mini_button(
        &mut left_ui,
        &mut state.hit_rects,
        &view.id,
        "toggle-filter-menu",
        &trigger_label,
        m.font_small,
        egui::vec2((5.0 * s).max(2.5), (1.5 * s).max(1.0)),
        trigger_colors,
        m.hairline,
        true,
        "Filter or expand/collapse specific action groups & categories",
    );
    let trigger_rect = trigger_resp.rect;
    if trigger_resp.clicked() {
        if let Some(cs) = state.cards.get_mut(&view.id) {
            cs.menu_open = !cs.menu_open;
        }
    }

    if view.following && left_ui.available_width() >= 30.0 * s {
        left_ui.label(
            egui::RichText::new("● live")
                .font(egui::FontId::proportional(m.font_tiny))
                .color(rgb_hex(0x6ee7a0)),
        );
    }

    trigger_rect
}

pub(super) fn render_category_chips(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    rect: egui::Rect,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let s = m.s;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, rgb_hex(0x0b0f1f));
    painter.line_segment(
        [
            egui::pos2(rect.min.x, rect.max.y - m.hairline * 0.5),
            egui::pos2(rect.max.x, rect.max.y - m.hairline * 0.5),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x1d263b)),
    );

    let inner = rect.shrink2(egui::vec2((4.0 * s).max(2.0), 1.0));
    let mut chip_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_chip_ui", &view.id))
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    chip_ui.set_clip_rect(inner);

    egui::ScrollArea::horizontal()
        .id_salt(("wall_agent_chips", &view.id))
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(&mut chip_ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = (3.0 * s).max(1.5);
                let filtered = !is_default_filter(&view.filters);
                if filtered
                    && mini_button(
                        ui,
                        hits,
                        &view.id,
                        "chip-reset",
                        "all",
                        m.font_tiny,
                        egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
                        BtnColors {
                            bg: rgb_hex(0x193529),
                            fg: rgb_hex(0x95f3be),
                            border: rgb_hex(0x3a7a5c),
                        },
                        m.hairline,
                        true,
                        "Reset filter to show all standard categories",
                    )
                    .clicked()
                {
                    out.push(format!("wall.agent.filter {} reset", view.id));
                }

                for &cid in CATEGORY_IDS {
                    let count = view.category_counts.get(cid).copied().unwrap_or(0);
                    let enabled = view.filters.get(cid).copied().unwrap_or(false);
                    let is_non_default = if cid == "noise" { enabled } else { !enabled };
                    // Show categories present in this session, plus any category actively toggled away from default
                    // (and when empty session, show the core categories so chips are still inspectable).
                    let show_chip = count > 0
                        || is_non_default
                        || (view.total_count == 0
                            && matches!(cid, "prompt" | "say" | "read" | "edit" | "run"));
                    if !show_chip {
                        continue;
                    }

                    let hue = parse_hex_color(&category_hue(cid)).unwrap_or(rgb_hex(0x8b95a7));
                    let cat_meta = category_by_id(cid);
                    let label_word = cat_meta.map_or(cid, |c| c.label);
                    let text = if count > 0 {
                        format!("● {label_word} {count}")
                    } else {
                        format!("● {label_word}")
                    };
                    let solo = is_exact_filter(&view.filters, &[cid]);
                    let colors = if solo {
                        BtnColors {
                            bg: rgb_hex(0x1e3558),
                            fg: brighten(hue, 35),
                            border: hue,
                        }
                    } else if enabled {
                        BtnColors {
                            bg: rgb_hex(0x131a2e),
                            fg: hue,
                            border: with_alpha(hue, 0.55),
                        }
                    } else {
                        BtnColors {
                            bg: rgb_hex(0x0d1120),
                            fg: rgb_hex(0x5d667a),
                            border: rgb_hex(0x232c42),
                        }
                    };
                    let tip = format!(
                        "{} — click to toggle, right-click to solo",
                        cat_meta.map_or(cid, |c| c.title)
                    );
                    let resp = mini_button(
                        ui,
                        hits,
                        &view.id,
                        &format!("chip-{cid}"),
                        &text,
                        m.font_tiny,
                        egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
                        colors,
                        m.hairline,
                        true,
                        &tip,
                    );
                    if resp.clicked() {
                        out.push(format!("wall.agent.filter {} toggle {cid}", view.id));
                    } else if resp.secondary_clicked() {
                        if solo {
                            out.push(format!("wall.agent.filter {} reset", view.id));
                        } else {
                            out.push(format!("wall.agent.filter {} only {cid}", view.id));
                        }
                    }
                }
            });
        });
}

pub(super) fn render_follow_tail_bar(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    rect: egui::Rect,
    unread_count: usize,
    m: CardMetrics,
) {
    let bar_resp = ui.interact(
        rect,
        egui::Id::new(("av_follow_tail_bar", &view.id)),
        egui::Sense::click(),
    );
    state
        .hit_rects
        .insert(format!("{}:follow-tail", view.id), rect);

    let hovered = bar_resp.hovered();
    let bg = if hovered {
        brighten(rgb_hex(0x132b20), 16)
    } else {
        rgb_hex(0x132b20)
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, bg);
    painter.line_segment(
        [
            egui::pos2(rect.min.x, rect.min.y + m.hairline * 0.5),
            egui::pos2(rect.max.x, rect.min.y + m.hairline * 0.5),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x2d664c)),
    );

    let text = if unread_count > 0 {
        format!("↓ follow live stream · {unread_count} new")
    } else {
        "↓ follow live stream".to_string()
    };
    let font = egui::FontId::proportional(m.font_small);
    // Structural: the follow bar is one fixed-height line under the stream.
    let trimmed = elide_line(&painter, &text, &font, (rect.width() - 8.0 * m.s).max(8.0));
    let g = painter.layout_no_wrap(trimmed, font, rgb_hex(0x8ef0b8));
    painter.galley(
        egui::pos2(
            rect.center().x - g.size().x * 0.5,
            rect.center().y - g.size().y * 0.5,
        ),
        g,
        rgb_hex(0x8ef0b8),
    );

    if bar_resp.clicked() {
        scroll_card_to_tail(state, &view.id);
    }
}

#[cfg(test)]
mod tests {
    use wall_core::config::AgentSide;

    use super::super::logic::EDGE_GRIP_PX;
    use super::super::test_support::{placement_at, run_frame, sample_descriptor};
    use super::super::{
        pick_side_screen_space, AgentViewCardInput, AgentViewPanelInput, AgentViewPanelState,
        PlacementUnits,
    };

    #[test]
    fn dragging_a_cards_outer_edge_dials_the_knob_that_sizes_it() {
        let ctx = egui::Context::default();
        let vp = egui::vec2(1280.0, 900.0);
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // A card 448 x 272 px over 56 x 34 world units: 8 px a unit.
        let card_on = |side: AgentSide| {
            let mut view = sample_descriptor("t1");
            view.side = side;
            AgentViewPanelInput {
                cards: vec![AgentViewCardInput {
                    view: std::sync::Arc::new(view),
                    placement: placement_at(400, 100, 448, 272, 1.0, true),
                    terminal_screen_rect: None,
                }],
                fullscreen: false,
                units: PlacementUnits::Points,
            }
        };

        // Beside its terminal on the right: the right edge, the width knob.
        let input = card_on(AgentSide::Right);
        let mut state = AgentViewPanelState::new();
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let strip = state.hit_rect("t1", "resize").expect("the card has a grip");
        assert_eq!((strip.right(), strip.width()), (848.0, EDGE_GRIP_PX));
        assert_eq!((strip.top(), strip.bottom()), (100.0, 372.0));
        let from = strip.center();
        let mut sent = Vec::new();
        sent.extend(
            run_frame(
                &ctx,
                vp,
                vec![egui::Event::PointerMoved(from)],
                &mut state,
                &input,
            )
            .0,
        );
        sent.extend(run_frame(&ctx, vp, vec![press(from, true)], &mut state, &input).0);
        assert!(sent.is_empty(), "{sent:?}");
        // 40 px outward is 5 world units on 56: each new value is sent
        // once, as the pointer reaches it.
        let step = |by: f32, state: &mut AgentViewPanelState| {
            run_frame(
                &ctx,
                vp,
                vec![egui::Event::PointerMoved(from + egui::vec2(by, 2.0))],
                state,
                &input,
            )
            .0
        };
        assert_eq!(
            step(20.0, &mut state),
            vec!["wall.config agentViewWidth 58.5"]
        );
        assert_eq!(
            step(40.0, &mut state),
            vec!["wall.config agentViewWidth 61"]
        );
        assert!(step(41.0, &mut state).is_empty());
        assert!(state.wants_pointer);
        let done = run_frame(
            &ctx,
            vp,
            vec![press(from + egui::vec2(41.0, 2.0), false)],
            &mut state,
            &input,
        )
        .0;
        assert!(done.is_empty(), "{done:?}");
        assert!(state.resize.is_none());

        // A double click on the edge puts the default back.
        let mut sent = Vec::new();
        for pressed in [true, false, true, false] {
            sent.extend(run_frame(&ctx, vp, vec![press(from, pressed)], &mut state, &input).0);
        }
        assert_eq!(sent, vec!["wall.config agentViewWidth default"]);

        // On the left it is the left edge, and dragging left grows it.
        let input = card_on(AgentSide::Left);
        let mut state = AgentViewPanelState::new();
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let strip = state.hit_rect("t1", "resize").unwrap();
        assert_eq!(strip.left(), 400.0);
        let from = strip.center();
        let _ = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(from)],
            &mut state,
            &input,
        );
        let _ = run_frame(&ctx, vp, vec![press(from, true)], &mut state, &input);
        let grew = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(from - egui::vec2(16.0, 0.0))],
            &mut state,
            &input,
        )
        .0;
        assert_eq!(grew, vec!["wall.config agentViewWidth 58"]);
        let _ = run_frame(
            &ctx,
            vp,
            vec![press(from - egui::vec2(16.0, 0.0), false)],
            &mut state,
            &input,
        );

        // Above its terminal: the top edge, the height knob, and up grows it.
        let input = card_on(AgentSide::Top);
        let mut state = AgentViewPanelState::new();
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let strip = state.hit_rect("t1", "resize").unwrap();
        assert_eq!(
            (strip.top(), strip.height(), strip.width()),
            (100.0, EDGE_GRIP_PX, 448.0)
        );
        let from = strip.center();
        let _ = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(from)],
            &mut state,
            &input,
        );
        let _ = run_frame(&ctx, vp, vec![press(from, true)], &mut state, &input);
        let grew = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(from - egui::vec2(0.0, 16.0))],
            &mut state,
            &input,
        )
        .0;
        assert_eq!(grew, vec!["wall.config agentViewHeight 36"]);
    }

    #[test]
    fn header_drag_picks_top_bottom_left_right_with_screen_y_down() {
        let term_rect =
            egui::Rect::from_min_max(egui::pos2(300.0, 200.0), egui::pos2(600.0, 400.0));
        assert_eq!(
            pick_side_screen_space(term_rect, egui::pos2(450.0, 120.0)),
            AgentSide::Top,
            "pointer above terminal (smaller screen y) picks Top"
        );
        assert_eq!(
            pick_side_screen_space(term_rect, egui::pos2(450.0, 480.0)),
            AgentSide::Bottom,
            "pointer below terminal (larger screen y) picks Bottom"
        );
        assert_eq!(
            pick_side_screen_space(term_rect, egui::pos2(210.0, 300.0)),
            AgentSide::Left
        );
        assert_eq!(
            pick_side_screen_space(term_rect, egui::pos2(690.0, 300.0)),
            AgentSide::Right
        );

        // End-to-end drag of header above terminal emits `wall.agent.side t1 top`.
        let ctx = egui::Context::default();
        let mut state = AgentViewPanelState::new();
        let vp = egui::vec2(1000.0, 700.0);
        let input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(sample_descriptor("t1")),
                placement: placement_at(610, 200, 240, 220, 1.0, true),
                terminal_screen_rect: Some(term_rect),
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let hdr = state.hit_rect("t1", "header").unwrap().center();
        let target = egui::pos2(450.0, 110.0);

        let _ = run_frame(
            &ctx,
            vp,
            vec![
                egui::Event::PointerMoved(hdr),
                egui::Event::PointerButton {
                    pos: hdr,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut state,
            &input,
        );
        let _ = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(target)],
            &mut state,
            &input,
        );
        let (out, _) = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerButton {
                pos: target,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &input,
        );
        assert_eq!(out, vec!["wall.agent.side t1 top"]);
    }

    #[test]
    fn edge_grip_double_click_resets_after_prior_click_elsewhere() {
        let ctx = egui::Context::default();
        let vp = egui::vec2(1280.0, 900.0);
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut view = sample_descriptor("t1");
        view.side = AgentSide::Right;
        let input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(view),
                placement: placement_at(400, 100, 448, 272, 1.0, true),
                terminal_screen_rect: None,
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };
        let mut state = AgentViewPanelState::new();
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let grip = state.hit_rect("t1", "resize").unwrap().center();

        // Click far away from the card's outer edge first.
        let elsewhere = egui::pos2(20.0, 20.0);
        let _ = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(elsewhere), press(elsewhere, true)],
            &mut state,
            &input,
        );
        let _ = run_frame(&ctx, vp, vec![press(elsewhere, false)], &mut state, &input);

        // Single click on the edge grip must not reset.
        let mut first = run_frame(
            &ctx,
            vp,
            vec![egui::Event::PointerMoved(grip), press(grip, true)],
            &mut state,
            &input,
        )
        .0;
        first.extend(run_frame(&ctx, vp, vec![press(grip, false)], &mut state, &input).0);
        assert!(first.is_empty(), "single click must not reset: {first:?}");

        // Second click on the edge grip (within 0.6 s of the click elsewhere -> egui count == 3)
        // must still reset the width knob to default.
        let mut second = run_frame(&ctx, vp, vec![press(grip, true)], &mut state, &input).0;
        second.extend(run_frame(&ctx, vp, vec![press(grip, false)], &mut state, &input).0);
        assert_eq!(second, vec!["wall.config agentViewWidth default"]);
    }
}
