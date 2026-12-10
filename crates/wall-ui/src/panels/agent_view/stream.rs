//! Agent View event stream rendering: load-earlier button, empty/error states, and event rows with expandable detail drawers.

use std::collections::BTreeMap;

use wall_core::agent_views::{AgentEventRow, AgentViewDescriptor};

use crate::panels::{parse_hex_color, rgb_hex};

use super::logic::CardMetrics;
use super::state::{brighten, mini_button, with_alpha, BtnColors};
use crate::panels::text::{elide_line, WrapText};

pub(super) fn render_load_earlier_btn(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let label = if view.loading_earlier {
        "loading earlier…"
    } else {
        "↑ load earlier events"
    };
    let h = (20.0 * m.s).max(14.0);
    let sense = if view.loading_earlier {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let (_, rect) = ui.allocate_space(egui::vec2(width, h));
    let resp = ui.interact(rect, egui::Id::new(("av_load_earlier", &view.id)), sense);
    hits.insert(format!("{}:load-earlier", view.id), rect);

    if ui.is_rect_visible(rect) {
        let bg = if !view.loading_earlier && resp.hovered() {
            brighten(rgb_hex(0x11172c), 16)
        } else {
            rgb_hex(0x11172c)
        };
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, bg);
        painter.line_segment(
            [
                egui::pos2(rect.min.x, rect.max.y - m.hairline * 0.5),
                egui::pos2(rect.max.x, rect.max.y - m.hairline * 0.5),
            ],
            egui::Stroke::new(m.hairline, rgb_hex(0x242f47)),
        );
        let g = painter.layout_no_wrap(
            label.to_string(),
            egui::FontId::proportional(m.font_small),
            rgb_hex(0x96a2b8),
        );
        painter.galley(
            egui::pos2(
                rect.center().x - g.size().x * 0.5,
                rect.center().y - g.size().y * 0.5,
            ),
            g,
            rgb_hex(0x96a2b8),
        );
    }

    if !view.loading_earlier && resp.clicked() {
        out.push(format!("wall.agent.earlier {}", view.id));
    }
}

pub(super) fn render_empty_or_status_states(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    view: &AgentViewDescriptor,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let pad = (10.0 * m.s).max(5.0);

    if let Some(err) = &view.error {
        egui::Frame::NONE
            .inner_margin(egui::Margin::same(pad as i8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("agent stream unavailable")
                        .font(egui::FontId::proportional(m.font_body))
                        .color(rgb_hex(0xf0b089)),
                );
                ui.label(
                    egui::RichText::new(err)
                        .font(egui::FontId::proportional(m.font_small))
                        .color(rgb_hex(0x7c8596)),
                );
            });
        return;
    }

    if view.session_id.is_none() {
        egui::Frame::NONE
            .inner_margin(egui::Margin::same(pad as i8))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("no agent found for this terminal")
                        .font(egui::FontId::proportional(m.font_body))
                        .color(rgb_hex(0xf0b089)),
                );
                let reason = view
                    .missing
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("waiting for the agent session list…");
                ui.label(
                    egui::RichText::new(reason)
                        .font(egui::FontId::proportional(m.font_small))
                        .color(rgb_hex(0x7c8596)),
                );
            });
        return;
    }

    if !view.rows.is_empty() {
        return;
    }

    egui::Frame::NONE
        .inner_margin(egui::Margin::same(pad as i8))
        .show(ui, |ui| {
            if view.loading {
                ui.label(
                    egui::RichText::new("reading transcript…")
                        .font(egui::FontId::proportional(m.font_body))
                        .color(rgb_hex(0x7c8596)),
                );
            } else if view.total_count > 0 {
                ui.label(
                    egui::RichText::new(format!("no events match \"{}\"", view.filter_label))
                        .font(egui::FontId::proportional(m.font_body))
                        .color(rgb_hex(0x7c8596)),
                );
                if mini_button(
                    ui,
                    hits,
                    &view.id,
                    "reset-empty-filter",
                    "show all actions",
                    m.font_small,
                    egui::vec2((5.0 * m.s).max(2.5), (2.0 * m.s).max(1.0)),
                    BtnColors {
                        bg: rgb_hex(0x151e36),
                        fg: rgb_hex(0x93c5fd),
                        border: rgb_hex(0x334770),
                    },
                    m.hairline,
                    true,
                    "Reset filter to show all standard categories",
                )
                .clicked()
                {
                    out.push(format!("wall.agent.filter {} reset", view.id));
                }
            } else {
                ui.label(
                    egui::RichText::new("waiting for first event…")
                        .font(egui::FontId::proportional(m.font_body))
                        .color(rgb_hex(0x7c8596)),
                );
            }
        });
}

pub(super) fn render_event_row(
    ui: &mut egui::Ui,
    hits: &mut BTreeMap<String, egui::Rect>,
    term_id: &str,
    row: &AgentEventRow,
    width: f32,
    m: CardMetrics,
    out: &mut Vec<String>,
) {
    let s = m.s;
    let sum = &row.summary;
    let alpha = if sum.abandoned { 0.48 } else { 1.0 };
    let hue = with_alpha(
        parse_hex_color(&sum.hue).unwrap_or(rgb_hex(0x8b95a7)),
        alpha,
    );

    let (line_rect, _) = ui.allocate_exact_size(egui::vec2(width, m.row_h), egui::Sense::hover());
    let row_bg = if row.jumped {
        egui::Color32::from_rgba_unmultiplied(0x6e, 0xe7, 0xa0, 24)
    } else if row.expanded {
        rgb_hex(0x0f1328)
    } else {
        egui::Color32::TRANSPARENT
    };
    let painter = ui.painter_at(line_rect);
    if row_bg != egui::Color32::TRANSPARENT {
        painter.rect_filled(line_rect, 0.0, row_bg);
    }

    // Left 3pt hue bar
    let bar_w = (3.0 * s).max(2.0);
    painter.rect_filled(
        egui::Rect::from_min_max(
            line_rect.min,
            egui::pos2(line_rect.min.x + bar_w, line_rect.max.y),
        ),
        0.0,
        hue,
    );

    // Right-aligned `show`/`hide` + `jump` buttons
    let actions_inner = egui::Rect::from_min_max(
        egui::pos2(line_rect.min.x + bar_w + 3.0 * s, line_rect.min.y),
        egui::pos2(line_rect.max.x - (4.0 * s).max(2.0), line_rect.max.y),
    );
    let mut act_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_row_rhs", term_id, &sum.id))
            .max_rect(actions_inner)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    act_ui.spacing_mut().item_spacing.x = (2.0 * s).max(1.0);

    let jump_tip = if row.exact_anchor {
        "Jump attached terminal to this event"
    } else {
        "Jump attached terminal near this event"
    };
    if mini_button(
        &mut act_ui,
        hits,
        term_id,
        &format!("jump-{}", sum.id),
        "jump",
        m.font_small,
        egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
        if row.jumped {
            BtnColors {
                bg: rgb_hex(0x173a29),
                fg: rgb_hex(0x93f2bc),
                border: rgb_hex(0x3d855f),
            }
        } else {
            BtnColors {
                bg: rgb_hex(0x141b30),
                fg: rgb_hex(0xa8b4c9),
                border: rgb_hex(0x323f59),
            }
        },
        m.hairline,
        true,
        jump_tip,
    )
    .clicked()
    {
        out.push(format!("wall.agent.jump {term_id} {}", sum.id));
    }

    let show_label = if row.expanded { "hide" } else { "show" };
    let show_clicked = mini_button(
        &mut act_ui,
        hits,
        term_id,
        &format!("show-{}", sum.id),
        show_label,
        m.font_small,
        egui::vec2((3.5 * s).max(2.0), (1.8 * s).max(1.0)),
        if row.expanded {
            BtnColors {
                bg: rgb_hex(0x202e4c),
                fg: rgb_hex(0xe6edf8),
                border: rgb_hex(0x5672a8),
            }
        } else {
            BtnColors {
                bg: rgb_hex(0x141b30),
                fg: rgb_hex(0xa8b4c9),
                border: rgb_hex(0x323f59),
            }
        },
        m.hairline,
        true,
        if row.expanded {
            "Collapse event details"
        } else {
            "Expand event details"
        },
    )
    .clicked();

    // Optional `stat` badge immediately left of the buttons
    let mut text_right_x = (act_ui.min_rect().min.x - 4.0 * s).max(actions_inner.min.x);
    if !sum.stat.is_empty() && (text_right_x - actions_inner.min.x) > 72.0 * s {
        let stat_col = with_alpha(
            if sum.status == "error" {
                rgb_hex(0xf87171)
            } else {
                rgb_hex(0x858fa3)
            },
            alpha,
        );
        let sg = painter.layout_no_wrap(
            sum.stat.clone(),
            egui::FontId::monospace(m.font_small),
            stat_col,
        );
        if text_right_x - sg.size().x > actions_inner.min.x + 42.0 * s {
            let sx = text_right_x - sg.size().x;
            painter.galley(
                egui::pos2(sx, line_rect.center().y - sg.size().y * 0.5),
                sg,
                stat_col,
            );
            text_right_x = sx - 4.0 * s;
        }
    }

    // The summary wraps under itself, right of the tag, and the row grows to hold it.
    let tag_x = line_rect.min.x + bar_w + (4.0 * s).max(2.0);
    let tag_max_w = (58.0 * s).min((text_right_x - tag_x) * 0.45).max(18.0);
    let tag_font = egui::FontId::monospace((10.0 * s).max(6.5));
    // Structural: the tag is a narrow one-line column; the row's hover shows it whole.
    let tag_str = elide_line(&painter, &sum.tag, &tag_font, tag_max_w);
    let tag_galley = painter.layout_no_wrap(tag_str, tag_font, hue);
    let tag_col_w = tag_galley.size().x.max((34.0 * s).min(tag_max_w));
    let sum_x = tag_x + tag_col_w + (4.0 * s).max(2.0);
    let sum_avail_w = (text_right_x - sum_x).max(0.0);
    let sum_col = with_alpha(
        if sum.status == "error" {
            rgb_hex(0xf87171)
        } else if sum.event_kind == "think" {
            rgb_hex(0x9aa3b8)
        } else {
            rgb_hex(0xd4d9e4)
        },
        alpha,
    );
    let summary = (sum_avail_w > 4.0).then(|| {
        let mut text = WrapText::new().sans(&sum.summary, m.font_body, sum_col);
        if sum.abandoned {
            text = text.strike();
        }
        text.layout(&painter, sum_avail_w)
    });
    // A first line sits where the one line always did; further lines grow the row below.
    let first_line_h = summary
        .as_ref()
        .and_then(|g| g.rows.first())
        .map_or(0.0, |r| r.height());
    let sum_top = line_rect.center().y - first_line_h * 0.5;
    let extra_h = summary.as_ref().map_or(0.0, |g| {
        (sum_top + g.size().y + (2.0 * s).max(1.0) - line_rect.max.y).max(0.0)
    });
    let row_rect = if extra_h > 0.0 {
        // The row's lines are one row: no item spacing between its first line and the rest.
        ui.add_space(-ui.spacing().item_spacing.y);
        let (more, _) = ui.allocate_exact_size(egui::vec2(width, extra_h), egui::Sense::hover());
        line_rect.union(more)
    } else {
        line_rect
    };
    let painter = ui.painter_at(row_rect);
    if extra_h > 0.0 {
        let below =
            egui::Rect::from_min_max(egui::pos2(row_rect.min.x, line_rect.max.y), row_rect.max);
        if row_bg != egui::Color32::TRANSPARENT {
            painter.rect_filled(below, 0.0, row_bg);
        }
        painter.rect_filled(
            egui::Rect::from_min_max(below.min, egui::pos2(below.min.x + bar_w, below.max.y)),
            0.0,
            hue,
        );
    }

    // Clickable row body (`tag` + `summary`), its whole wrapped height
    let body_hit = egui::Rect::from_min_max(
        egui::pos2(row_rect.min.x, row_rect.min.y),
        egui::pos2(text_right_x, row_rect.max.y),
    );
    let row_resp = ui.interact(
        body_hit,
        egui::Id::new(("av_row_hit", term_id, &sum.id)),
        egui::Sense::click(),
    );
    hits.insert(format!("{term_id}:row-{}", sum.id), body_hit);

    if row_resp.hovered() && row_bg == egui::Color32::TRANSPARENT {
        painter.rect_filled(
            body_hit,
            0.0,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 11),
        );
    }

    painter.galley(
        egui::pos2(tag_x, line_rect.center().y - tag_galley.size().y * 0.5),
        tag_galley,
        hue,
    );
    if let Some(galley) = summary {
        painter.galley(egui::pos2(sum_x, sum_top), galley, sum_col);
    }

    if show_clicked
        || row_resp
            .on_hover_text(format!("{}: {}", sum.tag, sum.summary))
            .clicked()
    {
        out.push(format!("wall.agent.show {term_id} {} toggle", sum.id));
    }

    // Expanded detail drawer (`AgentViewOverlay.jsx:433-456`)
    if row.expanded {
        if let Some(detail) = &row.detail {
            egui::Frame::NONE
                .fill(rgb_hex(0x080b19))
                .inner_margin(egui::Margin {
                    left: (9.0 * s).max(4.0) as i8,
                    right: (6.0 * s).max(3.0) as i8,
                    top: (4.0 * s).max(2.0) as i8,
                    bottom: (5.0 * s).max(2.0) as i8,
                })
                .show(ui, |ui| {
                    ui.set_min_width((width - 15.0 * s).max(10.0));

                    if !detail.target.is_empty() || !detail.facts.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            if !detail.target.is_empty() {
                                ui.label(
                                    egui::RichText::new(&detail.target)
                                        .font(egui::FontId::monospace(m.font_small))
                                        .color(rgb_hex(0x93c5fd)),
                                );
                            }
                            if !detail.facts.is_empty() {
                                ui.label(
                                    egui::RichText::new(detail.facts.join(" · "))
                                        .font(egui::FontId::monospace(m.font_small))
                                        .color(rgb_hex(0x788296)),
                                );
                            }
                        });
                    }

                    if !detail.detail.is_empty() && detail.detail != sum.summary {
                        egui::Frame::NONE
                            .fill(rgb_hex(0x10162b))
                            .stroke(egui::Stroke::new(m.hairline, rgb_hex(0x25304c)))
                            .inner_margin(egui::Margin::symmetric(
                                (4.0 * s).max(2.0) as i8,
                                (3.0 * s).max(1.0) as i8,
                            ))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&detail.detail)
                                            .font(egui::FontId::monospace(m.font_code))
                                            .color(rgb_hex(0xc4ccd8)),
                                    )
                                    .wrap(),
                                );
                            });
                    }

                    if !detail.body.is_empty() {
                        egui::Frame::NONE
                            .fill(rgb_hex(0x0b0f1f))
                            .stroke(egui::Stroke::new(m.hairline, rgb_hex(0x202a44)))
                            .inner_margin(egui::Margin::symmetric(
                                (4.0 * s).max(2.0) as i8,
                                (3.0 * s).max(1.0) as i8,
                            ))
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt(("av_detail_body", term_id, &sum.id))
                                    .max_height((220.0 * s).max(60.0))
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&detail.body)
                                                    .font(egui::FontId::monospace(m.font_code))
                                                    .color(rgb_hex(0xcfd6e3)),
                                            )
                                            .wrap(),
                                        );
                                    });
                            });
                    } else if detail.detail.is_empty() {
                        ui.label(
                            egui::RichText::new("(no output text)")
                                .italics()
                                .font(egui::FontId::proportional(m.font_code))
                                .color(rgb_hex(0x5d6574)),
                        );
                    }

                    if detail.truncated {
                        let more_label = format!("show all {} lines", detail.total_lines);
                        if mini_button(
                            ui,
                            hits,
                            term_id,
                            &format!("show-full-{}", sum.id),
                            &more_label,
                            m.font_small,
                            egui::vec2((5.0 * s).max(2.5), (1.5 * s).max(1.0)),
                            BtnColors {
                                bg: rgb_hex(0x151e36),
                                fg: rgb_hex(0x93c5fd),
                                border: rgb_hex(0x334770),
                            },
                            m.hairline,
                            true,
                            "Load full uncapped output",
                        )
                        .clicked()
                        {
                            out.push(format!("wall.agent.show {term_id} {} full", sum.id));
                        }
                    }
                });
        }
    }

    // Bottom divider under the event block (`#192138`)
    let end_y = ui.min_rect().max.y;
    ui.painter().line_segment(
        [
            egui::pos2(line_rect.min.x, end_y),
            egui::pos2(line_rect.max.x, end_y),
        ],
        egui::Stroke::new(m.hairline, rgb_hex(0x192138)),
    );
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{click_events, placement_at, run_frame, sample_descriptor};
    use super::super::{
        AgentViewCardInput, AgentViewPanelInput, AgentViewPanelState, PlacementUnits,
    };

    #[test]
    fn empty_missing_and_unavailable_states_render_and_reset_filter() {
        let ctx = egui::Context::default();
        let mut state = AgentViewPanelState::new();
        let vp = egui::vec2(900.0, 600.0);

        // 1. Filtered-to-empty state exposes `reset-empty-filter` button.
        let mut filtered_empty = sample_descriptor("t1");
        filtered_empty.rows.clear();
        filtered_empty.visible_count = 0;
        filtered_empty.filter_label = "image reads".to_string();

        // 2. No-session state (`session_id = None`, `missing = Some(...)`).
        let mut no_sess = sample_descriptor("t2");
        no_sess.session_id = None;
        no_sess.session = None;
        no_sess.rows.clear();
        no_sess.total_count = 0;
        no_sess.visible_count = 0;
        no_sess.missing = Some("no live Claude/Agy session in /home/user/scratch".to_string());

        // 3. Stream error / unavailable state.
        let mut unavailable = sample_descriptor("t3");
        unavailable.error = Some("rmuxai `agent` binary not found".to_string());
        unavailable.rows.clear();

        let input = AgentViewPanelInput {
            cards: vec![
                AgentViewCardInput {
                    view: std::sync::Arc::new(filtered_empty),
                    placement: placement_at(20, 20, 260, 220, 1.0, true),
                    terminal_screen_rect: None,
                },
                AgentViewCardInput {
                    view: std::sync::Arc::new(no_sess),
                    placement: placement_at(300, 20, 260, 220, 1.0, false),
                    terminal_screen_rect: None,
                },
                AgentViewCardInput {
                    view: std::sync::Arc::new(unavailable),
                    placement: placement_at(580, 20, 260, 220, 1.0, false),
                    terminal_screen_rect: None,
                },
            ],
            fullscreen: false,
            units: PlacementUnits::Points,
        };

        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let reset_pos = state
            .hit_rect("t1", "reset-empty-filter")
            .expect("empty filtered state renders reset button")
            .center();
        let (out, _) = run_frame(
            &ctx,
            vp,
            click_events(reset_pos, egui::PointerButton::Primary),
            &mut state,
            &input,
        );
        assert_eq!(out, vec!["wall.agent.filter t1 reset"]);
    }

    #[test]
    fn a_long_summary_wraps_and_its_row_grows_to_hold_it() {
        let ctx = egui::Context::default();
        let mut state = AgentViewPanelState::new();
        let vp = egui::vec2(900.0, 600.0);
        let mut view = sample_descriptor("t1");
        let long = "Read the fleet panel's tasks, decisions and sessions lists, then the \
                    agent view's stream, and wrote down every place a line is cut short";
        view.rows[0].summary.summary = long.to_string();
        view.rows[1].summary.summary = "ok".to_string();
        let short_id = view.rows[1].summary.id.clone();
        let long_id = view.rows[0].summary.id.clone();
        let input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(view),
                placement: placement_at(20, 20, 320, 420, 1.0, true),
                terminal_screen_rect: None,
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        let row = |id: &str| {
            state
                .hit_rect("t1", &format!("row-{id}"))
                .unwrap_or_else(|| panic!("row {id} drawn"))
        };
        let (tall, short) = (row(&long_id), row(&short_id));
        assert!(
            tall.height() > short.height() * 1.8,
            "the long summary wraps: {tall:?} vs {short:?}"
        );
        // The hit area follows the wrapped height: a click on its last line opens it.
        let low = egui::pos2(tall.center().x, tall.max.y - 3.0);
        let (out, _) = run_frame(
            &ctx,
            vp,
            click_events(low, egui::PointerButton::Primary),
            &mut state,
            &input,
        );
        assert_eq!(out, vec![format!("wall.agent.show t1 {long_id} toggle")]);
    }
}
