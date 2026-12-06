//! Collapsible grouped category filter drawer for an Agent View card.

use std::collections::BTreeMap;

use wall_core::agent_view::{
    category_by_id, category_hue, expand_category_tokens, group_selection_state, is_default_filter,
    is_exact_filter, CategoryGroupNode, CategorySubgroup, GroupSelection, CATEGORY_GROUPS_TREE,
};
use wall_core::agent_views::AgentViewDescriptor;

use crate::panels::{parse_hex_color, rgb_hex};

use super::logic::{sum_counts, CardMetrics};
use super::state::{mini_button, AgentViewPanelState, BtnColors};
use crate::panels::text::elide_line;

pub(super) fn render_category_menu_drawer(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    rect: egui::Rect,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let s = m.s;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, rgb_hex(0x0d1223));
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(m.hairline, rgb_hex(0x415378)),
        egui::StrokeKind::Inside,
    );

    let inner = rect.shrink(m.hairline);
    let top_h = (22.0 * s).max(15.0).min(inner.height());
    let top_rect = egui::Rect::from_min_size(inner.min, egui::vec2(inner.width(), top_h));
    painter.rect_filled(top_rect, 0.0, rgb_hex(0x141c34));
    painter.line_segment(
        [
            egui::pos2(top_rect.min.x, top_rect.max.y),
            egui::pos2(top_rect.max.x, top_rect.max.y),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x283450)),
    );

    let top_inner = top_rect.shrink2(egui::vec2((5.0 * s).max(3.0), 1.0));
    let mut top_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_drawer_top", &view.id))
            .max_rect(top_inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    top_ui.spacing_mut().item_spacing.x = (3.0 * s).max(1.5);

    if mini_button(
        &mut top_ui,
        &mut state.hit_rects,
        &view.id,
        "close-filter-menu",
        "done ▲",
        m.font_tiny,
        egui::vec2((4.0 * s).max(2.0), (1.0 * s).max(0.5)),
        BtnColors {
            bg: rgb_hex(0x151d33),
            fg: rgb_hex(0x9fb0ca),
            border: rgb_hex(0x313e59),
        },
        m.hairline,
        true,
        "Close menu",
    )
    .clicked()
    {
        if let Some(cs) = state.cards.get_mut(&view.id) {
            cs.menu_open = false;
        }
    }

    let default_active = is_default_filter(&view.filters);
    if mini_button(
        &mut top_ui,
        &mut state.hit_rects,
        &view.id,
        "menu-show-all",
        "show all",
        m.font_tiny,
        egui::vec2((4.0 * s).max(2.0), (1.0 * s).max(0.5)),
        if !default_active {
            BtnColors {
                bg: rgb_hex(0x193529),
                fg: rgb_hex(0x95f3be),
                border: rgb_hex(0x3a7a5c),
            }
        } else {
            BtnColors {
                bg: rgb_hex(0x151d33),
                fg: rgb_hex(0x9fb0ca),
                border: rgb_hex(0x313e59),
            }
        },
        m.hairline,
        true,
        "Reset filter to show all standard categories",
    )
    .clicked()
    {
        out.push(format!("wall.agent.filter {} reset", view.id));
    }

    let title_max_x = (top_ui.min_rect().min.x - 4.0 * s).max(top_inner.min.x);
    let title_font = egui::FontId::proportional(m.font_small);
    // Structural: the drawer's title shares one fixed-height line with its buttons.
    let title_str = elide_line(
        &painter,
        "Action groups & subsets",
        &title_font,
        title_max_x - top_inner.min.x,
    );
    if !title_str.is_empty() {
        let g = painter.layout_no_wrap(title_str, title_font, rgb_hex(0x93a3bf));
        painter.galley(
            egui::pos2(top_inner.min.x, top_rect.center().y - g.size().y * 0.5),
            g,
            rgb_hex(0x93a3bf),
        );
    }

    let scroll_rect = egui::Rect::from_min_max(
        egui::pos2(inner.min.x, top_rect.max.y + m.hairline),
        inner.max,
    );
    if scroll_rect.height() <= 4.0 {
        return;
    }

    let mut drawer_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_drawer_body", &view.id))
            .max_rect(scroll_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    drawer_ui.set_clip_rect(scroll_rect);

    egui::ScrollArea::vertical()
        .id_salt(("wall_agent_drawer", &view.id))
        .auto_shrink([false, false])
        .max_height(scroll_rect.height())
        .show(&mut drawer_ui, |ui| {
            for group in CATEGORY_GROUPS_TREE {
                render_menu_top_group(ui, state, view, group, scroll_rect.width(), m, out);
            }
        });
}

fn render_menu_top_group(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    group: &CategoryGroupNode,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let is_folded = state
        .cards
        .get(&view.id)
        .is_some_and(|cs| cs.folded_groups.contains(group.id));
    render_menu_group_row(
        ui,
        state,
        view,
        group.id,
        group.label,
        group.token,
        group.categories,
        0,
        is_folded,
        width,
        m,
        out,
    );
    if is_folded {
        return;
    }
    for sub in group.subgroups {
        render_menu_subgroup(ui, state, view, sub, width, m, out);
    }
    for &cid in group.direct_categories {
        render_menu_category_row(ui, &mut state.hit_rects, view, cid, 1, width, m, out);
    }
}

fn render_menu_subgroup(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    sub: &CategorySubgroup,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let is_folded = state
        .cards
        .get(&view.id)
        .is_some_and(|cs| cs.folded_groups.contains(sub.id));
    render_menu_group_row(
        ui,
        state,
        view,
        sub.id,
        sub.label,
        sub.token,
        sub.categories,
        1,
        is_folded,
        width,
        m,
        out,
    );
    if !is_folded {
        for &cid in sub.categories {
            render_menu_category_row(ui, &mut state.hit_rects, view, cid, 2, width, m, out);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "menu group row binds hierarchy depth, fold state, tri-state checkbox, and subset only/exp/col buttons"
)]
fn render_menu_group_row(
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    view: &AgentViewDescriptor,
    group_id: &str,
    label: &str,
    token: &str,
    categories: &[&str],
    depth: usize,
    is_folded: bool,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let s = m.s;
    let row_h = (20.0 * s).max(14.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, row_h), egui::Sense::hover());
    let bg = if depth == 0 {
        rgb_hex(0x12182d)
    } else {
        rgb_hex(0x0f1527)
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, bg);
    painter.line_segment(
        [
            egui::pos2(rect.min.x, rect.max.y - m.hairline * 0.5),
            egui::pos2(rect.max.x, rect.max.y - m.hairline * 0.5),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x1a2236)),
    );

    let indent = (4.0 + depth as f32 * 10.0) * s;
    let inner = egui::Rect::from_min_max(
        egui::pos2(rect.min.x + indent, rect.min.y),
        egui::pos2(rect.max.x - 4.0 * s, rect.max.y),
    );

    // Right-side `only` / `exp` / `col` buttons
    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_mgrp_rhs", &view.id, group_id))
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = (2.0 * s).max(1.0);
    render_subset_action_btns(
        &mut right_ui,
        &mut state.hit_rects,
        view,
        token,
        categories,
        m,
        out,
    );

    let left_max_x = (right_ui.min_rect().min.x - 4.0 * s).max(inner.min.x);
    let left_rect = egui::Rect::from_min_max(inner.min, egui::pos2(left_max_x, inner.max.y));
    let mut left_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_mgrp_lhs", &view.id, group_id))
            .max_rect(left_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    left_ui.spacing_mut().item_spacing.x = (4.0 * s).max(2.0);

    let fold_glyph = if is_folded { "▸" } else { "▾" };
    if mini_button(
        &mut left_ui,
        &mut state.hit_rects,
        &view.id,
        &format!("fold-{group_id}"),
        fold_glyph,
        m.font_small,
        egui::vec2((2.0 * s).max(1.0), (1.0 * s).max(0.5)),
        BtnColors {
            bg: egui::Color32::TRANSPARENT,
            fg: rgb_hex(0x8b97ae),
            border: egui::Color32::TRANSPARENT,
        },
        0.0,
        true,
        &format!("{} {label}", if is_folded { "Unfold" } else { "Fold" }),
    )
    .clicked()
    {
        if let Some(cs) = state.cards.get_mut(&view.id) {
            if !cs.folded_groups.remove(group_id) {
                cs.folded_groups.insert(group_id.to_string());
            }
        }
    }

    let sel = group_selection_state(&view.filters, categories);
    let count = sum_counts(&view.category_counts, categories);
    let hit_rect = egui::Rect::from_min_max(
        egui::pos2(left_ui.cursor().min.x, rect.min.y),
        egui::pos2(left_max_x, rect.max.y),
    );
    if hit_rect.width() > 4.0 {
        let hit_resp = left_ui.interact(
            hit_rect,
            egui::Id::new(("av_grp_toggle", &view.id, group_id)),
            egui::Sense::click(),
        );
        state
            .hit_rects
            .insert(format!("{}:group-{token}", view.id), hit_rect);
        draw_checkbox_and_label(
            &painter,
            hit_rect,
            sel,
            None,
            label,
            count,
            if sel == GroupSelection::None {
                rgb_hex(0x8893a8)
            } else {
                rgb_hex(0xe6ebf5)
            },
            m,
        );
        if hit_resp
            .on_hover_text(format!("Toggle all categories in {label}"))
            .clicked()
        {
            let mode = if sel == GroupSelection::All {
                "off"
            } else {
                "on"
            };
            out.push(format!("wall.agent.filter {} {mode} {token}", view.id));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "menu category row binds indentation depth, checkbox state, hue swatch, count, and subset buttons"
)]
fn render_menu_category_row(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    cat_id: &str,
    depth: usize,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let Some(cat) = category_by_id(cat_id) else {
        return;
    };
    let s = m.s;
    let row_h = (19.0 * s).max(13.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, row_h), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    let indent = (8.0 + depth as f32 * 10.0) * s;
    let inner = egui::Rect::from_min_max(
        egui::pos2(rect.min.x + indent, rect.min.y),
        egui::pos2(rect.max.x - 4.0 * s, rect.max.y),
    );

    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_mcat_rhs", &view.id, cat_id))
            .max_rect(inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = (2.0 * s).max(1.0);
    render_subset_action_btns(&mut right_ui, hits, view, cat_id, &[cat_id], m, out);

    let left_max_x = (right_ui.min_rect().min.x - 4.0 * s).max(inner.min.x);
    let hit_rect = egui::Rect::from_min_max(inner.min, egui::pos2(left_max_x, inner.max.y));
    if hit_rect.width() > 4.0 {
        let hit_resp = ui.interact(
            hit_rect,
            egui::Id::new(("av_cat_toggle", &view.id, cat_id)),
            egui::Sense::click(),
        );
        hits.insert(format!("{}:menu-cat-{cat_id}", view.id), hit_rect);
        let checked = view.filters.get(cat_id).copied().unwrap_or(false);
        let hue = parse_hex_color(&category_hue(cat_id)).unwrap_or(rgb_hex(0x8b95a7));
        let count = view.category_counts.get(cat_id).copied().unwrap_or(0);
        draw_checkbox_and_label(
            &painter,
            hit_rect,
            if checked {
                GroupSelection::All
            } else {
                GroupSelection::None
            },
            Some(hue),
            cat.short,
            count,
            if checked {
                rgb_hex(0xdce2ee)
            } else {
                rgb_hex(0x7f8a9f)
            },
            m,
        );
        if hit_resp
            .on_hover_text(format!("{} — click to show or hide", cat.title))
            .clicked()
        {
            out.push(format!("wall.agent.filter {} toggle {cat_id}", view.id));
        }
    }
}

fn render_subset_action_btns(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    token: &str,
    category_ids: &[&str],
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let s = m.s;
    let pad = egui::vec2((3.0 * s).max(1.5), (0.8 * s).max(0.5));
    let base = BtnColors {
        bg: rgb_hex(0x151d33),
        fg: rgb_hex(0x9fb0ca),
        border: rgb_hex(0x313e59),
    };

    if mini_button(
        ui,
        hits,
        &view.id,
        &format!("col-{token}"),
        "col",
        m.font_tiny,
        pad,
        base,
        m.hairline,
        true,
        &format!("Collapse {token}"),
    )
    .clicked()
    {
        out.push(format!("wall.agent.collapse {} {token}", view.id));
    }

    if mini_button(
        ui,
        hits,
        &view.id,
        &format!("exp-{token}"),
        "exp",
        m.font_tiny,
        pad,
        base,
        m.hairline,
        true,
        &format!("Expand all {token}"),
    )
    .clicked()
    {
        if let Ok(expanded_ids) = expand_category_tokens(&[token]) {
            let any_on = expanded_ids
                .iter()
                .any(|cid| view.filters.get(*cid).copied().unwrap_or(false));
            if !any_on {
                out.push(format!("wall.agent.filter {} on {token}", view.id));
            }
        }
        out.push(format!("wall.agent.expand {} {token}", view.id));
    }

    let solo = is_exact_filter(&view.filters, category_ids);
    if mini_button(
        ui,
        hits,
        &view.id,
        &format!("only-{token}"),
        "only",
        m.font_tiny,
        pad,
        if solo {
            BtnColors {
                bg: rgb_hex(0x1e3558),
                fg: rgb_hex(0xe6f0ff),
                border: rgb_hex(0x5c8be0),
            }
        } else {
            base
        },
        m.hairline,
        true,
        if solo {
            "Showing only this subset — click to reset"
        } else {
            "Show only this subset"
        },
    )
    .clicked()
    {
        if solo {
            out.push(format!("wall.agent.filter {} reset", view.id));
        } else {
            out.push(format!("wall.agent.filter {} only {token}", view.id));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "paints tri-state checkbox, optional category hue swatch, truncated label, and right-aligned count in one pass"
)]
fn draw_checkbox_and_label(
    painter: &egui::Painter,
    rect: egui::Rect,
    sel: GroupSelection,
    swatch: Option<egui::Color32>,
    label: &str,
    count: usize,
    label_color: egui::Color32,
    m: CardMetrics,
) {
    let s = m.s;
    let box_sz = (11.0 * s).max(8.0);
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(rect.min.x, rect.center().y - box_sz * 0.5),
        egui::vec2(box_sz, box_sz),
    );
    let (bg, border, mark, mark_col) = match sel {
        GroupSelection::All => (rgb_hex(0x1e3a5f), rgb_hex(0x5b8bd4), "✓", rgb_hex(0x93c5fd)),
        GroupSelection::Some => (rgb_hex(0x192a44), rgb_hex(0x5b8bd4), "–", rgb_hex(0x7fb3ee)),
        GroupSelection::None => (rgb_hex(0x0b0f1e), rgb_hex(0x43506a), "", rgb_hex(0x7fb3ee)),
    };
    painter.rect_filled(box_rect, 0.0, bg);
    painter.rect_stroke(
        box_rect,
        0.0,
        egui::Stroke::new(m.hairline, border),
        egui::StrokeKind::Inside,
    );
    if !mark.is_empty() {
        let mg = painter.layout_no_wrap(
            mark.to_string(),
            egui::FontId::monospace((8.5 * s).max(6.0)),
            mark_col,
        );
        painter.galley(
            egui::pos2(
                box_rect.center().x - mg.size().x * 0.5,
                box_rect.center().y - mg.size().y * 0.5,
            ),
            mg,
            mark_col,
        );
    }

    let mut x = box_rect.max.x + (4.0 * s).max(2.0);
    if let Some(dot_col) = swatch {
        let d = (7.0 * s).max(4.5);
        let d_rect =
            egui::Rect::from_min_size(egui::pos2(x, rect.center().y - d * 0.5), egui::vec2(d, d));
        painter.rect_filled(d_rect, 0.0, dot_col);
        x = d_rect.max.x + (4.0 * s).max(2.0);
    }

    let count_font = egui::FontId::monospace(m.font_tiny);
    let count_galley = painter.layout_no_wrap(format!("{count}"), count_font, rgb_hex(0x6e798f));
    let count_x = (rect.max.x - count_galley.size().x - 2.0 * s).max(x);
    if count_x > x + 6.0 {
        painter.galley(
            egui::pos2(count_x, rect.center().y - count_galley.size().y * 0.5),
            count_galley,
            rgb_hex(0x6e798f),
        );
    }

    let label_font = egui::FontId::proportional(m.font_small);
    // Structural: a category row is one fixed-height menu line (category names are short).
    let truncated = elide_line(
        painter,
        label,
        &label_font,
        (count_x - x - 3.0 * s).max(0.0),
    );
    if !truncated.is_empty() {
        let lg = painter.layout_no_wrap(truncated, label_font, label_color);
        painter.galley(
            egui::pos2(x, rect.center().y - lg.size().y * 0.5),
            lg,
            label_color,
        );
    }
}
