//! Group headers, section headers, and terminal/agent entry rows for the sidebar.

use wall_core::chord::chord_label;
use wall_core::input::Platform;
use wall_core::sidebar::{EntryRow, GroupRow, SectionKind, SectionRow};

use super::super::{
    chrome_icon_btn, format_verb_line, keycaps_for_fonts, parse_hex_color, ChromeIcon,
};
use super::logic::{
    entry_tooltip, entry_whole_text, push_cmd, ENTRY_LINE1_OFFSET, ENTRY_LINE2_OFFSET, ENTRY_ROW_H,
    NAME_MIN_W, NAME_X, ROW_H, STALE_FADE,
};
use crate::panels::text::elide_galley;

/// The size of an entry's inline offer buttons (approve, deny, ...).
const OFFER_FONT_PX: f32 = 9.5;
use super::state::{
    SidebarState, BG_FOCUS, BG_HOVER, BG_ROW_DIV, FG_DIM, FG_FAINT, FG_FLEET, FG_FOCUS, FG_HEAD,
    FG_MODEL, FG_TEXT,
};
use super::widgets::{
    hold_close_btn, paint_entry_group_chip, paint_fleet_ship, paint_group_chip, paint_header_label,
    paint_row_marker, pointer_in, row_tool_btn,
};

pub(super) fn draw_group_row(
    ui: &mut egui::Ui,
    panel_w: f32,
    g: &GroupRow,
    collapsed: bool,
    platform: Platform,
    state: &mut SidebarState,
    out: &mut Vec<String>,
) {
    let (row_rect, _) = ui.allocate_exact_size(egui::vec2(panel_w, ROW_H), egui::Sense::hover());
    let pointer_in_row = pointer_in(ui, row_rect);

    if ui.is_rect_visible(row_rect) && pointer_in_row {
        ui.painter()
            .rect_filled(row_rect, egui::CornerRadius::ZERO, BG_HOVER);
    }

    let mut tool_interacted = false;
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(row_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row_ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
    row_ui.add_space(4.0);

    // Fold/unfold button (`▸` / `▾`).
    let chevron = if collapsed {
        ChromeIcon::ChevronRight
    } else {
        ChromeIcon::ChevronDown
    };
    let fold_resp = chrome_icon_btn(
        &mut row_ui,
        chevron,
        if collapsed { "unfold" } else { "fold" },
        false,
    );
    state.group_fold_rects.insert(g.id.clone(), fold_resp.rect);
    if fold_resp.clicked() {
        tool_interacted = true;
        state.toggle_group_collapsed(&g.id, g.collapsed);
        push_cmd(out, &g.collapse_cmd);
    }

    let tiled = g.cols_dec_cmd.is_some() && g.cols_inc_cmd.is_some();
    let tools_hit_w = if tiled {
        18.0 + 14.0 + 18.0 + 34.0 + 18.0 + 12.0
    } else {
        34.0 + 18.0 + 8.0
    };
    let visual_tools_w = if pointer_in_row { tools_hit_w } else { 6.0 };
    if ui.is_rect_visible(row_rect) {
        let chip_x = row_ui.cursor().min.x + 2.0;
        let color = parse_hex_color(g.color).unwrap_or(FG_FAINT);
        paint_group_chip(row_ui.painter(), chip_x, row_rect.center().y, color);
        let name_x = chip_x + 8.0;
        paint_header_label(
            row_ui.painter(),
            name_x,
            row_rect.center().y,
            row_rect.right() - visual_tools_w - name_x,
            &g.name,
            FG_HEAD,
            &[&g.count_label, &g.count_short],
        );
    }

    row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.add_space(6.0);
        let ungroup_tip = format!(
            "ungroup (members stay where they are) — {}",
            chord_label(platform, &["G"], true)
        );
        if row_tool_btn(ui, ChromeIcon::Ungroup, &ungroup_tip, false, pointer_in_row).clicked() {
            tool_interacted = true;
            push_cmd(out, &g.ungroup_cmd);
        }

        let layout_tip = if tiled {
            "freeform: members keep their own spots"
        } else {
            "tile: pack members in columns"
        };
        let (badge_rect, badge_resp) =
            ui.allocate_exact_size(egui::vec2(32.0, 18.0), egui::Sense::click());
        if pointer_in_row && ui.is_rect_visible(badge_rect) {
            if badge_resp.hovered() {
                ui.painter().rect_filled(
                    badge_rect,
                    egui::CornerRadius::same(4),
                    egui::Color32::from_rgb(0x23, 0x2a, 0x3a),
                );
            }
            let fg = if badge_resp.hovered() {
                egui::Color32::from_rgb(0xe6, 0xe9, 0xef)
            } else {
                egui::Color32::from_rgb(0x8b, 0x95, 0xa7)
            };
            ui.painter().text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                g.layout_badge,
                egui::FontId::monospace(11.0),
                fg,
            );
        }
        if pointer_in_row && badge_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let badge_resp = if pointer_in_row {
            badge_resp.on_hover_text(layout_tip)
        } else {
            badge_resp
        };
        if badge_resp.clicked() {
            tool_interacted = true;
            push_cmd(out, &g.toggle_layout_cmd);
        }

        if let (Some(dec_cmd), Some(inc_cmd)) = (&g.cols_dec_cmd, &g.cols_inc_cmd) {
            if row_tool_btn(ui, ChromeIcon::Plus, "more columns", false, pointer_in_row).clicked() {
                tool_interacted = true;
                push_cmd(out, inc_cmd);
            }
            let (cols_rect, cols_resp) =
                ui.allocate_exact_size(egui::vec2(12.0, 18.0), egui::Sense::hover());
            if pointer_in_row && ui.is_rect_visible(cols_rect) {
                ui.painter().text(
                    cols_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    g.columns.to_string(),
                    egui::FontId::monospace(11.0),
                    egui::Color32::from_rgb(0x8b, 0x95, 0xa7),
                );
                let _ = cols_resp.on_hover_text("columns");
            }
            if row_tool_btn(
                ui,
                ChromeIcon::Minus,
                "fewer columns",
                false,
                pointer_in_row,
            )
            .clicked()
            {
                tool_interacted = true;
                push_cmd(out, dec_cmd);
            }
        }
    });

    // Row click (outside fold chevron and tool buttons) frames the group.
    let body_hit = ui.interact(
        egui::Rect::from_min_max(
            egui::pos2(row_rect.left() + 24.0, row_rect.top()),
            egui::pos2(
                (row_rect.right() - tools_hit_w).max(row_rect.left() + 28.0),
                row_rect.bottom(),
            ),
        ),
        ui.make_persistent_id(("wall_sb_group_row", &g.id)),
        egui::Sense::click(),
    );
    if body_hit.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    // The label is cut to the row; the hover text is all of it.
    let body_hit = body_hit.on_hover_text(keycaps_for_fonts(&format!(
        "{} · {}",
        g.name, g.count_label
    )));
    // A right-click anywhere on the header (its tools too) opens the group's
    // menu where the pointer is, as on the canvas: rename, layout, ungroup...
    // A Ctrl+click is a right-click here too, as on the Mac.
    let ctrl_click = body_hit.clicked() && ui.input(|i| i.modifiers.ctrl);
    let right_click = ui.rect_contains_pointer(row_rect)
        && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary));
    if ctrl_click || right_click {
        if let Some(at) = ui.input(|i| i.pointer.interact_pos()) {
            push_cmd(
                out,
                &[
                    "wall.menu".to_string(),
                    "group".to_string(),
                    g.id.clone(),
                    (at.x.round() as i64).to_string(),
                    (at.y.round() as i64).to_string(),
                ],
            );
        }
    } else if body_hit.clicked() && !tool_interacted {
        push_cmd(out, &g.click_cmd);
    }
}

/// A plain header: `no group` in group mode, a host in host mode.
pub(super) fn draw_section_row(ui: &mut egui::Ui, panel_w: f32, s: &SectionRow) {
    let (row_rect, resp) = ui.allocate_exact_size(egui::vec2(panel_w, ROW_H), egui::Sense::hover());
    if ui.is_rect_visible(row_rect) {
        let name_color = match s.kind {
            SectionKind::Host if s.offline => egui::Color32::from_rgb(0xe3, 0xb3, 0x41),
            SectionKind::Host => FG_HEAD,
            SectionKind::NoGroup => egui::Color32::from_rgb(0x7c, 0x85, 0x96),
        };
        let left = row_rect.left() + 10.0;
        paint_header_label(
            ui.painter(),
            left,
            row_rect.center().y,
            row_rect.right() - 6.0 - left,
            &s.label,
            name_color,
            &[&s.count_label, &s.count_short],
        );
    }
    let tip = match s.kind {
        SectionKind::Host if s.offline => match s.error.as_deref().filter(|e| !e.is_empty()) {
            Some(err) => format!("{} · {} · {err}", s.label, s.count_label),
            None => format!("{} · {}", s.label, s.count_label),
        },
        SectionKind::Host if s.local => format!("{} · {} · this machine", s.label, s.count_label),
        _ => format!("{} · {}", s.label, s.count_label),
    };
    let _ = resp.on_hover_text(keycaps_for_fonts(&tip));
}

/// One row of the list: a terminal (with its tools on hover, and its agent's
/// status when it shows one) or an agent with no terminal on the wall.
#[expect(
    clippy::too_many_arguments,
    reason = "one row's inputs, each a plain value the caller already holds"
)]
pub(super) fn draw_entry_row(
    ui: &mut egui::Ui,
    panel_w: f32,
    e: &EntryRow,
    agents_stale: bool,
    platform: Platform,
    close_hold_ms: u64,
    state: &mut SidebarState,
    out: &mut Vec<String>,
) {
    let (row_rect, _) =
        ui.allocate_exact_size(egui::vec2(panel_w, ENTRY_ROW_H), egui::Sense::hover());
    let pointer_in_row = pointer_in(ui, row_rect);
    let line1_y = row_rect.top() + ENTRY_LINE1_OFFSET;
    let line2_y = row_rect.top() + ENTRY_LINE2_OFFSET;

    let tools_hit_w = match &e.terminal {
        Some(t) if t.leave_group_cmd.is_some() => 4.0 * 19.0 + 8.0,
        Some(_) => 3.0 * 19.0 + 8.0,
        None => 0.0,
    };
    let tools_shown = e.terminal.is_some() && pointer_in_row;
    let offers_on_line2 = e.terminal.is_some();
    struct InlineOffer {
        action: &'static str,
        fg: egui::Color32,
        bg: egui::Color32,
        verb: String,
        enabled: bool,
        tooltip: String,
    }
    let inline_offers: Vec<InlineOffer> = if let Some(a) = &e.agent {
        if let Some(offers) = &a.offers {
            let mut pills = Vec::new();
            let tool_known = !a.tool.is_empty();
            let expect_suffix = if tool_known {
                format!(
                    " --expect {}",
                    format_verb_line(std::slice::from_ref(&a.tool))
                )
            } else {
                String::new()
            };
            if offers.approve.ready {
                let verb = format!("wall.agent.approve {}{expect_suffix}", a.target);
                pills.push(InlineOffer {
                    action: "approve",
                    fg: if tool_known {
                        egui::Color32::from_rgb(0x6e, 0xe7, 0xa0)
                    } else {
                        FG_DIM
                    },
                    bg: if tool_known {
                        egui::Color32::from_rgb(0x14, 0x33, 0x24)
                    } else {
                        egui::Color32::from_rgb(0x16, 0x1a, 0x22)
                    },
                    tooltip: if tool_known {
                        verb.clone()
                    } else {
                        "cannot approve: waiting prompt tool is unknown".to_string()
                    },
                    verb,
                    enabled: tool_known,
                });
            }
            if offers.deny.ready {
                let verb = format!("wall.agent.deny {}{expect_suffix}", a.target);
                pills.push(InlineOffer {
                    action: "deny",
                    fg: if tool_known {
                        egui::Color32::from_rgb(0xe5, 0x53, 0x4b)
                    } else {
                        FG_DIM
                    },
                    bg: if tool_known {
                        egui::Color32::from_rgb(0x36, 0x18, 0x1a)
                    } else {
                        egui::Color32::from_rgb(0x16, 0x1a, 0x22)
                    },
                    tooltip: if tool_known {
                        verb.clone()
                    } else {
                        "cannot deny: waiting prompt tool is unknown".to_string()
                    },
                    verb,
                    enabled: tool_known,
                });
            }
            if pills.is_empty() && !offers_on_line2 && pointer_in_row {
                if offers.revive.ready {
                    let verb = format!("wall.agent.revive {}", a.target);
                    pills.push(InlineOffer {
                        action: "revive",
                        fg: egui::Color32::from_rgb(0x74, 0xb9, 0xff),
                        bg: egui::Color32::from_rgb(0x18, 0x24, 0x36),
                        tooltip: verb.clone(),
                        verb,
                        enabled: true,
                    });
                } else if offers.resume.ready {
                    let verb = format!("wall.agent.resume {}", a.target);
                    pills.push(InlineOffer {
                        action: "resume",
                        fg: egui::Color32::from_rgb(0x74, 0xb9, 0xff),
                        bg: egui::Color32::from_rgb(0x18, 0x24, 0x36),
                        tooltip: verb.clone(),
                        verb,
                        enabled: true,
                    });
                }
            }
            pills
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let offers_hit_w: f32 = if inline_offers.is_empty() {
        0.0
    } else {
        // Each button's label as drawn (sans, `OFFER_FONT_PX`) and its padding.
        inline_offers
            .iter()
            .map(|o| {
                ui.painter()
                    .layout_no_wrap(
                        o.action.to_string(),
                        egui::FontId::proportional(OFFER_FONT_PX),
                        egui::Color32::WHITE,
                    )
                    .size()
                    .x
                    + 14.0
            })
            .sum::<f32>()
            + 8.0
    };
    let line1_offers_w = if offers_on_line2 { 0.0 } else { offers_hit_w };
    let line2_offers_w = if offers_on_line2 { offers_hit_w } else { 0.0 };

    // Structural: an entry is two fixed lines in a dense list; whatever they cut, the row's
    // hover shows whole.
    let mut cut = false;
    if ui.is_rect_visible(row_rect) {
        if e.focused {
            ui.painter()
                .rect_filled(row_rect, egui::CornerRadius::ZERO, BG_FOCUS);
        } else if pointer_in_row {
            ui.painter()
                .rect_filled(row_rect, egui::CornerRadius::ZERO, BG_HOVER);
        }
        // Subtle bottom separator between padded entry rows.
        ui.painter().line_segment(
            [
                egui::pos2(row_rect.left() + 8.0, row_rect.bottom() - 0.5),
                egui::pos2(row_rect.right() - 8.0, row_rect.bottom() - 0.5),
            ],
            egui::Stroke::new(1.0, BG_ROW_DIV),
        );

        // A hidden terminal's row is dimmed whole.
        let fade = if e.hidden { 0.5 } else { 1.0 };
        // While the fleet feed is down, an agent's mark, fleet badge and status are
        // as they last were: dimmed further, so a frozen list never reads as live.
        let stale_agent = agents_stale && e.agent.is_some();
        let agent_fade = if stale_agent { fade * STALE_FADE } else { fade };
        if stale_agent {
            state.stale_rows_dimmed += 1;
        }
        if let Some(chip) = &e.chip {
            let color = parse_hex_color(chip.color).unwrap_or(FG_FAINT);
            paint_entry_group_chip(
                ui.painter(),
                row_rect.left() + 10.0,
                row_rect.top(),
                row_rect.bottom(),
                color.gamma_multiply(fade),
            );
        }
        paint_row_marker(
            ui.painter(),
            egui::pos2(row_rect.left() + 22.0, line1_y),
            e,
            agent_fade,
        );
        // In the fleet: the ship sits under the status dot, in the mark's
        // own column, so it never moves as the status word changes.
        if e.agent.is_some() {
            paint_fleet_ship(
                ui.painter(),
                egui::pos2(row_rect.left() + 22.0, line2_y),
                FG_FLEET.gamma_multiply(agent_fade),
            );
        }

        let name_x = row_rect.left() + NAME_X;
        // An agent with no terminal is all agent: its name dims with it.
        let name_fg = if e.hidden || !e.interactive || (stale_agent && e.is_agent_only()) {
            FG_DIM
        } else if e.focused {
            FG_FOCUS
        } else {
            FG_TEXT
        };
        let small = egui::FontId::monospace(10.5);
        let name_font = egui::FontId::monospace(12.5);
        // Approximate monospace name width in O(1) without shaping a throwaway galley per row
        // (`Monospace(12.5)` is ~7.5 px/char; clamped to NAME_MIN_W = 48 px anyway).
        let name_need = (e.name.chars().count() as f32 * 7.5).min(NAME_MIN_W);

        // Primary line (top): name on the left; `hidden` and agent status on the
        // right (yielding to hover tools or line-1 inline manager offer buttons).
        let right_edge = row_rect.right()
            - if tools_shown {
                tools_hit_w
            } else if line1_offers_w > 0.0 {
                line1_offers_w
            } else {
                8.0
            };
        let mut room = right_edge - name_x;
        let mut take = |galley: &std::sync::Arc<egui::Galley>, pad: f32| -> bool {
            let w = galley.size().x + pad + 6.0;
            if room - w >= name_need {
                room -= w;
                true
            } else {
                false
            }
        };

        let hidden_galley = e.hidden.then(|| {
            ui.painter()
                .layout_no_wrap("hidden".to_string(), small.clone(), FG_FAINT)
        });
        let hidden_galley = hidden_galley.filter(|g| take(g, 0.0));

        let status_galley = match (&e.agent, tools_shown) {
            (Some(a), false) => {
                let color = parse_hex_color(a.status.color())
                    .unwrap_or(egui::Color32::from_rgb(0x8b, 0x95, 0xa7))
                    .gamma_multiply(agent_fade);
                let galley =
                    ui.painter()
                        .layout_no_wrap(a.status.word().to_string(), small.clone(), color);
                take(&galley, 0.0).then_some((galley, color))
            }
            _ => None,
        };

        let mut x = right_edge;
        if let Some((galley, color)) = status_galley {
            x -= galley.size().x;
            ui.painter().galley(
                egui::pos2(x, line1_y - galley.size().y * 0.5),
                galley,
                color,
            );
            x -= 6.0;
        }
        if let Some(galley) = hidden_galley {
            x -= galley.size().x;
            ui.painter().galley(
                egui::pos2(x, line1_y - galley.size().y * 0.5),
                galley,
                FG_FAINT,
            );
        }

        let (name_galley, name_cut) =
            elide_galley(ui.painter(), &e.name, name_font, name_fg, room.max(20.0));
        cut |= name_cut;
        ui.painter().galley(
            egui::pos2(name_x, line1_y - name_galley.size().y * 0.5),
            name_galley,
            name_fg,
        );

        // Subtitle line (bottom): fleet badge + model (or `not in fleet`) on the
        // left; group pill and remote `@host` tag on the right (yielding to line-2
        // approve/deny pills on terminal-backed waiting agents).
        let sub_font = egui::FontId::monospace(10.0);
        let mut sub_right = row_rect.right()
            - if line2_offers_w > 0.0 {
                line2_offers_w
            } else {
                8.0
            };
        let sub_min_left = 76.0_f32;

        // 1) Group info pill on the subtitle row (in both group and host modes).
        if let Some(chip) = &e.chip {
            let color = parse_hex_color(chip.color)
                .unwrap_or(FG_FAINT)
                .gamma_multiply(fade);
            let pad = 4.0_f32;
            let avail_for_group = (sub_right - name_x - sub_min_left - 2.0 * pad - 6.0).min(80.0);
            if avail_for_group >= 24.0 {
                let (galley, chip_cut) = elide_galley(
                    ui.painter(),
                    &chip.name,
                    sub_font.clone(),
                    color,
                    avail_for_group,
                );
                cut |= chip_cut;
                let pill_w = galley.size().x + 2.0 * pad;
                let pill_left = sub_right - pill_w;
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(pill_left, line2_y - 6.5),
                        egui::pos2(sub_right, line2_y + 6.5),
                    ),
                    egui::CornerRadius::same(3),
                    color.gamma_multiply(0.16),
                );
                ui.painter().galley(
                    egui::pos2(pill_left + pad, line2_y - galley.size().y * 0.5),
                    galley,
                    color,
                );
                sub_right = pill_left - 6.0;
            }
        }

        // 2) Remote host tag (`@host`) beside the group pill in group mode.
        if let Some(host) = &e.host_tag {
            let avail_for_host = (sub_right - name_x - sub_min_left - 6.0).min(78.0);
            if avail_for_host >= 24.0 {
                let host_color = FG_FAINT.gamma_multiply(fade);
                let (galley, host_cut) = elide_galley(
                    ui.painter(),
                    &format!("@{host}"),
                    sub_font.clone(),
                    host_color,
                    avail_for_host,
                );
                cut |= host_cut;
                let host_x = sub_right - galley.size().x;
                ui.painter().galley(
                    egui::pos2(host_x, line2_y - galley.size().y * 0.5),
                    galley,
                    host_color,
                );
                sub_right = host_x - 6.0;
            }
        }

        // 3) The model on the left of the subtitle row (fleet membership is
        //    the ship on the line above; a row without one is not in the fleet).
        let sub_x = name_x;
        let model_avail = (sub_right - sub_x).max(0.0);
        if let (Some(a), true) = (&e.agent, model_avail >= 16.0) {
            if let Some(model_label) = a.model_label() {
                let model_color = if !a.model.is_empty() {
                    FG_MODEL.gamma_multiply(agent_fade)
                } else {
                    FG_DIM.gamma_multiply(agent_fade)
                };
                let (model_galley, model_cut) = elide_galley(
                    ui.painter(),
                    model_label,
                    sub_font.clone(),
                    model_color,
                    model_avail,
                );
                cut |= model_cut;
                ui.painter().galley(
                    egui::pos2(sub_x, line2_y - model_galley.size().y * 0.5),
                    model_galley,
                    model_color,
                );
            }
        }
    }

    let mut tool_interacted = false;
    if !inline_offers.is_empty() {
        if let Some(a) = &e.agent {
            let offers_rect = if offers_on_line2 {
                egui::Rect::from_min_max(
                    egui::pos2(row_rect.left(), row_rect.top() + 21.0),
                    egui::pos2(row_rect.right(), row_rect.bottom() - 2.0),
                )
            } else {
                egui::Rect::from_min_max(
                    egui::pos2(row_rect.left(), row_rect.top() + 3.0),
                    egui::pos2(row_rect.right(), row_rect.top() + 22.0),
                )
            };
            let mut row_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(offers_rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            row_ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0);
            row_ui.add_space(6.0);
            for offer in inline_offers.iter().rev() {
                let btn = egui::Button::new(
                    egui::RichText::new(offer.action)
                        .font(egui::FontId::proportional(OFFER_FONT_PX))
                        .color(offer.fg),
                )
                .fill(offer.bg)
                .stroke(egui::Stroke::new(1.0, offer.fg))
                .corner_radius(egui::CornerRadius::same(3));
                let resp = row_ui.add_enabled(offer.enabled, btn);
                let resp = if offer.enabled {
                    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(offer.tooltip.as_str())
                } else {
                    resp.on_disabled_hover_text(offer.tooltip.as_str())
                        .on_hover_text(offer.tooltip.as_str())
                };
                state
                    .agent_offer_rects
                    .insert((a.target.clone(), offer.action), resp.rect);
                if offer.enabled && resp.clicked() {
                    tool_interacted = true;
                    out.push(offer.verb.clone());
                }
            }
        }
    }
    if let Some(t) = &e.terminal {
        let tools_rect = egui::Rect::from_min_max(
            egui::pos2(row_rect.left(), row_rect.top() + 4.0),
            egui::pos2(row_rect.right(), row_rect.top() + 22.0),
        );
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(tools_rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        row_ui.spacing_mut().item_spacing = egui::vec2(1.0, 0.0);
        row_ui.add_space(6.0);

        let (held_active, close_fired) = hold_close_btn(
            &mut row_ui,
            &t.id,
            close_hold_ms,
            pointer_in_row,
            &mut state.hold_close,
            &mut state.hold_close_latched,
        );
        if held_active {
            tool_interacted = true;
        }
        if close_fired {
            push_cmd(out, &t.close_cmd);
        }

        let (vis_icon, vis_tip) = if e.hidden {
            (
                ChromeIcon::ShowCircle,
                "show it, at its own spot".to_string(),
            )
        } else {
            (
                ChromeIcon::HideDash,
                format!(
                    "hide it (it keeps running) — {}",
                    chord_label(platform, &["-"], false)
                ),
            )
        };
        if row_tool_btn(&mut row_ui, vis_icon, &vis_tip, false, pointer_in_row).clicked() {
            tool_interacted = true;
            push_cmd(out, &t.visibility_cmd);
        }

        if let Some(leave_cmd) = &t.leave_group_cmd {
            if row_tool_btn(
                &mut row_ui,
                ChromeIcon::LeaveGroup,
                "take it out of its group",
                false,
                pointer_in_row,
            )
            .clicked()
            {
                tool_interacted = true;
                push_cmd(out, leave_cmd);
            }
        }

        let agent_tip = format!("agent view ({})", chord_label(platform, &["A"], false));
        if row_tool_btn(
            &mut row_ui,
            ChromeIcon::AgentView,
            &agent_tip,
            t.agent_view_open,
            pointer_in_row,
        )
        .clicked()
        {
            tool_interacted = true;
            push_cmd(out, &t.agent_toggle_cmd);
        }
    }

    // The row outside its tools: a terminal's reveals it, an agent's attaches.
    let click_right =
        (row_rect.right() - tools_hit_w.max(offers_hit_w)).max(row_rect.left() + 20.0);
    let row_id = match (&e.terminal, &e.agent) {
        (Some(t), _) => ui.make_persistent_id(("wall_sb_term_row", &t.id)),
        (None, Some(a)) => ui.make_persistent_id(("wall_sb_agent_row", &a.target)),
        (None, None) => ui.make_persistent_id(("wall_sb_row", &e.name)),
    };
    let row_hit = ui.interact(
        egui::Rect::from_min_max(row_rect.min, egui::pos2(click_right, row_rect.bottom())),
        row_id,
        egui::Sense::click(),
    );
    match (&e.terminal, &e.agent) {
        (Some(t), _) => {
            state.term_row_rects.insert(t.id.clone(), row_hit.rect);
        }
        (None, Some(a)) => {
            state.agent_row_rects.insert(a.target.clone(), row_hit.rect);
        }
        (None, None) => {}
    }
    if e.interactive && row_hit.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let mut tooltip = entry_tooltip(e);
    if cut {
        // What the row cut, whole, above whatever else it says.
        let whole = entry_whole_text(e);
        tooltip = if tooltip.is_empty() {
            whole
        } else {
            format!("{whole}\n{tooltip}")
        };
    }
    let row_hit = if tooltip.is_empty() {
        row_hit
    } else {
        row_hit.on_hover_text(keycaps_for_fonts(&tooltip))
    };
    // A right-click anywhere on the row (its tools too) opens its menu
    // where the pointer is: a terminal's own menu, as on the canvas, or an
    // agent's. A Ctrl+click is a right-click here as it is there, as on the Mac.
    let ctrl_click = row_hit.clicked() && ui.input(|i| i.modifiers.ctrl);
    let right_click = ui.rect_contains_pointer(row_rect)
        && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary));
    if (ctrl_click || right_click) && !e.menu_cmd.is_empty() {
        if let Some(at) = ui.input(|i| i.pointer.interact_pos()) {
            let mut cmd = e.menu_cmd.clone();
            cmd.push((at.x.round() as i64).to_string());
            cmd.push((at.y.round() as i64).to_string());
            push_cmd(out, &cmd);
        }
    } else if row_hit.clicked() && !tool_interacted {
        push_cmd(out, &e.click_cmd);
    }
}

#[cfg(test)]
mod tests {
    use wall_core::dock::{dock_layout, DockPanel, DockSide, DockState};
    use wall_core::input::Platform;
    use wall_core::sidebar::{
        build_sidebar, BusAgentInput, BusSnapshot, SidebarInput as CoreSidebarInput, SidebarMode,
        SidebarTerminal,
    };

    use super::super::test_support::{click_at, press_at, sample_sidebar_input, settle};
    use super::super::{show, sidebar_dock_rect, SidebarInput, SidebarState};

    #[test]
    fn a_right_click_on_a_row_asks_for_its_menu_where_the_pointer_is() {
        let ctx = egui::Context::default();
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut state = SidebarState::new(true, DockSide::Left);
        let input = sample_sidebar_input(vp, SidebarMode::Group);
        let mut out = Vec::new();
        settle(&ctx, vp, 1.0, &mut state, &input, &mut out);
        assert!(out.is_empty());
        let right = egui::PointerButton::Secondary;
        let plain = egui::Modifiers::NONE;

        // A terminal's row: its own menu, by its id, at the pointer.
        let t1 = state.term_row_rects["t1"].center();
        assert_eq!(
            press_at(&ctx, t1, right, plain, 2.0, &mut state, &input),
            vec![format!(
                "wall.menu row t1 {} {}",
                t1.x.round(),
                t1.y.round()
            )]
        );
        // A hidden terminal's row has one too: it is the only place it has.
        let t2 = state.term_row_rects["t2"].center();
        assert_eq!(
            press_at(&ctx, t2, right, plain, 3.0, &mut state, &input),
            vec![format!(
                "wall.menu row t2 {} {}",
                t2.x.round(),
                t2.y.round()
            )]
        );
        // Anywhere on the row counts, its tools at the right end too.
        let over_tools = egui::pos2(240.0, t1.y);
        assert!(!state.term_row_rects["t1"].contains(over_tools));
        assert_eq!(
            press_at(&ctx, over_tools, right, plain, 4.0, &mut state, &input),
            vec![format!("wall.menu row t1 240 {}", t1.y.round())]
        );

        // An agent with no terminal on the wall: the agent's menu, by its name.
        let (target, rect) = state
            .agent_row_rects
            .iter()
            .find(|(k, _)| k.starts_with("lead"))
            .map(|(k, r)| (k.clone(), *r))
            .expect("lead has a row of its own");
        let at = rect.center();
        assert_eq!(
            press_at(&ctx, at, right, plain, 5.0, &mut state, &input),
            vec![format!(
                "wall.menu agent {target} {} {}",
                at.x.round(),
                at.y.round()
            )]
        );

        // A plain click is still the row's own: reveal, or attach.
        let left = egui::PointerButton::Primary;
        assert_eq!(
            press_at(&ctx, t1, left, plain, 6.0, &mut state, &input),
            vec!["wall.reveal t1"]
        );
        assert_eq!(
            press_at(&ctx, at, left, plain, 7.0, &mut state, &input),
            vec![format!("wall.attach {target}")]
        );
        // Ctrl+click is the right-click it is on the canvas, on every platform.
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..egui::Modifiers::NONE
        };
        assert_eq!(
            press_at(&ctx, t1, left, ctrl, 8.0, &mut state, &input),
            vec![format!(
                "wall.menu row t1 {} {}",
                t1.x.round(),
                t1.y.round()
            )]
        );
        let other = SidebarInput {
            platform: Platform::Other,
            ..input.clone()
        };
        assert_eq!(
            press_at(&ctx, t1, left, ctrl, 9.0, &mut state, &other),
            vec![format!(
                "wall.menu row t1 {} {}",
                t1.x.round(),
                t1.y.round()
            )]
        );

        // A group's header: the group's menu (rename, layout, ungroup...), and
        // a Ctrl+click there too, rather than framing the group.
        let header = state.group_fold_rects["g1"].center() + egui::vec2(60.0, 0.0);
        let group_menu = vec![format!(
            "wall.menu group g1 {} {}",
            header.x.round(),
            header.y.round()
        )];
        assert_eq!(
            press_at(&ctx, header, right, plain, 10.0, &mut state, &input),
            group_menu
        );
        assert_eq!(
            press_at(&ctx, header, left, ctrl, 10.5, &mut state, &input),
            group_menu
        );
        // Beside the panel, a right-click asks for nothing.
        let outside = egui::pos2(600.0, t1.y);
        assert!(press_at(&ctx, outside, right, plain, 11.0, &mut state, &input).is_empty());
    }

    #[test]
    fn sidebar_agent_offer_pills_emit_first_class_approve_and_deny_verbs() {
        use wall_core::fleet::{AgentOffers, OfferState};

        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1280.0, 800.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let mut state = SidebarState::new(true, DockSide::Left);

        let model = build_sidebar(&CoreSidebarInput {
            terminals: Vec::new(),
            groups: Vec::new(),
            collapsed_groups: std::collections::BTreeSet::new(),
            focused_id: None,
            bus: BusSnapshot {
                host: "mac".into(),
                agents: vec![BusAgentInput {
                    name: "gate".into(),
                    host: "linux".into(),
                    status: "waiting".into(),
                    tool: "Bash".into(),
                    live: true,
                    offers: Some(AgentOffers {
                        approve: OfferState::ready(),
                        deny: OfferState::ready(),
                        cleanup: OfferState::ready(),
                        ..AgentOffers::default()
                    }),
                    ..BusAgentInput::default()
                }],
                ..BusSnapshot::default()
            },
            mode: SidebarMode::Host,
        });
        let dock = dock_layout(&DockState {
            sidebar: DockPanel::new(true, DockSide::Left),
            ..DockState::default()
        });
        let input = SidebarInput {
            model,
            dock_rect: sidebar_dock_rect(vp, DockSide::Left, &dock),
            platform: Platform::Mac,
            close_hold_ms: 800,
        };

        let mut out = Vec::new();
        settle(&ctx, vp, 0.1, &mut state, &input, &mut out);
        let approve_rect = *state
            .agent_offer_rects
            .get(&("gate@linux".to_string(), "approve"))
            .expect("approve offer pill rendered for waiting agent");
        let deny_rect = *state
            .agent_offer_rects
            .get(&("gate@linux".to_string(), "deny"))
            .expect("deny offer pill rendered for waiting agent");

        click_at(
            &ctx,
            vp_size,
            approve_rect.center(),
            0.2,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.agent.approve gate@linux --expect Bash"]);

        out.clear();
        click_at(
            &ctx,
            vp_size,
            deny_rect.center(),
            0.3,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.agent.deny gate@linux --expect Bash"]);

        // V2: When `tool` is empty on a waiting agent, approve/deny pills are disabled and clicking
        // them emits zero verbs (preventing unguarded approve/deny).
        let unknown_model = build_sidebar(&CoreSidebarInput {
            terminals: Vec::new(),
            groups: Vec::new(),
            collapsed_groups: std::collections::BTreeSet::new(),
            focused_id: None,
            bus: BusSnapshot {
                host: "mac".into(),
                agents: vec![BusAgentInput {
                    name: "mystery".into(),
                    host: "linux".into(),
                    status: "waiting".into(),
                    tool: String::new(),
                    live: true,
                    offers: Some(AgentOffers {
                        approve: OfferState::ready(),
                        deny: OfferState::ready(),
                        ..AgentOffers::default()
                    }),
                    ..BusAgentInput::default()
                }],
                ..BusSnapshot::default()
            },
            mode: SidebarMode::Host,
        });
        let unknown_input = SidebarInput {
            model: unknown_model,
            ..input
        };
        let mut unknown_state = SidebarState::new(true, DockSide::Left);
        out.clear();
        settle(&ctx, vp, 0.4, &mut unknown_state, &unknown_input, &mut out);
        let disabled_approve = *unknown_state
            .agent_offer_rects
            .get(&("mystery@linux".to_string(), "approve"))
            .expect("disabled approve pill should still render with tooltip");
        click_at(
            &ctx,
            vp_size,
            disabled_approve.center(),
            0.5,
            &mut unknown_state,
            &unknown_input,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "clicking disabled unknown-tool approve pill must emit zero verbs: {out:?}"
        );
    }

    /// P3 + F1: A waiting agent that ALREADY has a terminal on the wall keeps its approve/deny
    /// pills visible and clickable even while the row is hovered (never vanishing behind hover
    /// tools), and passes `--expect <tool>` from `AgentRecord.tool`.
    #[test]
    fn terminal_backed_waiting_agent_keeps_clickable_approve_deny_with_expect_on_hover() {
        use wall_core::fleet::{AgentOffers, OfferState};

        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1280.0, 800.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let mut state = SidebarState::new(true, DockSide::Left);

        let model = build_sidebar(&CoreSidebarInput {
            terminals: vec![SidebarTerminal {
                id: "gx-coder".to_string(),
                name: "coder".to_string(),
                group: None,
                hidden: false,
                attached: Some("coder@mac".to_string()),
                agent_view_open: false,
            }],
            groups: Vec::new(),
            collapsed_groups: std::collections::BTreeSet::new(),
            focused_id: Some("gx-coder".into()),
            bus: BusSnapshot {
                host: "mac".into(),
                agents: vec![BusAgentInput {
                    name: "coder".into(),
                    host: "mac".into(),
                    status: "waiting".into(),
                    tool: "Bash".into(),
                    live: true,
                    offers: Some(AgentOffers {
                        approve: OfferState::ready(),
                        deny: OfferState::ready(),
                        cleanup: OfferState::ready(),
                        ..AgentOffers::default()
                    }),
                    ..BusAgentInput::default()
                }],
                ..BusSnapshot::default()
            },
            mode: SidebarMode::Host,
        });
        let dock = dock_layout(&DockState {
            sidebar: DockPanel::new(true, DockSide::Left),
            ..DockState::default()
        });
        let input = SidebarInput {
            model,
            dock_rect: sidebar_dock_rect(vp, DockSide::Left, &dock),
            platform: Platform::Mac,
            close_hold_ms: 800,
        };

        let mut out = Vec::new();
        settle(&ctx, vp, 0.1, &mut state, &input, &mut out);
        let approve_rect = *state
            .agent_offer_rects
            .get(&("coder@mac".to_string(), "approve"))
            .expect("terminal-backed waiting agent must show approve pill");
        let deny_rect = *state
            .agent_offer_rects
            .get(&("coder@mac".to_string(), "deny"))
            .expect("terminal-backed waiting agent must show deny pill");

        // Hover directly over the row (turning on terminal hover tools) — approve/deny MUST stay!
        let hover_raw = egui::RawInput {
            screen_rect: Some(vp),
            time: Some(0.15),
            events: vec![egui::Event::PointerMoved(approve_rect.center())],
            ..egui::RawInput::default()
        };
        let _ = crate::ui::headless_pass(&ctx, hover_raw, |ui| {
            show(ui.ctx(), &mut state, &input, &mut out);
        });
        assert!(
            state
                .agent_offer_rects
                .contains_key(&("coder@mac".to_string(), "approve")),
            "approve pill must not vanish when hovering a terminal-backed agent row"
        );

        click_at(
            &ctx,
            vp_size,
            approve_rect.center(),
            0.2,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.agent.approve coder@mac --expect Bash"]);

        out.clear();
        click_at(
            &ctx,
            vp_size,
            deny_rect.center(),
            0.3,
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.agent.deny coder@mac --expect Bash"]);
    }

    /// t96 cut 2: an entry's two lines are structural; what they cut, the row's hover shows
    /// whole (its name and its group).
    #[test]
    fn a_cut_entry_hovers_its_whole_name_and_group() {
        let ctx = crate::test_support::make_ctx();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let long = "a-server-name-far-longer-than-the-sidebar-has-room-for-on-one-line";
        let mut core = super::super::test_support::sample_core_input(SidebarMode::Group);
        core.terminals[0].name = long.to_string();
        let input = super::super::test_support::sidebar_input_of(vp, &core);
        let mut state = SidebarState::new(true, DockSide::Left);
        let mut out = Vec::new();
        settle(&ctx, vp, 1.0, &mut state, &input, &mut out);
        let row = state.term_row_rects["t1"].center();
        let mut texts = Vec::new();
        for k in 0..4 {
            let full = crate::ui::headless_pass(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(vp),
                    time: Some(2.0 + f64::from(k) * 0.1),
                    events: vec![egui::Event::PointerMoved(row)],
                    ..egui::RawInput::default()
                },
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            texts = crate::test_support::collect_shape_texts(&full.shapes);
        }
        let whole = format!("{long}\nBackend");
        assert!(
            texts.iter().any(|t| t.contains(&whole)),
            "no hover with {whole:?}: {texts:#?}"
        );
    }
}
