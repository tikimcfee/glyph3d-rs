//! Sidebar micro-widgets: tool buttons, hold-to-close ring, vector marks, header labels, and mode toggle.

use std::f32::consts::TAU;

use wall_core::sidebar::{EntryRow, SidebarMode};

use super::super::{
    layout_elided, paint_chrome_icon, parse_hex_color, sanitize_egui_text, ChromeIcon,
};
use super::logic::{push_cmd, SHIP_W};
use super::state::{SidebarState, FG_FAINT, FG_TEXT};

/// Non-focusable `18x18` row tool button that is always allocated for hit-testing
/// (`visibility: hidden` until hovered, so trackpad tap-to-click hits on the first
/// frame without shifting row text width).
pub(super) fn row_tool_btn(
    ui: &mut egui::Ui,
    icon: ChromeIcon,
    tooltip: &str,
    active: bool,
    visible: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
    if visible && ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if active || hovered {
            let bg = if active {
                egui::Color32::from_rgb(0x1d, 0x23, 0x30)
            } else {
                egui::Color32::from_rgb(0x23, 0x2a, 0x3a)
            };
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(4), bg);
        }
        let fg = if active || hovered {
            egui::Color32::from_rgb(0xe6, 0xe9, 0xef)
        } else {
            egui::Color32::from_rgb(0x8b, 0x95, 0xa7)
        };
        paint_chrome_icon(ui.painter(), rect, icon, fg);
    }
    if visible && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if visible {
        resp.on_hover_text(sanitize_egui_text(tooltip))
    } else {
        resp
    }
}

/// Paint a `HoldClose` `18x18` button (`Sidebar.jsx:10-17` + `holdPress.js`):
/// holding primary press over `hold_ms` fills a `#e5534b` progress arc around `×`
/// and returns `true` once completed.
pub(super) fn hold_close_btn(
    ui: &mut egui::Ui,
    term_id: &str,
    hold_ms: u64,
    visible: bool,
    hold_slot: &mut Option<(String, f64)>,
) -> (bool, bool) {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click_and_drag());
    let now = ui.ctx().input(|i| i.time);
    let primary_down = ui.ctx().input(|i| i.pointer.primary_down());
    let pointer_over = ui
        .ctx()
        .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
        .is_some_and(|p| rect.contains(p));

    let mut interacted = false;
    let mut fired = false;

    if (resp.is_pointer_button_down_on() || (primary_down && pointer_over && resp.hovered()))
        && pointer_over
    {
        interacted = true;
        let start = match hold_slot {
            Some((id, t0)) if id == term_id => *t0,
            _ => {
                *hold_slot = Some((term_id.to_string(), now));
                now
            }
        };
        let need_secs = (hold_ms as f64) / 1000.0;
        let progress = if need_secs <= 0.0 {
            1.0
        } else {
            ((now - start) / need_secs).clamp(0.0, 1.0)
        };

        if ui.is_rect_visible(rect) {
            ui.painter().rect_filled(
                rect,
                egui::CornerRadius::same(4),
                egui::Color32::from_rgb(0x23, 0x2a, 0x3a),
            );
            paint_chrome_icon(
                ui.painter(),
                rect,
                ChromeIcon::Close,
                egui::Color32::from_rgb(0xe6, 0xe9, 0xef),
            );
            if progress > 0.0 {
                let steps = ((progress * 28.0).ceil() as usize).max(2);
                let center = rect.center();
                let radius = 7.6_f32;
                let pts: Vec<egui::Pos2> = (0..=steps)
                    .map(|k| {
                        let frac = (k as f32) / (steps as f32);
                        let angle = -std::f32::consts::FRAC_PI_2 + (progress as f32) * TAU * frac;
                        egui::pos2(
                            center.x + radius * angle.cos(),
                            center.y + radius * angle.sin(),
                        )
                    })
                    .collect();
                ui.painter().add(egui::Shape::line(
                    pts,
                    egui::Stroke::new(1.6, egui::Color32::from_rgb(0xe5, 0x53, 0x4b)),
                ));
            }
        }

        if progress >= 1.0 {
            *hold_slot = None;
            fired = true;
        } else {
            ui.ctx().request_repaint();
        }
    } else {
        if hold_slot.as_ref().is_some_and(|(id, _)| id == term_id) {
            *hold_slot = None;
        }
        if resp.clicked() && hold_ms == 0 {
            interacted = true;
            fired = true;
        }
        if visible && ui.is_rect_visible(rect) {
            if resp.hovered() {
                ui.painter().rect_filled(
                    rect,
                    egui::CornerRadius::same(4),
                    egui::Color32::from_rgb(0x23, 0x2a, 0x3a),
                );
            }
            let fg = if resp.hovered() {
                egui::Color32::from_rgb(0xe6, 0xe9, 0xef)
            } else {
                egui::Color32::from_rgb(0x8b, 0x95, 0xa7)
            };
            paint_chrome_icon(ui.painter(), rect, ChromeIcon::Close, fg);
        }
    }

    if visible && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if visible {
        let _ = resp.on_hover_text("hold to close (kills the shell)");
    }
    (interacted, fired)
}

pub(super) fn pointer_in(ui: &egui::Ui, rect: egui::Rect) -> bool {
    ui.ctx()
        .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
        .is_some_and(|p| rect.contains(p))
}

/// A group's chip: a short bar in its colour, on its header.
pub(super) fn paint_group_chip(
    painter: &egui::Painter,
    x: f32,
    center_y: f32,
    color: egui::Color32,
) {
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(x, center_y - 6.0),
            egui::pos2(x + 3.0, center_y + 6.0),
        ),
        egui::CornerRadius::same(1),
        color,
    );
}

/// Taller vertical group accent bar spanning both lines of a member's entry row.
pub(super) fn paint_entry_group_chip(
    painter: &egui::Painter,
    x: f32,
    row_top: f32,
    row_bottom: f32,
    color: egui::Color32,
) {
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(x, row_top + 6.0),
            egui::pos2(x + 3.0, row_bottom - 6.0),
        ),
        egui::CornerRadius::same(1),
        color,
    );
}

/// A header's label: the name, then its count by host, dimmer and smaller.
/// `counts` are the forms of the count, longest first
/// (`"3 (laptop-2 2, workstation 1)"`, then `"laptop-2 2, workstation 1"`).
/// The first of these that fits beside the name is drawn: each form after a
/// `·`, then the last with no `·`; when none fits, that is cut with `…` (the
/// header's hover text has all of it). 248 px does not hold the long form
/// for two hosts with nine-letter names, and holds the short one for a group
/// name of up to seven letters.
pub(super) fn paint_header_label(
    painter: &egui::Painter,
    left: f32,
    center_y: f32,
    max_w: f32,
    name: &str,
    name_color: egui::Color32,
    counts: &[&str],
) {
    let name_galley = layout_elided(
        painter,
        name,
        egui::FontId::monospace(12.5),
        name_color,
        max_w.max(16.0),
    );
    let name_w = name_galley.size().x;
    painter.galley(
        egui::pos2(left, center_y - name_galley.size().y * 0.5),
        name_galley,
        name_color,
    );
    let rest = max_w - name_w - 5.0;
    if rest >= 24.0 {
        let font = egui::FontId::monospace(10.0);
        let shortest = counts.last().copied().unwrap_or_default();
        let forms = counts
            .iter()
            .map(|count| format!("· {count}"))
            .chain(std::iter::once(shortest.to_string()));
        let mut whole = None;
        for form in forms {
            let galley = painter.layout_no_wrap(form, font.clone(), FG_FAINT);
            if galley.size().x <= rest {
                whole = Some(galley);
                break;
            }
        }
        let count_galley =
            whole.unwrap_or_else(|| layout_elided(painter, shortest, font, FG_FAINT, rest));
        painter.galley(
            egui::pos2(
                left + name_w + 5.0,
                center_y - count_galley.size().y * 0.5 + 0.5,
            ),
            count_galley,
            FG_FAINT,
        );
    }
}

/// The fleet mark drawn before an agent's status: a small ship, nose up and
/// to the right, centred on `center`. A row without it is not in the fleet.
pub(super) fn paint_fleet_ship(painter: &egui::Painter, center: egui::Pos2, color: egui::Color32) {
    // Drawn in a unit frame along the ship's axis, then turned 45° (nose to
    // the upper right) and scaled to the mark's size.
    let s = SHIP_W * 0.5;
    let (sin, cos) = std::f32::consts::FRAC_PI_4.sin_cos();
    let at = |x: f32, y: f32| {
        // x along the ship (nose +), y across it.
        let (wx, wy) = (x * cos - y * sin, -(x * sin + y * cos));
        egui::pos2(center.x + wx * s, center.y + wy * s)
    };
    let hull = vec![
        at(1.0, 0.0),
        at(0.35, 0.32),
        at(-0.55, 0.32),
        at(-0.55, -0.32),
        at(0.35, -0.32),
    ];
    painter.add(egui::Shape::convex_polygon(hull, color, egui::Stroke::NONE));
    for side in [1.0f32, -1.0] {
        let fin = vec![
            at(-0.15, 0.3 * side),
            at(-0.75, 0.75 * side),
            at(-0.6, 0.3 * side),
        ];
        let fin = if side > 0.0 {
            fin
        } else {
            fin.into_iter().rev().collect()
        };
        painter.add(egui::Shape::convex_polygon(fin, color, egui::Stroke::NONE));
    }
    // The flame, faint.
    painter.line_segment(
        [at(-0.65, 0.0), at(-1.0, 0.0)],
        egui::Stroke::new(1.2, color.gamma_multiply(0.55)),
    );
}

/// The mark before a row's name. An agent's is a dot in its status colour,
/// filled when a terminal on the wall shows it and a ring when none does (the
/// old "on wall" tag); a terminal with no agent gets a faint prompt.
pub(super) fn paint_row_marker(
    painter: &egui::Painter,
    center: egui::Pos2,
    e: &EntryRow,
    fade: f32,
) {
    match &e.agent {
        Some(a) => {
            let color = parse_hex_color(a.status.color())
                .unwrap_or(egui::Color32::from_rgb(0x8b, 0x95, 0xa7))
                .gamma_multiply(fade);
            if a.on_wall.is_some() {
                painter.circle_filled(center, 3.5, color);
            } else {
                painter.circle_stroke(center, 3.0, egui::Stroke::new(1.3, color));
            }
        }
        None => {
            let stroke = egui::Stroke::new(1.3, FG_FAINT.gamma_multiply(fade));
            let tip = egui::pos2(center.x + 1.8, center.y);
            painter.line_segment([egui::pos2(center.x - 1.8, center.y - 3.0), tip], stroke);
            painter.line_segment([egui::pos2(center.x - 1.8, center.y + 3.0), tip], stroke);
        }
    }
}

/// The header's `group | host` switch: the lit half is how the list is
/// sectioned, and a click on the other runs `wall.sidebar mode <it>`.
pub(super) fn draw_mode_toggle(
    ui: &mut egui::Ui,
    right: f32,
    center_y: f32,
    mode: SidebarMode,
    state: &mut SidebarState,
    out: &mut Vec<String>,
) -> f32 {
    // Small enough that the title beside it is drawn whole at the docked
    // width: 248 px holds the title, this switch and four dock buttons.
    let font = egui::FontId::monospace(10.5);
    let halves = [SidebarMode::Group, SidebarMode::Host];
    let widths = halves.map(|m| {
        ui.painter()
            .layout_no_wrap(m.as_str().to_string(), font.clone(), FG_TEXT)
            .size()
            .x
            + 8.0
    });
    let left = right - widths[0] - widths[1];
    let mut x = left;
    for (k, half) in halves.into_iter().enumerate() {
        let rect = egui::Rect::from_min_max(
            egui::pos2(x, center_y - 9.0),
            egui::pos2(x + widths[k], center_y + 9.0),
        );
        x += widths[k];
        state.mode_btn_rects[k] = Some(rect);
        let resp = ui.interact(
            rect,
            ui.make_persistent_id(("wall_sidebar_mode", half.as_str())),
            egui::Sense::click(),
        );
        let active = half == mode;
        if ui.is_rect_visible(rect) {
            if active || resp.hovered() {
                let bg = if active {
                    egui::Color32::from_rgb(0x1d, 0x23, 0x30)
                } else {
                    egui::Color32::from_rgb(0x23, 0x2a, 0x3a)
                };
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::same(4), bg);
            }
            let fg = if active || resp.hovered() {
                egui::Color32::from_rgb(0xe6, 0xe9, 0xef)
            } else {
                egui::Color32::from_rgb(0x8b, 0x95, 0xa7)
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                half.as_str(),
                font.clone(),
                fg,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let tip = match half {
            SidebarMode::Group => "list by group: each group's members, then the rest",
            SidebarMode::Host => "list by host: each machine's terminals and agents",
        };
        if resp.on_hover_text(tip).clicked() && !active {
            push_cmd(out, &half.verb());
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use wall_core::dock::DockSide;
    use wall_core::sidebar::SidebarMode;

    use super::super::test_support::{click_at, sample_sidebar_input, settle};
    use super::super::SidebarState;

    #[test]
    fn header_switch_emits_the_mode_verb_and_host_mode_draws_host_sections() {
        let ctx = egui::Context::default();
        let vp_size = egui::vec2(1000.0, 700.0);
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vp_size);
        let by_group = sample_sidebar_input(vp, SidebarMode::Group);
        let mut state = SidebarState::new(true, DockSide::Left);
        let mut out = Vec::new();
        settle(&ctx, vp, 0.0, &mut state, &by_group, &mut out);

        // Both halves sit in the header, left of the dock buttons and clear
        // of the title.
        let [Some(group_btn), Some(host_btn)] = state.mode_btn_rects else {
            panic!("the header draws both halves of the switch");
        };
        let dock_left = state.dock_btn_rects[0].expect("dock buttons drawn");
        assert!(group_btn.right() <= host_btn.left() + 0.01);
        assert!(host_btn.right() < dock_left.left());
        assert!(state.title_shown, "room for the title: {group_btn:?}");
        assert!(group_btn.top() >= 0.0 && group_btn.bottom() <= 30.0);

        // The lit half does nothing; the other asks for its mode.
        click_at(
            &ctx,
            vp_size,
            group_btn.center(),
            0.1,
            &mut state,
            &by_group,
            &mut out,
        );
        assert!(out.is_empty(), "already by group: {out:?}");
        click_at(
            &ctx,
            vp_size,
            host_btn.center(),
            0.2,
            &mut state,
            &by_group,
            &mut out,
        );
        assert_eq!(out, vec!["wall.sidebar mode host"]);

        // The wall answers with a host-mode model: each host, its rows by group.
        out.clear();
        let by_host = sample_sidebar_input(vp, SidebarMode::Host);
        settle(&ctx, vp, 0.3, &mut state, &by_host, &mut out);
        assert_eq!(
            state.rows_drawn,
            vec![
                "h:mac[4]",
                "t:t1",
                "t:t2",
                "t:gx-coder+coder@mac=processing",
                "a:lead@mac=idle",
                "h:linux[1]",
                "a:gate@linux=waiting",
            ]
        );
        assert!(
            state.group_fold_rects.is_empty(),
            "no group headers by host"
        );
        let gate = state.agent_row_rects["gate@linux"].center();
        click_at(&ctx, vp_size, gate, 0.4, &mut state, &by_host, &mut out);
        assert_eq!(out, vec!["wall.attach gate@linux"]);
        out.clear();
        let group_btn = state.mode_btn_rects[0].unwrap().center();
        click_at(
            &ctx, vp_size, group_btn, 0.5, &mut state, &by_host, &mut out,
        );
        assert_eq!(out, vec!["wall.sidebar mode group"]);
    }
}
