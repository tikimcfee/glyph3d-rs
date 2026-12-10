//! World-anchored Agent View companion cards for the terminal wall (`wall/AgentViewOverlay.jsx`).
//!
//! Unlike docked chrome panels, each open Agent View is placed at the integer-snapped screen
//! rectangle computed for it by [`wall_core::agent_views::AgentViews`] beside its terminal, moving
//! and scaling continuously with the canvas camera:
//!
//! - **Small-scale handling in egui**:
//!   - Below [`wall_core::agent_views::BADGE_FLOOR_PX`] (`placement.badge_mode`, `11.0 * scale < 7.2`,
//!     i.e. `scale < ~0.655`), the full card collapses to a crisp far-zoom badge (`>= 28×18` pt)
//!     showing the session status dot, total event count (`≡ N`), and unread count (`+K`); clicking
//!     it emits `wall.reveal <id>`.
//!   - At and above the floor (`scale >= ~0.655`), we avoid `TSTransform` bitmap scaling (which
//!     blurs glyphs when zoomed in and washes out 1 px dividers when zoomed out). Instead, each
//!     card builds a per-card `egui::Style` and metric table scaled by `s = placement.scale`:
//!     `FontId::monospace(px * s)` rasterizes glyphs at their exact target pixel size in egui's
//!     atlas, `spacing.interact_size` is zeroed so egui's default `40×18` pt button floor cannot
//!     overflow a `0.66×` card, paddings/gaps/row heights/scrollbars scale linearly with `s` so
//!     nothing reflows across zoom levels, the outer frame stays a crisp 1 pt border, and internal
//!     dividers use `(placement.hairline_px as f32 * s).max(1.0)` (`>= 1` pt).
//! - **Data in, verb lines out**: emits only validated `wall.*` verbs (`wall.reveal`,
//!   `wall.agent <id> close`, `wall.agent.side`, `wall.agent.filter`, `wall.agent.expand`,
//!   `wall.agent.collapse`, `wall.agent.show`, `wall.agent.jump`, `wall.agent.earlier`).

mod chrome;
mod filter_menu;
mod logic;
mod state;
mod stream;

pub use logic::{CardUiState, PlacementUnits};
pub use state::{
    pick_side_screen_space, AgentViewCardInput, AgentViewPanelInput, AgentViewPanelState, Input,
    State,
};

use crate::panels::rgb_hex;

use chrome::{
    card_edge_grip, render_badge, render_category_chips, render_follow_tail_bar, render_header,
    render_toolbar,
};
use filter_menu::render_category_menu_drawer;
use logic::CardMetrics;
use state::{
    apply_scaled_card_style, draw_dashed_rect, placement_in_points, preview_ghost_screen_rect,
};
use stream::{render_empty_or_status_states, render_event_row, render_load_earlier_btn};

/// Render all open world-anchored Agent View cards (and far-zoom badges) onto `ctx`.
///
/// Appends `wall.*` command-bus verb lines to `out` and returns `true` when an open category
/// filter drawer wants keyboard input this frame (`Escape` dismisses the drawer without sending
/// `Escape` to the focused terminal).
pub fn show(
    ctx: &egui::Context,
    state: &mut AgentViewPanelState,
    input: &AgentViewPanelInput,
    out: &mut Vec<String>,
) -> bool {
    state.hit_rects.clear();
    state.wants_keyboard = false;
    state.wants_pointer = false;
    state.clicked_focus_id = None;

    if input.fullscreen || input.cards.is_empty() {
        state.drag = None;
        state.resize = None;
        return false;
    }

    let ppp = ctx.pixels_per_point();

    // Escape closes any open category menu drawer (`AgentViewOverlay.jsx:514-519`).
    let any_menu_was_open = input
        .cards
        .iter()
        .any(|c| state.cards.get(&c.view.id).is_some_and(|st| st.menu_open));
    if any_menu_was_open && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        for card in &input.cards {
            if let Some(st) = state.cards.get_mut(&card.view.id) {
                st.menu_open = false;
            }
        }
        state.wants_keyboard = true;
    }

    // Outside click dismisses open category menu drawers (`AgentViewOverlay.jsx:509-513`).
    let pointer_pressed_pos = ctx.input(|i| {
        i.pointer
            .button_pressed(egui::PointerButton::Primary)
            .then(|| i.pointer.interact_pos())
            .flatten()
    });

    // Sort cards by z_index (`3` unfocused, `4` focused) while preserving input order ties.
    let mut order_indices: Vec<usize> = (0..input.cards.len()).collect();
    order_indices.sort_by_key(|&idx| input.cards[idx].placement.z_index);

    let pointer_hover_pos =
        ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()));

    for idx in order_indices {
        let card = &input.cards[idx];
        let view = card.view.as_ref();
        let (outer_rect, scale, badge_mode) =
            placement_in_points(&card.placement, input.units, ppp);

        if let Some(p) = pointer_hover_pos {
            if outer_rect.contains(p) {
                state.wants_pointer = true;
            }
        }
        if let Some(press_pos) = pointer_pressed_pos {
            if outer_rect.contains(press_pos) && !card.placement.focused {
                state.clicked_focus_id = Some(view.id.clone());
            }
        }

        // A card is world content: under every panel (`layer::WORLD`), stacked
        // among the other cards by `z_index` (the focused one on top), raised in
        // that order every frame since egui raises whatever was clicked last.
        let area_order = super::layer::WORLD;
        let area_id = egui::Id::new(("wall_agent_view_card", &view.id));
        let layer_id = egui::LayerId::new(area_order, area_id);
        ctx.move_to_top(layer_id);

        // Ensure `egui::Area` completes its sizing pass inside `Context::run_ui`'s built-in
        // multi-pass loop on the first frame
        // so cards render immediately in an on-demand `Wait` event loop or single-frame capture
        // while keeping `layer_id` registered in `Memory::areas()` for pointer hit-testing.
        if !ctx.memory(|mem| mem.areas().visible_last_frame(&layer_id)) {
            ctx.request_discard("agent_view_open");
        }

        egui::Area::new(area_id)
            .fixed_pos(outer_rect.min)
            .default_size(outer_rect.size())
            .order(area_order)
            .constrain(false)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.set_clip_rect(outer_rect);
                ui.set_min_size(outer_rect.size());
                ui.set_max_size(outer_rect.size());

                if badge_mode {
                    render_badge(
                        ui,
                        &mut state.hit_rects,
                        view,
                        outer_rect,
                        card.placement.focused,
                        out,
                    );
                } else {
                    render_full_card(
                        ctx,
                        ui,
                        state,
                        card,
                        outer_rect,
                        scale,
                        pointer_pressed_pos,
                        out,
                    );
                    // Over the card's contents, so the edge takes the
                    // pointer from whatever reaches it.
                    card_edge_grip(ui, state, card, outer_rect, out);
                }
            });
    }

    // Handle active header drag preview & drop-ghost outline (`DropSideGhost`).
    if let Some(drag) = state.drag.clone() {
        state.wants_pointer = true;
        let card_opt = input.cards.iter().find(|c| c.view.id == drag.id);
        let (pointer_pos, primary_down) = ctx.input(|i| {
            (
                i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
                i.pointer.button_down(egui::PointerButton::Primary),
            )
        });

        if let Some(card) = card_opt {
            let term_rect_pts = card.terminal_screen_rect.map(|r| match input.units {
                PlacementUnits::Points => r,
                PlacementUnits::PhysicalPixels => {
                    let inv = 1.0 / ppp.max(0.5);
                    egui::Rect::from_min_max(r.min * inv, r.max * inv)
                }
            });

            if let (Some(pos), Some(term_rect)) = (pointer_pos, term_rect_pts) {
                let mut next_drag = drag.clone();
                if !next_drag.dragging && (pos - next_drag.start_pos).length() >= 5.0 {
                    next_drag.dragging = true;
                }
                if next_drag.dragging {
                    next_drag.current_side = pick_side_screen_space(term_rect, pos);
                    let (card_rect, scale, _) =
                        placement_in_points(&card.placement, input.units, ppp);
                    let ghost = preview_ghost_screen_rect(
                        term_rect,
                        card_rect,
                        next_drag.current_side,
                        scale.max(0.65),
                    );
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Tooltip,
                        egui::Id::new("wall_agent_drop_ghost"),
                    ));
                    painter.rect_filled(
                        ghost,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(0x6e, 0xe7, 0xa0, 22),
                    );
                    draw_dashed_rect(
                        &painter,
                        ghost,
                        egui::Stroke::new(1.5, rgb_hex(0x6ee7a0)),
                        6.0,
                        4.0,
                    );
                }
                if primary_down {
                    state.drag = Some(next_drag);
                } else {
                    if next_drag.dragging && next_drag.current_side != card.view.side {
                        out.push(format!(
                            "wall.agent.side {} {}",
                            card.view.id,
                            next_drag.current_side.as_str()
                        ));
                    }
                    state.drag = None;
                }
            } else if !primary_down {
                state.drag = None;
            }
        } else {
            state.drag = None;
        }
    }

    if input
        .cards
        .iter()
        .any(|c| state.cards.get(&c.view.id).is_some_and(|st| st.menu_open))
    {
        state.wants_keyboard = true;
    }

    state.wants_keyboard
}

#[expect(
    clippy::too_many_arguments,
    reason = "card renderer threads panel state, card descriptor, scaled outer rect, and verb outbox together"
)]
fn render_full_card(
    _ctx: &egui::Context,
    ui: &mut egui::Ui,
    state: &mut AgentViewPanelState,
    card: &AgentViewCardInput,
    outer_rect: egui::Rect,
    scale: f32,
    pointer_pressed_pos: Option<egui::Pos2>,
    out: &mut Vec<String>,
) {
    let view = card.view.as_ref();
    let focused = card.placement.focused;
    let m = CardMetrics::for_scale(scale, card.placement.hairline_px);
    apply_scaled_card_style(ui, m);

    // Sync per-card tail/unread state with incoming descriptor.
    let (menu_open, stick_bottom, unread_count, force_scroll_tail) = {
        let cs = state.cards.entry(view.id.clone()).or_default();
        let tail_id = view.rows.last().map(|r| r.summary.id.clone());
        let session_changed = cs.last_session_id != view.session_id;
        if session_changed {
            cs.stick_bottom = view.stick_bottom;
            cs.last_host_stick_bottom = Some(view.stick_bottom);
            cs.local_unread = 0;
            if cs.stick_bottom {
                cs.scroll_to_tail_next = true;
            }
        } else if cs.last_host_stick_bottom != Some(view.stick_bottom) {
            cs.stick_bottom = view.stick_bottom;
            cs.last_host_stick_bottom = Some(view.stick_bottom);
            if cs.stick_bottom {
                cs.local_unread = 0;
                cs.scroll_to_tail_next = true;
            }
        }
        let new_tail = tail_id != cs.last_tail_id && view.total_count > cs.last_total_count;
        if !session_changed && new_tail {
            if cs.stick_bottom {
                cs.scroll_to_tail_next = true;
            } else {
                cs.local_unread += view.total_count - cs.last_total_count;
            }
        }
        cs.last_session_id = view.session_id.clone();
        cs.last_row_count = view.rows.len();
        cs.last_total_count = view.total_count;
        cs.last_tail_id = tail_id;
        let force = std::mem::replace(&mut cs.scroll_to_tail_next, false);
        let unread = if cs.stick_bottom {
            0
        } else {
            view.unread_count.max(cs.local_unread)
        };
        (cs.menu_open, cs.stick_bottom, unread, force)
    };

    // Outer 1pt frame & card background (`#0a0a1e`).
    let outer_border = if focused {
        rgb_hex(0x4ade80)
    } else {
        rgb_hex(0x4a5568)
    };
    ui.painter().rect_filled(outer_rect, 0.0, rgb_hex(0x0a0a1e));
    ui.painter().rect_stroke(
        outer_rect,
        0.0,
        egui::Stroke::new(1.0, outer_border),
        egui::StrokeKind::Inside,
    );

    let inner_rect = outer_rect.shrink(1.0);
    if inner_rect.width() <= 2.0 || inner_rect.height() <= 2.0 {
        return;
    }

    let mut cursor_y = inner_rect.min.y;

    // ── 1. Header (`22 * s`) ─────────────────────────────────────────────────
    let header_h = m.header_h.min(inner_rect.height());
    let header_rect = egui::Rect::from_min_size(
        egui::pos2(inner_rect.min.x, cursor_y),
        egui::vec2(inner_rect.width(), header_h),
    );
    cursor_y += header_h;

    render_header(ui, state, card, header_rect, m, focused, unread_count, out);

    if cursor_y >= inner_rect.max.y - 2.0 {
        return;
    }

    // ── 2. Toolbar (`24 * s`) ────────────────────────────────────────────────
    let toolbar_h = m.toolbar_h.min(inner_rect.max.y - cursor_y);
    let toolbar_rect = egui::Rect::from_min_size(
        egui::pos2(inner_rect.min.x, cursor_y),
        egui::vec2(inner_rect.width(), toolbar_h),
    );
    cursor_y += toolbar_h;

    let was_menu_open = menu_open;
    let filter_trigger_rect = render_toolbar(ui, state, view, toolbar_rect, m, menu_open, out);
    let mut menu_open = state.cards.get(&view.id).is_some_and(|cs| cs.menu_open);

    // ── 3. Quick Category Filter Chips (`20 * s` when session is paired & height permits) ──
    if view.session_id.is_some() && (inner_rect.max.y - cursor_y) >= m.chips_h + 28.0 * m.s {
        let chips_rect = egui::Rect::from_min_size(
            egui::pos2(inner_rect.min.x, cursor_y),
            egui::vec2(inner_rect.width(), m.chips_h),
        );
        cursor_y += m.chips_h;
        render_category_chips(ui, &mut state.hit_rects, view, chips_rect, m, out);
    }

    let body_rect =
        egui::Rect::from_min_max(egui::pos2(inner_rect.min.x, cursor_y), inner_rect.max);
    if body_rect.height() <= 2.0 {
        return;
    }

    // Dismiss open menu drawer if primary click landed outside both the drawer and trigger button.
    if menu_open {
        let drawer_max_h = (body_rect.height() - 6.0 * m.s).max(20.0);
        let drawer_rect =
            egui::Rect::from_min_size(body_rect.min, egui::vec2(body_rect.width(), drawer_max_h));
        if was_menu_open {
            if let Some(press_pos) = pointer_pressed_pos {
                if !drawer_rect.contains(press_pos) && !filter_trigger_rect.contains(press_pos) {
                    if let Some(cs) = state.cards.get_mut(&view.id) {
                        cs.menu_open = false;
                    }
                    menu_open = false;
                }
            }
        }
        if menu_open {
            render_category_menu_drawer(ui, state, view, drawer_rect, m, out);
            return;
        }
    }

    // Reserve bottom jump-to-latest / unread bar when `!stick_bottom && !view.rows.is_empty()`.
    let show_follow_bar =
        !stick_bottom && !view.rows.is_empty() && body_rect.height() > m.follow_h * 1.8;
    let (list_rect, follow_rect_opt) = if show_follow_bar {
        let split_y = body_rect.max.y - m.follow_h;
        (
            egui::Rect::from_min_max(body_rect.min, egui::pos2(body_rect.max.x, split_y)),
            Some(egui::Rect::from_min_max(
                egui::pos2(body_rect.min.x, split_y),
                body_rect.max,
            )),
        )
    } else {
        (body_rect, None)
    };

    // ── 4. Event Stream Scroll List ──────────────────────────────────────────
    let mut list_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("av_list_ui", &view.id))
            .max_rect(list_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    list_ui.set_clip_rect(list_rect);

    let scroll_out = egui::ScrollArea::vertical()
        .id_salt(("wall_agent_stream", &view.id))
        .auto_shrink([false, false])
        .stick_to_bottom(stick_bottom)
        .max_height(list_rect.height())
        .show(&mut list_ui, |ui| {
            ui.set_min_width(list_rect.width());

            if view.has_earlier {
                render_load_earlier_btn(ui, &mut state.hit_rects, view, list_rect.width(), m, out);
            }

            render_empty_or_status_states(ui, &mut state.hit_rects, view, m, out);

            for row in &view.rows {
                render_event_row(
                    ui,
                    &mut state.hit_rects,
                    &view.id,
                    row,
                    list_rect.width(),
                    m,
                    out,
                );
            }

            if force_scroll_tail {
                ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
            }
        });

    // Update `stick_bottom` from user scroll position when content overflows viewport
    // (ignoring frames where expanding rows grew `content_h` without a user scroll).
    let content_h = scroll_out.content_size.y;
    let view_h = scroll_out.inner_rect.height();
    if let Some(cs) = state.cards.get_mut(&view.id) {
        let content_grew = content_h > cs.last_content_h + 1.0;
        cs.last_content_h = content_h;
        if content_h > view_h + 2.0 {
            let dist_from_bottom = content_h - (scroll_out.state.offset.y + view_h);
            let now_at_bottom = dist_from_bottom <= (24.0 * m.s).max(12.0);
            let allow_transition = now_at_bottom || !content_grew;
            if now_at_bottom != cs.stick_bottom && !force_scroll_tail && allow_transition {
                cs.stick_bottom = now_at_bottom;
                cs.last_host_stick_bottom = Some(now_at_bottom);
                if now_at_bottom {
                    cs.local_unread = 0;
                }
                state
                    .stick_bottom_changes
                    .push((view.id.clone(), now_at_bottom));
            }
        }
    }

    // ── 5. Bottom Unread / Jump-to-Latest Bar (`AgentViewOverlay.jsx:797-801`) ──
    if let Some(follow_rect) = follow_rect_opt {
        render_follow_tail_bar(ui, state, view, follow_rect, unread_count, m);
    }
}

#[cfg(test)]
mod test_support {
    use std::collections::BTreeMap;

    use wall_core::agent_view::{
        default_filters, describe_active_filter, format_expanded_event, summarize_event_row,
        AgentSession, EventRecord, ExpandOptions, FileSnapshot, ResolveVia, CATEGORY_IDS,
    };
    use wall_core::agent_views::{AgentEventRow, AgentViewDescriptor, VisibleScreenPlacement};
    use wall_core::config::AgentSide;
    use wall_core::geom::Rect as CoreRect;

    use super::{show, AgentViewPanelInput, AgentViewPanelState};

    pub(super) fn sample_descriptor(id: &str) -> AgentViewDescriptor {
        let records = vec![
            EventRecord {
                id: "e-prompt".to_string(),
                event_kind: "prompt".to_string(),
                at: 100,
                action: "prompt".to_string(),
                tag: Some("you".to_string()),
                origin: Some("human".to_string()),
                result: "Build the world-anchored Agent View card".to_string(),
                ..EventRecord::default()
            },
            EventRecord {
                id: "e-think".to_string(),
                event_kind: "think".to_string(),
                at: 200,
                action: "think".to_string(),
                result: "Checking small-scale typography and hairline strokes\nLine 2".to_string(),
                ..EventRecord::default()
            },
            EventRecord {
                id: "e-read".to_string(),
                event_kind: "tool".to_string(),
                at: 300,
                action: "read".to_string(),
                name: Some("Read".to_string()),
                target: "crates/wall-core/src/agent_views.rs".to_string(),
                status: Some("ok".to_string()),
                file: Some(FileSnapshot {
                    text: "pub struct AgentViewDescriptor {\n    pub id: String,\n}".to_string(),
                    start: 755,
                    total: Some(4359),
                }),
                ..EventRecord::default()
            },
            EventRecord {
                id: "e-edit".to_string(),
                event_kind: "tool".to_string(),
                at: 400,
                action: "edit".to_string(),
                name: Some("Edit".to_string()),
                target: "native/src/wall/panels/agent_view.rs".to_string(),
                detail: "updated card header & scaled metrics".to_string(),
                status: Some("ok".to_string()),
                meta: Some(serde_json::json!({ "added": 48, "removed": 4 })),
                file: Some(FileSnapshot {
                    text: (1..=200)
                        .map(|n| format!("pub fn line_{n}() {{}}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    start: 1,
                    total: Some(200),
                }),
                ..EventRecord::default()
            },
            EventRecord {
                id: "e-run-err".to_string(),
                event_kind: "tool".to_string(),
                at: 500,
                action: "bash".to_string(),
                name: Some("Bash".to_string()),
                detail: "cargo test -p agent-feed".to_string(),
                result: "xcode-select: sandbox link denied".to_string(),
                status: Some("error".to_string()),
                ..EventRecord::default()
            },
            EventRecord {
                id: "e-say".to_string(),
                event_kind: "say".to_string(),
                at: 600,
                action: "say".to_string(),
                final_reply: true,
                result: "All 16 stub-agent unit tests pass.".to_string(),
                ..EventRecord::default()
            },
        ];

        let mut category_counts: BTreeMap<String, usize> = CATEGORY_IDS
            .iter()
            .map(|&cid| (cid.to_string(), 0usize))
            .collect();
        for rec in &records {
            for cid in wall_core::agent_view::categories_of_record(rec) {
                *category_counts.get_mut(cid).unwrap() += 1;
            }
        }

        let rows: Vec<AgentEventRow> = records
            .iter()
            .map(|rec| {
                let expanded = rec.id == "e-edit";
                AgentEventRow {
                    summary: summarize_event_row(rec, false),
                    expanded,
                    jumped: rec.id == "e-read",
                    exact_anchor: rec.id == "e-read",
                    detail: expanded.then(|| {
                        format_expanded_event(
                            rec,
                            ExpandOptions {
                                max_lines: 6,
                                full: false,
                            },
                        )
                    }),
                }
            })
            .collect();

        let filters = default_filters();
        AgentViewDescriptor {
            id: id.to_string(),
            open: true,
            side: AgentSide::Right,
            session_binding: wall_core::agent_views::SessionBinding::Auto,
            session_id: Some("9054f040-e0c8-4060".to_string()),
            session_via: Some(ResolveVia::Workgroup),
            missing: None,
            session: Some(AgentSession {
                session_id: "9054f040-e0c8-4060".to_string(),
                harness: "agy".to_string(),
                agent_name: Some("wall-config".to_string()),
                status: "processing".to_string(),
                ..AgentSession::default()
            }),
            session_label: "wall-config · agy".to_string(),
            filter_label: describe_active_filter(&filters),
            filters,
            category_counts,
            expanded_count: 1,
            total_count: records.len(),
            standard_count: records.len(),
            visible_count: rows.len(),
            unread_count: 3,
            stick_bottom: false,
            loading: false,
            loading_earlier: false,
            has_earlier: true,
            following: true,
            error: None,
            view_offset: 14,
            alt_screen: false,
            rows,
        }
    }

    pub(super) fn placement_at(
        left: i64,
        top: i64,
        width: u32,
        height: u32,
        scale: f64,
        focused: bool,
    ) -> VisibleScreenPlacement {
        let badge_mode = 11.0 * scale < 7.2;
        let hairline_px = if badge_mode {
            1
        } else {
            (1.0 / scale).ceil().max(1.0) as u32
        };
        VisibleScreenPlacement {
            world_rect: CoreRect::new(0.0, 0.0, 56.0, 34.0),
            left,
            top,
            width,
            height,
            scale,
            badge_mode,
            focused,
            z_index: if focused { 4 } else { 3 },
            logical_width: if badge_mode {
                0.0
            } else {
                f64::from(width.saturating_sub(2).max(1)) / scale
            },
            logical_height: if badge_mode {
                0.0
            } else {
                f64::from(height.saturating_sub(2).max(1)) / scale
            },
            hairline_px,
        }
    }

    pub(super) fn run_frame(
        ctx: &egui::Context,
        viewport: egui::Vec2,
        events: Vec<egui::Event>,
        state: &mut AgentViewPanelState,
        input: &AgentViewPanelInput,
    ) -> (Vec<String>, bool) {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
            events,
            ..Default::default()
        };
        let mut out = Vec::new();
        let mut wants_kb = false;
        let mut full = ctx.run_ui(raw, |ui| {
            wants_kb = show(ui.ctx(), state, input, &mut out);
        });
        // epaint 0.36 asserts that `TexturesDelta` was handled before drop.
        full.textures_delta.clear();
        (out, wants_kb)
    }

    pub(super) fn click_events(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{click_events, placement_at, run_frame, sample_descriptor};
    use super::*;
    use wall_core::commands::{
        register_wall_commands, AgentBulkExpandResult, AgentEarlierResult, AgentJumpResult,
        AgentOpenResult, AgentSideResult, AgentToggleEventResult, AttachOutcome, BusView,
        FullscreenStatus, GroupSummary, MenuTarget, PanelKind, PanelPatch, PanelPlacement,
        ScreenBox, WallApi, WallSnapshot,
    };
    use wall_core::geom::Point as CorePoint;
    use wall_core::router::{CommandReply, CommandRouter};

    /// Minimal `WallApi` test double to verify that every verb emitted by the panel is accepted
    /// by `wall_core::commands::register_wall_commands`.
    struct RouterStubWall;

    impl WallApi for RouterStubWall {
        fn snapshot(&self) -> WallSnapshot {
            WallSnapshot {
                terminals: Vec::new(),
                groups: Vec::new(),
                selection: Vec::new(),
            }
        }
        fn has_terminal(&self, id: &str) -> bool {
            id == "t1"
        }
        fn is_shown(&self, id: &str) -> bool {
            id == "t1"
        }
        fn shown_order(&self) -> Vec<String> {
            vec!["t1".to_string()]
        }
        fn focused_id(&self) -> Option<String> {
            Some("t1".to_string())
        }
        fn hide(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn show(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn focus_and_frame(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn spawn(&mut self, _: Option<CorePoint>) -> Result<String, String> {
            Ok("t2".to_string())
        }
        fn fit_all(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn close_terminal(&mut self, _: &str) -> Result<CommandReply, String> {
            Ok(CommandReply::ok("closed", None))
        }
        fn rename_terminal(&mut self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn terminal_name(&self, id: &str) -> String {
            id.to_string()
        }
        fn selection(&self) -> Vec<String> {
            Vec::new()
        }
        fn select(&mut self, _: &[String]) -> Result<(), String> {
            Ok(())
        }
        fn terminal_selection_text(&self, _: &str) -> String {
            String::new()
        }
        fn selection_clipboard(&self) -> String {
            String::new()
        }
        fn write_clipboard(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn read_clipboard(&mut self) -> Result<String, String> {
            Ok(String::new())
        }
        fn paste_into_terminal(&mut self, _: &str, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn notify(&mut self, _: &str) {}
        fn fullscreen_info(&self) -> FullscreenStatus {
            FullscreenStatus::default()
        }
        fn fullscreen_exit(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn fullscreen_enter_default(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn fullscreen_enter(&mut self, _: &str, _: Option<&str>) -> Result<bool, String> {
            Ok(true)
        }
        fn fullscreen_enter_group(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn fullscreen_toggle_pane(&mut self, _: Option<&str>) -> Result<(), String> {
            Ok(())
        }
        fn fullscreen_text(&mut self, _: i32) -> Result<Option<f64>, String> {
            Ok(Some(14.0))
        }
        fn has_group(&self, _: &str) -> bool {
            false
        }
        fn group_of(&self, _: &str) -> Option<String> {
            None
        }
        fn group_info(&self, gid: &str) -> Result<GroupSummary, String> {
            Err(format!("no group '{gid}'"))
        }
        fn group_name(&self, gid: &str) -> Result<String, String> {
            Err(format!("no group '{gid}'"))
        }
        fn group_create(&mut self, _: &[String]) -> Result<String, String> {
            Ok("g1".to_string())
        }
        fn group_add(&mut self, _: &str, _: &[String]) -> Result<(), String> {
            Ok(())
        }
        fn group_remove(&mut self, _: &[String]) -> Result<(), String> {
            Ok(())
        }
        fn group_ungroup(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn group_nest(&mut self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn group_unnest(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn group_set_layout(
            &mut self,
            _: &str,
            _: &str,
            _: Option<i64>,
            _: Option<f64>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn group_set_columns(&mut self, _: &str, _: usize) -> Result<(), String> {
            Ok(())
        }
        fn group_set_bars(&mut self, _: &str, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn group_set_gap(&mut self, _: &str, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn group_rename(&mut self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn group_move(&mut self, _: &str, _: f64, _: f64) -> Result<(), String> {
            Ok(())
        }
        fn frame_group(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn split_terminal(&mut self, _: &str, _: Option<&str>) -> Result<String, String> {
            Ok("t2".to_string())
        }
        fn focus_pane(&mut self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn group_move_pane(&mut self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn step_focus_history(&mut self, _: i32) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn panel(&self, _: PanelKind) -> PanelPlacement {
            PanelPlacement {
                open: false,
                side: "right".to_string(),
                float: None,
                collapsed: Vec::new(),
                mode: None,
                size: Default::default(),
                section: None,
            }
        }
        fn set_panel(&mut self, _: PanelKind, _: PanelPatch) {}
        fn termd_state(&self) -> String {
            "ok".to_string()
        }
        fn termd_dismiss_lost(&mut self) -> bool {
            false
        }
        fn view_size(&self) -> (f64, f64) {
            (1280.0, 800.0)
        }
        fn terminal_screen_box(&self, _: &str) -> Result<ScreenBox, String> {
            Ok(ScreenBox {
                left: 0.0,
                top: 0.0,
                right: 300.0,
                bottom: 200.0,
            })
        }
        fn group_header_screen_box(&self, _: &str) -> Result<Option<ScreenBox>, String> {
            Ok(None)
        }
        fn open_menu(&mut self, _: MenuTarget, _: CorePoint) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
        fn close_menu(&mut self) {}
        fn config_entries(&self) -> Vec<(String, serde_json::Value)> {
            Vec::new()
        }
        fn config_get(&self, _: &str) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Bool(true))
        }
        fn config_set(
            &mut self,
            _: &str,
            v: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            Ok(v)
        }
        fn config_reset(&mut self, _: &str) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Bool(true))
        }
        fn bus_view(&self) -> BusView {
            BusView {
                snapshot_host: Some("local".to_string()),
                reason: String::new(),
                hosts: Vec::new(),
                stale: None,
            }
        }
        fn terminals_attached_to(&self, _: &str) -> Vec<String> {
            Vec::new()
        }
        fn attach_agent(&mut self, _: &str) -> Result<AttachOutcome, String> {
            Ok(AttachOutcome {
                id: "t1".to_string(),
                existing: true,
            })
        }
        fn agent_set_open(&mut self, _: &str, how: &str) -> Result<AgentOpenResult, String> {
            Ok(AgentOpenResult {
                open: how != "close",
                side: "right".to_string(),
                session: Some("s1".to_string()),
                missing: None,
            })
        }
        fn agent_set_side(&mut self, _: &str, side: &str) -> Result<AgentSideResult, String> {
            Ok(AgentSideResult {
                side: side.to_string(),
            })
        }
        fn agent_set_filter(
            &mut self,
            _: &str,
            _: &str,
            _: &[String],
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({ "ok": true }))
        }
        fn agent_set_bulk_expanded(
            &mut self,
            _: &str,
            _: bool,
            _: &[String],
        ) -> Result<AgentBulkExpandResult, String> {
            Ok(AgentBulkExpandResult { changed: 2 })
        }
        fn agent_toggle_event(
            &mut self,
            _: &str,
            event_id: &str,
            how: &str,
        ) -> Result<AgentToggleEventResult, String> {
            Ok(AgentToggleEventResult {
                event_id: event_id.to_string(),
                expanded: how != "off",
            })
        }
        fn agent_show_full_body(&mut self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn agent_jump(&mut self, _: &str, target: &str) -> Result<AgentJumpResult, String> {
            Ok(AgentJumpResult {
                live: target == "live",
                event_id: if target == "live" {
                    String::new()
                } else {
                    target.to_string()
                },
                offset: if target == "live" { 0 } else { 14 },
            })
        }
        fn agent_load_earlier(&mut self, _: &str) -> Result<AgentEarlierResult, String> {
            Ok(AgentEarlierResult { loaded: 5 })
        }
        fn relay_endpoint(&self) -> Option<(String, u16)> {
            None
        }
        fn set_relay_token(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn lays_out_across_scales_badge_floor_and_empty_states_without_panicking() {
        let ctx = egui::Context::default();
        let mut state = AgentViewPanelState::new();
        let vp = egui::vec2(1280.0, 800.0);

        // Empty and fullscreen inputs emit nothing and want no keyboard.
        let (out, kb) = run_frame(
            &ctx,
            vp,
            Vec::new(),
            &mut state,
            &AgentViewPanelInput::default(),
        );
        assert!(out.is_empty() && !kb);

        let fs_input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(sample_descriptor("t1")),
                placement: placement_at(40, 40, 260, 360, 1.0, true),
                terminal_screen_rect: None,
            }],
            fullscreen: true,
            units: PlacementUnits::Points,
        };
        let (out, kb) = run_frame(&ctx, vp, Vec::new(), &mut state, &fs_input);
        assert!(out.is_empty() && !kb);

        // Multi-scale sweep: zoomed-in (1.75x), base (1.0x), small-scale above badge floor (0.66x),
        // badge mode (0.40x), and clamped tiny minimum rect (28x18 and 8x8).
        for (w, h, scale) in [
            (420, 560, 1.75),
            (260, 380, 1.0),
            (156, 230, 0.66),
            (72, 44, 0.40),
            (28, 18, 0.25),
            (12, 12, 0.80),
        ] {
            let input = AgentViewPanelInput {
                cards: vec![AgentViewCardInput {
                    view: std::sync::Arc::new(sample_descriptor("t1")),
                    placement: placement_at(20, 20, w, h, scale, true),
                    terminal_screen_rect: None,
                }],
                fullscreen: false,
                units: PlacementUnits::Points,
            };
            let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &input);
        }
    }

    #[test]
    fn simulated_clicks_and_escape_emit_router_valid_wall_verbs() {
        let ctx = egui::Context::default();
        let mut state = AgentViewPanelState::new();
        let vp = egui::vec2(1280.0, 900.0);

        let card_input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(sample_descriptor("t1")),
                placement: placement_at(40, 40, 320, 560, 1.0, false),
                terminal_screen_rect: None,
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };

        // Prime layout pass to populate hit rects.
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &card_input);

        let mut all_emitted: Vec<String> = Vec::new();
        let mut click_key = |state: &mut AgentViewPanelState,
                             input: &AgentViewPanelInput,
                             key: &str,
                             btn: egui::PointerButton|
         -> Vec<String> {
            let rect = state
                .hit_rect("t1", key)
                .unwrap_or_else(|| panic!("missing hit rect for t1:{key}"));
            let (out, _) = run_frame(&ctx, vp, click_events(rect.center(), btn), state, input);
            all_emitted.extend(out.clone());
            out
        };

        // Clicking an unfocused card records `clicked_focus_id` and fires the button's verb.
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "side-left",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.side t1 left"]
        );
        assert_eq!(state.take_clicked_focus_id().as_deref(), Some("t1"));
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "side-top",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.side t1 top"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "side-bottom",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.side t1 bottom"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "jump-live",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.jump t1 live"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "expand-all",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.expand t1 all"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "collapse-all",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.collapse t1 all"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "chip-read",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.filter t1 toggle read"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "chip-read",
                egui::PointerButton::Secondary
            ),
            vec!["wall.agent.filter t1 only read"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "load-earlier",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.earlier t1"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "show-e-prompt",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.show t1 e-prompt toggle"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "jump-e-prompt",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.jump t1 e-prompt"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "show-full-e-edit",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.show t1 e-edit full"]
        );

        // Clicking `follow-tail` clears unread state and records `stick_bottom = true`.
        let follow_out = click_key(
            &mut state,
            &card_input,
            "follow-tail",
            egui::PointerButton::Primary,
        );
        assert!(follow_out.is_empty());
        assert_eq!(
            state.take_stick_bottom_changes(),
            vec![("t1".to_string(), true)]
        );

        // Open category menu drawer -> wants_keyboard becomes true; subset buttons emit verbs;
        // Escape closes the drawer and clears wants_keyboard.
        let trigger_pos = state.hit_rect("t1", "toggle-filter-menu").unwrap().center();
        let (_, kb_open) = run_frame(
            &ctx,
            vp,
            click_events(trigger_pos, egui::PointerButton::Primary),
            &mut state,
            &card_input,
        );
        assert!(kb_open && state.card("t1").unwrap().menu_open);

        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "only-tools",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.filter t1 only tools"]
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "exp-noise",
                egui::PointerButton::Primary
            ),
            vec![
                "wall.agent.filter t1 on noise",
                "wall.agent.expand t1 noise"
            ],
            "expanding a currently disabled category enables its filter first"
        );
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "col-tools",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent.collapse t1 tools"]
        );

        let (_, _) = run_frame(
            &ctx,
            vp,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut state,
            &card_input,
        );
        let (_, kb_after_esc) = run_frame(&ctx, vp, Vec::new(), &mut state, &card_input);
        assert!(!kb_after_esc && !state.card("t1").unwrap().menu_open);

        // Close button (`×`)
        assert_eq!(
            click_key(
                &mut state,
                &card_input,
                "close",
                egui::PointerButton::Primary
            ),
            vec!["wall.agent t1 close"]
        );

        // Far-zoom badge click -> `wall.reveal t1`
        let badge_input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(sample_descriptor("t1")),
                placement: placement_at(40, 40, 84, 26, 0.35, true),
                terminal_screen_rect: None,
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };
        let _ = run_frame(&ctx, vp, Vec::new(), &mut state, &badge_input);
        assert_eq!(
            click_key(
                &mut state,
                &badge_input,
                "badge",
                egui::PointerButton::Primary
            ),
            vec!["wall.reveal t1"]
        );

        // Validate EVERY emitted verb string through the real `wall_core` CommandRouter!
        let mut router = CommandRouter::new(RouterStubWall);
        register_wall_commands(&mut router);
        assert!(!all_emitted.is_empty());
        for line in &all_emitted {
            let reply = router.execute(line.as_str());
            assert!(
                !reply.is_err(),
                "verb `{line}` returned error reply: {}",
                reply.text
            );
        }
    }

    #[test]
    fn a_focused_card_stays_under_the_chrome_it_slides_beneath() {
        // A chrome panel (the sidebar's tier) over the card's left half, drawn
        // BEFORE the cards, as the mount draws the sidebar; then a press on the
        // card, which egui answers by raising its layer.
        let ctx = egui::Context::default();
        let vp = egui::vec2(1280.0, 900.0);
        let input = AgentViewPanelInput {
            cards: vec![AgentViewCardInput {
                view: std::sync::Arc::new(sample_descriptor("t1")),
                placement: placement_at(400, 100, 448, 272, 1.0, true),
                terminal_screen_rect: None,
            }],
            fullscreen: false,
            units: PlacementUnits::Points,
        };
        let panel_id = egui::Id::new("probe_chrome_panel");
        let mut state = AgentViewPanelState::new();
        let frame = |events: Vec<egui::Event>, state: &mut AgentViewPanelState| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vp)),
                events,
                ..Default::default()
            };
            let mut out = Vec::new();
            let mut full = ctx.run_ui(raw, |ui| {
                egui::Area::new(panel_id)
                    .order(crate::panels::layer::CHROME)
                    .fixed_pos(egui::pos2(0.0, 0.0))
                    .show(ui.ctx(), |ui| {
                        ui.allocate_exact_size(egui::vec2(600.0, 900.0), egui::Sense::click());
                    });
                let _ = show(ui.ctx(), state, &input, &mut out);
            });
            full.textures_delta.clear();
        };
        let on_card = egui::pos2(700.0, 200.0);
        let under_panel = egui::pos2(500.0, 200.0);
        for events in [
            Vec::new(),
            Vec::new(),
            click_events(on_card, egui::PointerButton::Primary),
            Vec::new(),
        ] {
            frame(events, &mut state);
            let card = ctx
                .layer_id_at(on_card)
                .expect("the card is hit where no panel is");
            assert_eq!(card.order, crate::panels::layer::WORLD);
            assert_eq!(
                ctx.layer_id_at(under_panel).map(|l| l.id),
                Some(panel_id),
                "the panel is under the pointer, not the focused card"
            );
        }
    }

    #[test]
    fn renders_agent_view_cards_and_badge_over_wall_offscreen_to_png() {
        let gpu = glyph_gpu::gpu::test_device::context();

        let (width, height) = (1360u32, 820u32);
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let mut wall_renderer = wall_render::WallRenderer::new(
            &gpu.device,
            &gpu.queue,
            &glyph_text::default_emoji_sheet(),
            format,
            wall_render::WallStyle::default(),
        );

        let placed =
            wall_render::test_pattern::build_overlapping_test_pattern(wall_renderer.metrics());
        let draws: Vec<wall_render::TerminalDraw<'_>> = placed
            .iter()
            .take(1)
            .map(|t| wall_render::TerminalDraw {
                id: t.id,
                screen: &t.screen,
                position: glam::Vec2::new(-52.0, 12.0),
                z: 1.0,
                scale: 1.0,
                focused: true,
                panel_opacity: None,
                border_color: None,
                selection: None,
                hover_link: None,
                square_top: false,
                frame_size: None,
                frame_pad_scale: None,
            })
            .collect();
        let paper = wall_render::PaperStyle::default();
        let wall_frame = wall_render::WallFrame {
            paper: Some(&paper),
            terminals: &draws,
            shapes: &[],
            labels: &[],
        };
        let camera = wall_render::WallCamera::new(glam::Vec2::new(14.0, 0.0), 11.0);

        // Build 4 Agent View placements showcasing:
        // (1) Full 1.0x card with expanded diff + unread follow bar,
        // (2) Small-scale 0.70x card just above the 0.655x badge floor,
        // (3) Far-zoom 0.35x compact badge,
        // (4) Missing/no-agent card.
        let mut no_sess = sample_descriptor("t-missing");
        no_sess.session_id = None;
        no_sess.session = None;
        no_sess.rows.clear();
        no_sess.total_count = 0;
        no_sess.standard_count = 0;
        no_sess.visible_count = 0;
        no_sess.expanded_count = 0;
        no_sess.unread_count = 0;
        no_sess.view_offset = 0;
        no_sess.following = false;
        no_sess.has_earlier = false;
        no_sess.missing = Some("waiting for `agent sessions` in ~/repo…".to_string());

        let panel_input = AgentViewPanelInput {
            cards: vec![
                AgentViewCardInput {
                    view: std::sync::Arc::new(sample_descriptor("t-main")),
                    placement: placement_at(510, 28, 360, 760, 1.0, true),
                    terminal_screen_rect: None,
                },
                AgentViewCardInput {
                    view: std::sync::Arc::new(sample_descriptor("t-small")),
                    placement: placement_at(890, 28, 250, 440, 0.70, false),
                    terminal_screen_rect: None,
                },
                AgentViewCardInput {
                    view: std::sync::Arc::new(sample_descriptor("t-badge")),
                    placement: placement_at(1160, 28, 112, 28, 0.35, false),
                    terminal_screen_rect: None,
                },
                AgentViewCardInput {
                    view: std::sync::Arc::new(no_sess),
                    placement: placement_at(890, 490, 382, 200, 1.0, false),
                    terminal_screen_rect: None,
                },
            ],
            fullscreen: false,
            units: PlacementUnits::Points,
        };

        let egui_ctx = egui::Context::default();
        let mut panel_state = AgentViewPanelState::new();
        let mut egui_renderer =
            egui_wgpu::Renderer::new(&gpu.device, format, egui_wgpu::RendererOptions::default());

        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("agent view offscreen preview"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = texture.create_view(&Default::default());
        let depth_view =
            glyph_gpu::create_depth(&gpu.device, wall_render::WALL_DEPTH_FORMAT, width, height);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("agent view preview encoder"),
            });
        let target = wall_render::WallTarget {
            color_view: &color_view,
            depth_view: &depth_view,
            width,
            height,
        };
        wall_renderer.render(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &target,
            &camera,
            &wall_frame,
        );

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width as f32, height as f32),
            )),
            ..Default::default()
        };
        let mut out_verbs = Vec::new();
        let mut full_output = egui_ctx.run_ui(raw_input, |ui| {
            show(ui.ctx(), &mut panel_state, &panel_input, &mut out_verbs);
        });
        for (id, image_deltas) in full_output.textures_delta.set.drain() {
            for image_delta in image_deltas {
                egui_renderer.update_texture(&gpu.device, &gpu.queue, id, &image_delta);
            }
        }
        let clipped = egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
        assert!(
            !clipped.is_empty(),
            "egui must emit clipped primitives for the 4 cards"
        );
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point: full_output.pixels_per_point,
        };
        let user_cmds = egui_renderer.update_buffers(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &clipped,
            &screen_desc,
        );
        if !user_cmds.is_empty() {
            gpu.queue.submit(user_cmds);
        }
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("agent view egui pass"),
                timestamp_writes: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            egui_renderer.render(&mut pass.forget_lifetime(), &clipped, &screen_desc);
        }

        let unpadded_bpr = width * 4;
        let padded_bpr = unpadded_bpr.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("agent view preview readback"),
            size: u64::from(padded_bpr * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        for id in full_output.textures_delta.free.drain() {
            egui_renderer.free_texture(&id);
        }

        let slice = readback.slice(..);
        glyph_field::map_read(
            &gpu.device,
            &slice,
            glyph_config::settings().gpu.wait_limit(),
            "agent view preview readback",
        );
        let data = slice.get_mapped_range().expect("preview mapped");
        let mut pixels = Vec::with_capacity((unpadded_bpr * height) as usize);
        for row in 0..height {
            let start = (row * padded_bpr) as usize;
            pixels.extend_from_slice(&data[start..start + unpadded_bpr as usize]);
        }
        drop(data);
        readback.unmap();

        // Counterfactual check: verify each of the 4 card rects rendered distinct non-background pixels!
        for (label, rx, ry, rw, rh) in [
            ("1.0x card", 510usize, 28usize, 360usize, 760usize),
            ("0.70x card", 890usize, 28usize, 250usize, 440usize),
            ("badge", 1160usize, 28usize, 112usize, 28usize),
            ("no-session card", 890usize, 490usize, 382usize, 200usize),
        ] {
            let mut distinct_bright = 0usize;
            for y in ry..(ry + rh) {
                for x in rx..(rx + rw) {
                    let i = (y * width as usize + x) * 4;
                    let (r, g, b) = (pixels[i], pixels[i + 1], pixels[i + 2]);
                    if r > 60 || g > 90 || b > 110 {
                        distinct_bright += 1;
                    }
                }
            }
            assert!(
                distinct_bright > 40,
                "{label} rendered no visible foreground glyphs/strokes (bright px = {distinct_bright})"
            );
        }

        let out_png = std::env::var_os("GLYPH_AGENT_VIEW_PREVIEW_PNG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../target/glyph-scratch/agent-view-preview.png")
            });
        if let Some(parent) = out_png.parent() {
            std::fs::create_dir_all(parent).expect("create preview dir");
        }
        image::save_buffer(&out_png, &pixels, width, height, image::ColorType::Rgba8)
            .expect("write agent-view-preview.png");
    }
}
