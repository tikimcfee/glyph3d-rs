//! The kit's minimap (`out/WALL-DESKTOPS-2026-12-11.md`): a small translucent panel
//! in the bottom-right corner drawing [`DesktopsView`] (rows as bands, desktops as
//! containers with inner column slivers, the entered desktop lit, waiting-agent dots
//! and amber slivers, and the visible viewport as an outline). Clicking a desktop emits
//! `wall.go <desktop id>`; dragging the viewport outline emits `wall.pan <x> <y>`;
//! clicking `×` emits `wall.config minimap false`.

use ui_kit::{Rgba, Theme};
use wall_core::desktop_view::{DesktopColumnView, DesktopView, DesktopsView};
use wall_core::dock::UiCovers;
use wall_core::geom::{Point, Rect};

use crate::panels::{format_verb_line, layer};

/// Height of the slim header strip at the top of the minimap panel.
const HEADER_H: f32 = 20.0;
/// Inner padding around the map canvas inside the minimap panel.
const MAP_PAD: f32 = 6.0;
/// Maximum panel width in logical pixels.
const MAX_PANEL_W: f32 = 224.0;
/// Minimum and maximum map-canvas heights in logical pixels.
const MIN_MAP_H: f32 = 74.0;
const MAX_MAP_H: f32 = 136.0;
/// Minimum available canvas width/height required to draw the minimap.
const MIN_AVAIL_W: f32 = 96.0;
const MIN_AVAIL_H: f32 = 68.0;
/// World-space padding fraction added around [`DesktopsView::bounds`].
const BOUNDS_PAD_FRAC: f64 = 0.04;
/// Minimum on-screen size of a drawn unit box so small units remain visible and clickable.
const MIN_UNIT_W: f32 = 5.0;
const MIN_UNIT_H: f32 = 4.0;
/// Codicon close glyph (`Icon::Close` in `kit.rs`).
const GLYPH_CLOSE: char = '\u{ea76}';
const ICON_SCALE: f32 = 1.45;
const CANVAS_ID: &str = "kit_minimap_canvas";

fn c(rgba: Rgba) -> egui::Color32 {
    let [r, g, b, a] = rgba.0;
    egui::Color32::from_rgba_unmultiplied(r, g, b, a)
}

fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(size, crate::ui::kit_family(true))
}

fn icon_font(size: f32) -> egui::FontId {
    egui::FontId::new(size * ICON_SCALE, crate::ui::kit_icon_family())
}

/// Pure uniform-scale world (y-up) ↔ minimap screen (y-down) projection.
#[derive(Clone, Copy, Debug)]
struct MapTransform {
    bounds: Rect,
    scale: f32,
    ox: f32,
    oy: f32,
}

impl MapTransform {
    fn new(raw_bounds: Rect, map_rect: egui::Rect) -> Self {
        let raw_w = raw_bounds.width().max(1.0);
        let raw_h = raw_bounds.height().max(1.0);
        let pad_x = raw_w * BOUNDS_PAD_FRAC;
        let pad_y = raw_h * BOUNDS_PAD_FRAC;
        let bounds = Rect {
            min_x: raw_bounds.min_x - pad_x,
            min_y: raw_bounds.min_y - pad_y,
            max_x: raw_bounds.max_x + pad_x,
            max_y: raw_bounds.max_y + pad_y,
        };
        let bw = bounds.width().max(1.0) as f32;
        let bh = bounds.height().max(1.0) as f32;
        let scale = (map_rect.width() / bw)
            .min(map_rect.height() / bh)
            .max(1e-6);
        let ox = map_rect.min.x + (map_rect.width() - bw * scale) * 0.5;
        let oy = map_rect.min.y + (map_rect.height() - bh * scale) * 0.5;
        Self {
            bounds,
            scale,
            ox,
            oy,
        }
    }

    fn project_rect(self, r: Rect) -> egui::Rect {
        let min_x = self.ox + ((r.min_x - self.bounds.min_x) as f32) * self.scale;
        let max_x = self.ox + ((r.max_x - self.bounds.min_x) as f32) * self.scale;
        let min_y = self.oy + ((self.bounds.max_y - r.max_y) as f32) * self.scale;
        let max_y = self.oy + ((self.bounds.max_y - r.min_y) as f32) * self.scale;
        egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
    }

    fn to_world(self, p: egui::Pos2) -> Point {
        let s = f64::from(self.scale).max(1e-6);
        Point::new(
            self.bounds.min_x + f64::from(p.x - self.ox) / s,
            self.bounds.max_y - f64::from(p.y - self.oy) / s,
        )
    }
}

/// Frozen mapping held across a viewport drag so expanding [`DesktopsView::bounds`]
/// never shifts the coordinate frame under the user's cursor.
#[derive(Clone, Copy, Debug)]
struct MinimapDrag {
    transform: MapTransform,
    grab_offset: (f64, f64),
}

/// Read-only inputs to [`show`].
pub struct MinimapInput<'a> {
    pub desktops: &'a DesktopsView,
    /// Canvas edges covered by the kit's chrome and docked panels (logical px).
    pub covered: UiCovers,
    /// Whether overview mode (`wall.overview`, `⌘O`) is active.
    pub in_overview: bool,
}

/// Transient egui state kept across frames for the minimap.
#[derive(Debug, Default)]
pub struct MinimapState {
    drag: Option<MinimapDrag>,
    /// Panel rect drawn on the last pass (`None` when hidden).
    pub last_rect: Option<egui::Rect>,
    /// Hide (`×`) button rect drawn on the last pass.
    pub close_rect: Option<egui::Rect>,
    /// Drawn desktop rects `(desktop_id, screen_rect)` from the last pass.
    pub unit_rects: Vec<(String, egui::Rect)>,
    /// Drawn column sliver rects `(desktop_id, sliver_rects)` from the last pass.
    pub column_rects: Vec<(String, Vec<egui::Rect>)>,
    /// Drawn viewport outline rect from the last pass.
    pub viewport_rect: Option<egui::Rect>,
}

impl MinimapState {
    /// Reset transient geometry and any in-flight drag when the minimap is hidden.
    pub fn clear(&mut self) {
        self.drag = None;
        self.last_rect = None;
        self.close_rect = None;
        self.unit_rects.clear();
        self.column_rects.clear();
        self.viewport_rect = None;
    }
}

struct DrawnDesktop<'a> {
    desktop: &'a DesktopView,
    row_label: Option<&'a str>,
    floating: bool,
    rect: egui::Rect,
    slivers: Vec<egui::Rect>,
    has_header_stripe: bool,
}

/// Draw the minimap in the bottom-right corner above the status bar and clear of
/// `input.covered`. Returns `true` when the minimap was drawn.
pub fn show<'a>(
    ctx: &egui::Context,
    theme: &Theme,
    input: &MinimapInput<'a>,
    state: &mut MinimapState,
    out: &mut Vec<String>,
) -> bool {
    let canvas_id = egui::Id::new(CANVAS_ID);
    if ctx.dragged_id() != Some(canvas_id) && ctx.drag_stopped_id() != Some(canvas_id) {
        state.drag = None;
    }

    let has_desktops = !input.desktops.is_empty();
    let screen = ctx.content_rect();
    let covered = input
        .covered
        .clamp_to(f64::from(screen.width()), f64::from(screen.height()));
    let bottom = (covered.bottom as f32).max(theme.size.status_bar);
    let body = egui::Rect::from_min_max(
        egui::pos2(
            screen.min.x + covered.left as f32,
            screen.min.y + covered.top as f32,
        ),
        egui::pos2(screen.max.x - covered.right as f32, screen.max.y - bottom),
    );
    let margin = theme.space.md;
    let avail_w = body.width() - margin * 2.0;
    let avail_h = body.height() - margin * 2.0;
    if !has_desktops || avail_w < MIN_AVAIL_W || avail_h < MIN_AVAIL_H {
        state.clear();
        return false;
    }

    let panel_w = MAX_PANEL_W.min(avail_w);
    let bw = input.desktops.bounds.width().max(1.0) as f32;
    let bh = input.desktops.bounds.height().max(1.0) as f32;
    let map_w = (panel_w - MAP_PAD * 2.0).max(16.0);
    let max_map_h = MAX_MAP_H.min((avail_h - HEADER_H - MAP_PAD * 2.0).max(16.0));
    let min_map_h = MIN_MAP_H.min(max_map_h);
    let map_h = (map_w * (bh / bw)).clamp(min_map_h, max_map_h);
    let panel_h = (HEADER_H + map_h + MAP_PAD * 2.0).min(avail_h);

    let panel_rect = egui::Rect::from_min_size(
        egui::pos2(body.max.x - margin - panel_w, body.max.y - margin - panel_h),
        egui::vec2(panel_w, panel_h),
    );
    let header_rect = egui::Rect::from_min_size(panel_rect.min, egui::vec2(panel_w, HEADER_H));
    let map_rect = egui::Rect::from_min_max(
        egui::pos2(panel_rect.min.x + MAP_PAD, header_rect.max.y + MAP_PAD),
        egui::pos2(panel_rect.max.x - MAP_PAD, panel_rect.max.y - MAP_PAD),
    );

    let base_transform = MapTransform::new(input.desktops.bounds, map_rect);
    let transform = state.drag.map_or(base_transform, |d| d.transform);

    let attention_count = input.desktops.desktops().filter(|d| d.attention).count();
    let any_entered = input.desktops.entered.is_some();
    let mut drawn: Vec<DrawnDesktop<'a>> = Vec::new();
    let push_desktop = |drawn: &mut Vec<DrawnDesktop<'a>>,
                        d: &'a DesktopView,
                        row_label: Option<&'a str>,
                        floating: bool| {
        let rect = clamp_unit_rect(transform.project_rect(d.rect), map_rect);
        let has_header_stripe = d.group && rect.height() >= 8.0;
        let slivers = project_column_slivers(rect, &d.columns, has_header_stripe);
        drawn.push(DrawnDesktop {
            desktop: d,
            row_label,
            floating,
            rect,
            slivers,
            has_header_stripe,
        });
    };
    for row in &input.desktops.rows {
        for d in &row.desktops {
            push_desktop(&mut drawn, d, Some(&row.label), false);
        }
    }
    for d in &input.desktops.floating {
        push_desktop(&mut drawn, d, None, true);
    }

    let vp_rect = clamp_viewport_rect(transform.project_rect(input.desktops.viewport), map_rect);

    let mut close_rect_out = None;
    egui::Area::new(egui::Id::new("kit_minimap"))
        .order(layer::CHROME)
        .fixed_pos(panel_rect.min)
        .default_size(panel_rect.size())
        .constrain(false)
        .show(ctx, |ui| {
            let p = ui.painter();
            // Translucent rounded container.
            p.rect(
                panel_rect,
                theme.radius.md,
                c(theme.surface.panel.with_alpha(208)),
                egui::Stroke::new(1.0, c(theme.border.strong.with_alpha(210))),
                egui::StrokeKind::Inside,
            );
            // Header strip: title + optional waiting count + hide button.
            let close_rect = egui::Rect::from_center_size(
                egui::pos2(header_rect.max.x - 11.0, header_rect.center().y),
                egui::vec2(16.0, 16.0),
            );
            close_rect_out = Some(close_rect);
            let title_x = header_rect.min.x + MAP_PAD + 1.0;
            let content_max_x = close_rect.min.x - 4.0;
            let title_ink = if input.in_overview {
                theme.accent
            } else {
                theme.text.muted
            };
            const BADGE_GAP: f32 = 8.0;
            const BADGE_DOT_R: f32 = 2.6;
            const BADGE_TEXT_OFFSET: f32 = 5.0;
            let count_galley = (attention_count > 0).then(|| {
                p.layout_no_wrap(attention_count.to_string(), medium(9.5), c(theme.tone.warn))
            });
            let badge_w = count_galley
                .as_ref()
                .map_or(0.0, |g| BADGE_GAP + BADGE_TEXT_OFFSET + g.size().x);
            let mut title_galley = p.layout_no_wrap(
                if input.in_overview { "OVERVIEW" } else { "MAP" }.to_owned(),
                medium(9.5),
                c(title_ink),
            );
            if input.in_overview && title_x + title_galley.size().x + badge_w > content_max_x {
                title_galley = p.layout_no_wrap("OVR".to_owned(), medium(9.5), c(title_ink));
            }
            let title_pos = egui::pos2(
                title_x,
                header_rect.center().y - title_galley.size().y * 0.5,
            );
            let after_title_x = title_pos.x + title_galley.size().x;
            let header_left_clip = egui::Rect::from_min_max(
                header_rect.min,
                egui::pos2(content_max_x.max(header_rect.min.x), header_rect.max.y),
            );
            let lp = p.with_clip_rect(header_left_clip);
            lp.galley(title_pos, title_galley, c(title_ink));
            if let Some(count_galley) = count_galley {
                let dot_x = after_title_x + BADGE_GAP;
                let text_x = dot_x + BADGE_TEXT_OFFSET;
                if text_x + count_galley.size().x <= content_max_x {
                    lp.circle_filled(
                        egui::pos2(dot_x, header_rect.center().y),
                        BADGE_DOT_R,
                        c(theme.tone.warn),
                    );
                    lp.galley(
                        egui::pos2(text_x, header_rect.center().y - count_galley.size().y * 0.5),
                        count_galley,
                        c(theme.tone.warn),
                    );
                } else if dot_x + BADGE_DOT_R <= content_max_x {
                    lp.circle_filled(
                        egui::pos2(dot_x, header_rect.center().y),
                        BADGE_DOT_R,
                        c(theme.tone.warn),
                    );
                }
            }
            let close_resp = ui
                .interact(
                    close_rect,
                    egui::Id::new("kit_minimap_close"),
                    egui::Sense::click(),
                )
                .on_hover_text("Hide minimap");
            if close_resp.hovered() {
                p.rect_filled(close_rect, theme.radius.sm, c(theme.surface.selected));
            }
            p.text(
                close_rect.center(),
                egui::Align2::CENTER_CENTER,
                GLYPH_CLOSE,
                icon_font(11.0),
                c(if close_resp.hovered() {
                    theme.text.primary
                } else {
                    theme.text.muted
                }),
            );
            if close_resp.clicked() {
                out.push(format_verb_line(&[
                    "wall.config".into(),
                    "minimap".into(),
                    "false".into(),
                ]));
            }
            p.line_segment(
                [header_rect.left_bottom(), header_rect.right_bottom()],
                egui::Stroke::new(1.0, c(theme.border.subtle.with_alpha(170))),
            );

            // Interact on the map canvas before painting so hover state is available.
            let resp = ui.interact(map_rect, canvas_id, egui::Sense::click_and_drag());
            let hover_pos = resp
                .hovered()
                .then(|| ctx.input(|i| i.pointer.hover_pos()))
                .flatten();
            let hovered_idx = if state.drag.is_none() {
                hover_pos.and_then(|pos| hit_desktop(&drawn, pos))
            } else {
                None
            };

            // 1. Row bands (one translucent horizontal band per non-empty row).
            for row in &input.desktops.rows {
                let row_rects: Vec<Rect> = row.desktops.iter().map(|d| d.rect).collect();
                if let Some(u_rect) = wall_core::layout::union_rect(&row_rects) {
                    let band = transform
                        .project_rect(u_rect)
                        .expand2(egui::vec2(3.0, 2.5))
                        .intersect(map_rect);
                    if band.is_positive() {
                        p.rect(
                            band,
                            2.5,
                            c(theme.surface.raised.with_alpha(195)),
                            egui::Stroke::new(0.75, c(theme.border.strong.with_alpha(125))),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }

            // 2. Desktop containers with inner column slivers, entered highlight, and
            //    waiting-agent dots.
            for (idx, item) in drawn.iter().enumerate() {
                let d = item.desktop;
                let is_hovered = hovered_idx == Some(idx);
                let is_lit = d.entered || (!any_entered && d.focused);
                let (fill, stroke) = if d.entered {
                    (
                        c(theme.accent.with_alpha(72)),
                        egui::Stroke::new(1.5, c(theme.accent)),
                    )
                } else if is_lit {
                    (
                        c(theme.accent.with_alpha(52)),
                        egui::Stroke::new(1.25, c(theme.accent.with_alpha(225))),
                    )
                } else if is_hovered {
                    (
                        c(theme.surface.selected.with_alpha(245)),
                        egui::Stroke::new(1.0, c(theme.text.secondary)),
                    )
                } else if d.attention {
                    (
                        c(theme.surface.panel.with_alpha(235)),
                        egui::Stroke::new(1.0, c(theme.tone.warn.with_alpha(210))),
                    )
                } else if item.floating {
                    (
                        c(theme.surface.panel.with_alpha(175)),
                        egui::Stroke::new(1.0, c(theme.text.muted.with_alpha(170))),
                    )
                } else {
                    (
                        c(theme.surface.panel.with_alpha(230)),
                        egui::Stroke::new(1.0, c(theme.border.strong.with_alpha(205))),
                    )
                };
                p.rect(item.rect, 1.5, fill, stroke, egui::StrokeKind::Inside);
                if item.has_header_stripe {
                    let stripe = egui::Rect::from_min_max(
                        egui::pos2(item.rect.min.x + 1.0, item.rect.min.y + 1.0),
                        egui::pos2(
                            item.rect.max.x - 1.0,
                            (item.rect.min.y + 2.8).min(item.rect.max.y),
                        ),
                    );
                    let stripe_ink = if d.entered {
                        theme.accent.with_alpha(200)
                    } else if is_lit {
                        theme.accent.with_alpha(150)
                    } else {
                        theme.border.strong.with_alpha(220)
                    };
                    p.rect_filled(stripe, 0.5, c(stripe_ink));
                }
                for (col, sliver) in d.columns.iter().zip(&item.slivers) {
                    let (s_fill, s_stroke) = if col.attention {
                        (
                            c(theme.tone.warn.with_alpha(130)),
                            egui::Stroke::new(0.75, c(theme.tone.warn.with_alpha(220))),
                        )
                    } else if col.active && is_lit {
                        (
                            c(theme.accent.with_alpha(145)),
                            egui::Stroke::new(0.75, c(theme.accent.with_alpha(230))),
                        )
                    } else if col.active && d.focused {
                        (
                            c(theme.accent.with_alpha(95)),
                            egui::Stroke::new(0.5, c(theme.accent.with_alpha(180))),
                        )
                    } else {
                        (
                            c(theme.surface.selected.with_alpha(225)),
                            egui::Stroke::new(0.5, c(theme.border.strong.with_alpha(165))),
                        )
                    };
                    p.rect(*sliver, 1.0, s_fill, s_stroke, egui::StrokeKind::Inside);
                    if col.tabbed && col.panes.len() > 1 && sliver.height() >= 6.0 {
                        let cap = egui::Rect::from_min_max(
                            sliver.min,
                            egui::pos2(sliver.max.x, (sliver.min.y + 1.5).min(sliver.max.y)),
                        );
                        p.rect_filled(cap, 0.5, c(theme.text.secondary.with_alpha(180)));
                    } else if !col.tabbed && col.panes.len() > 1 && sliver.height() >= 8.0 {
                        let splits = col.panes.len().min(4);
                        for k in 1..splits {
                            let y = sliver.min.y + sliver.height() * (k as f32 / splits as f32);
                            p.line_segment(
                                [
                                    egui::pos2(sliver.min.x + 0.5, y),
                                    egui::pos2(sliver.max.x - 0.5, y),
                                ],
                                egui::Stroke::new(0.5, c(theme.surface.panel.with_alpha(190))),
                            );
                        }
                    }
                }
                if d.attention {
                    let dot_center = egui::pos2(
                        (item.rect.max.x - 1.0).clamp(map_rect.min.x + 4.0, map_rect.max.x - 4.0),
                        (item.rect.min.y + 1.0).clamp(map_rect.min.y + 4.0, map_rect.max.y - 4.0),
                    );
                    p.circle_filled(dot_center, 4.0, c(theme.surface.panel));
                    p.circle_filled(dot_center, 2.8, c(theme.tone.warn));
                }
            }

            // 3. Viewport outline (drawn on top so it stays readable over dense rows).
            let dragging = (state.drag.is_some() && !resp.drag_stopped())
                || resp.dragged_by(egui::PointerButton::Primary);
            let vp_fill = if dragging {
                c(theme.text.primary.with_alpha(32))
            } else {
                c(theme.text.primary.with_alpha(18))
            };
            let vp_stroke = if dragging {
                egui::Stroke::new(1.5, c(theme.accent))
            } else {
                egui::Stroke::new(1.5, c(theme.text.primary.with_alpha(215)))
            };
            p.rect(vp_rect, 2.0, vp_fill, vp_stroke, egui::StrokeKind::Inside);

            // Cursor & hover tooltip.
            if dragging {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if let Some(idx) = hovered_idx {
                let item = &drawn[idx];
                let d = item.desktop;
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                let mut tip = d.label.clone();
                if let Some(row_label) = item.row_label {
                    tip.push_str(&format!(" · {row_label}"));
                }
                if d.columns.len() > 1 {
                    tip.push_str(&format!(
                        " · {} cols, {} panes",
                        d.columns.len(),
                        d.pane_count
                    ));
                } else if d.pane_count > 1 {
                    tip.push_str(&format!(" · {} panes", d.pane_count));
                }
                if d.entered {
                    tip.push_str(" · entered");
                }
                if d.attention {
                    tip.push_str(" · waiting");
                }
                let _ = resp.clone().on_hover_text(tip);
            } else if hover_pos.is_some_and(|pos| vp_rect.expand(4.0).contains(pos)) {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }

            // Drag viewport outline (or anywhere on map) -> `wall.pan <x> <y>`.
            if resp.drag_started_by(egui::PointerButton::Primary) {
                if let Some(press) = ctx.input(|i| {
                    i.pointer
                        .press_origin()
                        .or_else(|| i.pointer.interact_pos())
                }) {
                    let p_world = base_transform.to_world(press);
                    let grab_offset = if vp_rect.expand(6.0).contains(press) {
                        let vp = input.desktops.viewport;
                        (
                            0.5 * (vp.min_x + vp.max_x) - p_world.x,
                            0.5 * (vp.min_y + vp.max_y) - p_world.y,
                        )
                    } else {
                        (0.0, 0.0)
                    };
                    state.drag = Some(MinimapDrag {
                        transform: base_transform,
                        grab_offset,
                    });
                }
            }
            if resp.dragged_by(egui::PointerButton::Primary) {
                if let (Some(drag), Some(pos)) =
                    (state.drag, ctx.input(|i| i.pointer.interact_pos()))
                {
                    let p_world = drag.transform.to_world(pos);
                    let tx = p_world.x + drag.grab_offset.0;
                    let ty = p_world.y + drag.grab_offset.1;
                    let vp = input.desktops.viewport;
                    let cur_cx = 0.5 * (vp.min_x + vp.max_x);
                    let cur_cy = 0.5 * (vp.min_y + vp.max_y);
                    if (tx - cur_cx).hypot(ty - cur_cy) > 1e-3 {
                        out.push(format_verb_line(&[
                            "wall.pan".into(),
                            format!("{tx:.3}"),
                            format!("{ty:.3}"),
                        ]));
                    }
                }
            }
            if resp.drag_stopped() {
                state.drag = None;
            }
            // Click a desktop -> `wall.go <desktop id>`; click empty space -> `wall.pan <x> <y>`.
            if resp.clicked_by(egui::PointerButton::Primary) {
                if let Some(pos) = resp.interact_pointer_pos() {
                    if let Some(idx) = hit_desktop(&drawn, pos) {
                        out.push(format_verb_line(&[
                            "wall.go".into(),
                            drawn[idx].desktop.id.clone(),
                        ]));
                    } else {
                        let p_world = transform.to_world(pos);
                        out.push(format_verb_line(&[
                            "wall.pan".into(),
                            format!("{:.3}", p_world.x),
                            format!("{:.3}", p_world.y),
                        ]));
                    }
                }
            }

            // Claim the whole panel area so clicks over the minimap never fall through.
            ui.allocate_rect(panel_rect, egui::Sense::hover());
        });

    state.last_rect = Some(panel_rect);
    state.close_rect = close_rect_out;
    state.unit_rects = drawn
        .iter()
        .map(|item| (item.desktop.id.clone(), item.rect))
        .collect();
    state.column_rects = drawn
        .iter()
        .map(|item| (item.desktop.id.clone(), item.slivers.clone()))
        .collect();
    state.viewport_rect = Some(vp_rect);
    true
}

/// Lay out one horizontal sliver per column strictly inside `desktop_screen`,
/// proportional to each column's world width with a 1 px gutter between adjacent columns.
fn project_column_slivers(
    desktop_screen: egui::Rect,
    columns: &[DesktopColumnView],
    has_header_stripe: bool,
) -> Vec<egui::Rect> {
    if columns.is_empty() {
        return Vec::new();
    }
    let top_inset = if has_header_stripe { 3.5 } else { 1.5 };
    let inner = egui::Rect::from_min_max(
        egui::pos2(desktop_screen.min.x + 1.5, desktop_screen.min.y + top_inset),
        egui::pos2(desktop_screen.max.x - 1.5, desktop_screen.max.y - 1.5),
    );
    if inner.width() < 3.0 || inner.height() < 2.5 {
        return Vec::new();
    }
    let n = columns.len();
    let gap = if n > 1 && inner.width() >= (n as f32) * 3.0 {
        1.0_f32
    } else {
        0.0
    };
    let usable_w = (inner.width() - gap * ((n - 1) as f32)).max(1.0);
    let weights: Vec<f32> = columns
        .iter()
        .map(|col| (col.rect.width().max(0.0) as f32).max(1e-3))
        .collect();
    let total_w: f32 = weights.iter().sum::<f32>().max(1e-3);
    let min_sw = (usable_w / (n as f32)).min(1.0);
    let mut out = Vec::with_capacity(n);
    let mut x = inner.min.x;
    for (i, w) in weights.into_iter().enumerate() {
        let remaining = (inner.max.x - x).max(0.0);
        let sw = if i + 1 == n {
            remaining
        } else {
            (usable_w * (w / total_w)).max(min_sw).min(remaining)
        };
        out.push(egui::Rect::from_min_max(
            egui::pos2(x, inner.min.y),
            egui::pos2((x + sw).min(inner.max.x), inner.max.y),
        ));
        x = (x + sw + gap).min(inner.max.x);
    }
    out
}

fn clamp_unit_rect(projected: egui::Rect, map_rect: egui::Rect) -> egui::Rect {
    let w = projected.width().max(MIN_UNIT_W).min(map_rect.width());
    let h = projected.height().max(MIN_UNIT_H).min(map_rect.height());
    let cx = projected
        .center()
        .x
        .clamp(map_rect.min.x + w * 0.5, map_rect.max.x - w * 0.5);
    let cy = projected
        .center()
        .y
        .clamp(map_rect.min.y + h * 0.5, map_rect.max.y - h * 0.5);
    egui::Rect::from_center_size(egui::pos2(cx, cy), egui::vec2(w, h))
}

fn clamp_viewport_rect(projected: egui::Rect, map_rect: egui::Rect) -> egui::Rect {
    let clipped = projected.intersect(map_rect);
    if clipped.width() >= 4.0 && clipped.height() >= 4.0 {
        return clipped;
    }
    clamp_unit_rect(projected, map_rect)
}

fn hit_desktop(desktops: &[DrawnDesktop<'_>], pos: egui::Pos2) -> Option<usize> {
    desktops
        .iter()
        .enumerate()
        .rev()
        .find(|(_, d)| d.rect.expand(2.0).contains(pos))
        .map(|(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wall_core::desktop_view::{DesktopColumnView, DesktopRowView, DesktopView, DesktopsView};

    fn single_col_desktop(
        id: &str,
        group: bool,
        label: &str,
        rect: Rect,
        focused: bool,
        attention: bool,
    ) -> DesktopView {
        DesktopView {
            id: id.into(),
            group,
            label: label.into(),
            rect,
            columns: vec![DesktopColumnView {
                rect,
                panes: vec![id.into()],
                active_pane: 0,
                active: true,
                tabbed: false,
                full_width: false,
                attention,
            }],
            active_column: 0,
            pane_count: 1,
            entered: false,
            focused,
            attention,
        }
    }

    fn sample_strips() -> DesktopsView {
        let u1 = DesktopView {
            id: "g1".into(),
            group: true,
            label: "team".into(),
            rect: Rect {
                min_x: 0.0,
                min_y: 100.0,
                max_x: 80.0,
                max_y: 160.0,
            },
            columns: vec![
                DesktopColumnView {
                    rect: Rect {
                        min_x: 2.0,
                        min_y: 102.0,
                        max_x: 38.0,
                        max_y: 158.0,
                    },
                    panes: vec!["t1".into(), "t2".into()],
                    active_pane: 0,
                    active: true,
                    tabbed: false,
                    full_width: false,
                    attention: false,
                },
                DesktopColumnView {
                    rect: Rect {
                        min_x: 42.0,
                        min_y: 102.0,
                        max_x: 78.0,
                        max_y: 158.0,
                    },
                    panes: vec!["t3".into()],
                    active_pane: 0,
                    active: false,
                    tabbed: false,
                    full_width: false,
                    attention: false,
                },
            ],
            active_column: 0,
            pane_count: 3,
            entered: false,
            focused: true,
            attention: false,
        };
        let u2 = single_col_desktop(
            "gx-bot",
            false,
            "bot",
            Rect {
                min_x: 100.0,
                min_y: 100.0,
                max_x: 180.0,
                max_y: 160.0,
            },
            false,
            true,
        );
        let u3 = single_col_desktop(
            "t3",
            false,
            "shell",
            Rect {
                min_x: 0.0,
                min_y: 0.0,
                max_x: 90.0,
                max_y: 50.0,
            },
            false,
            false,
        );
        let viewport = Rect {
            min_x: -10.0,
            min_y: 80.0,
            max_x: 110.0,
            max_y: 180.0,
        };
        let bounds = Rect {
            min_x: -10.0,
            min_y: 0.0,
            max_x: 180.0,
            max_y: 180.0,
        };
        DesktopsView {
            rows: vec![
                DesktopRowView {
                    id: "host:".into(),
                    label: "here".into(),
                    desktops: vec![u1, u2],
                },
                DesktopRowView {
                    id: "shells".into(),
                    label: "shells".into(),
                    desktops: vec![u3],
                },
            ],
            floating: Vec::new(),
            entered: None,
            viewport,
            bounds,
        }
    }

    fn run_pass_opts(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        desktops: &DesktopsView,
        covered_left: f32,
        in_overview: bool,
        state: &mut MinimapState,
    ) -> (Vec<String>, bool, egui::FullOutput) {
        let theme = crate::kit::configured_theme();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut out = Vec::new();
        let mut shown = false;
        let full = crate::ui::headless_pass(ctx, raw, |ui| {
            shown = show(
                ui.ctx(),
                &theme,
                &MinimapInput {
                    desktops,
                    covered: UiCovers {
                        left: f64::from(covered_left),
                        right: 0.0,
                        top: 0.0,
                        bottom: f64::from(theme.size.status_bar),
                    },
                    in_overview,
                },
                state,
                &mut out,
            );
        });
        (out, shown, full)
    }

    fn run_pass(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        desktops: &DesktopsView,
        covered_left: f32,
        state: &mut MinimapState,
    ) -> (Vec<String>, bool, egui::FullOutput) {
        run_pass_opts(ctx, time, events, desktops, covered_left, false, state)
    }

    fn button_kind(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        button_kind(pos, egui::PointerButton::Primary, pressed)
    }

    fn walk_shapes<'a>(
        shapes: &'a [egui::epaint::ClippedShape],
        f: &mut impl FnMut(&'a egui::epaint::Shape),
    ) {
        fn visit<'a>(shape: &'a egui::epaint::Shape, f: &mut impl FnMut(&'a egui::epaint::Shape)) {
            if let egui::epaint::Shape::Vec(children) = shape {
                for ch in children {
                    visit(ch, f);
                }
            } else {
                f(shape);
            }
        }
        for cs in shapes {
            visit(&cs.shape, f);
        }
    }

    #[test]
    fn minimap_places_bottom_right_clear_of_rail_clicks_unit_drags_viewport_and_hides() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let strips = sample_strips();
        let mut state = MinimapState::default();

        // Warm up two passes so egui lays out the area.
        for t in [0.0, 0.05] {
            let (_, shown, _) = run_pass(&ctx, t, Vec::new(), &strips, 308.0, &mut state);
            assert!(shown);
        }
        let panel = state.last_rect.expect("minimap rect");
        assert!(
            panel.min.x > 308.0,
            "minimap sits clear of left rail+panel: {panel:?}"
        );
        assert!(
            panel.max.y < 900.0 - crate::kit::configured_theme().size.status_bar,
            "minimap sits above status bar: {panel:?}"
        );
        assert_eq!(state.unit_rects.len(), 3);

        // Click unit `gx-bot` -> emits `wall.go gx-bot`.
        let bot_center = state
            .unit_rects
            .iter()
            .find(|(id, _)| id == "gx-bot")
            .expect("gx-bot rect")
            .1
            .center();
        let _ = run_pass(
            &ctx,
            0.1,
            vec![egui::Event::PointerMoved(bot_center)],
            &strips,
            308.0,
            &mut state,
        );
        let _ = run_pass(
            &ctx,
            0.15,
            vec![button(bot_center, true)],
            &strips,
            308.0,
            &mut state,
        );
        let (verbs, _, _) = run_pass(
            &ctx,
            0.2,
            vec![button(bot_center, false)],
            &strips,
            308.0,
            &mut state,
        );
        assert_eq!(verbs, vec!["wall.go gx-bot"]);

        // Drag the viewport outline right and down -> emits `wall.pan <x> <y>` with x > initial cx, y < initial cy.
        let vp_center = state.viewport_rect.expect("viewport rect").center();
        let drag_to = vp_center + egui::vec2(24.0, 16.0);
        let _ = run_pass(
            &ctx,
            0.3,
            vec![egui::Event::PointerMoved(vp_center)],
            &strips,
            308.0,
            &mut state,
        );
        let _ = run_pass(
            &ctx,
            0.35,
            vec![button(vp_center, true)],
            &strips,
            308.0,
            &mut state,
        );
        let (pan_verbs, _, _) = run_pass(
            &ctx,
            0.4,
            vec![egui::Event::PointerMoved(drag_to)],
            &strips,
            308.0,
            &mut state,
        );
        let _ = run_pass(
            &ctx,
            0.45,
            vec![button(drag_to, false)],
            &strips,
            308.0,
            &mut state,
        );
        assert!(state.drag.is_none(), "drag cleared on release");
        let pan_line = pan_verbs
            .iter()
            .find(|v| v.starts_with("wall.pan "))
            .unwrap_or_else(|| panic!("expected wall.pan verb, got {pan_verbs:?}"));
        let parts: Vec<&str> = pan_line.split_whitespace().collect();
        let px: f64 = parts[1].parse().expect("pan x");
        let py: f64 = parts[2].parse().expect("pan y");
        let orig_cx = 0.5 * (strips.viewport.min_x + strips.viewport.max_x);
        let orig_cy = 0.5 * (strips.viewport.min_y + strips.viewport.max_y);
        assert!(px > orig_cx + 10.0, "dragged right: {px} > {orig_cx}");
        assert!(
            py < orig_cy - 5.0,
            "dragged down (world y-up): {py} < {orig_cy}"
        );

        // Click the `×` button -> emits `wall.config minimap false`.
        let close = state.close_rect.expect("close rect").center();
        let _ = run_pass(
            &ctx,
            0.6,
            vec![egui::Event::PointerMoved(close)],
            &strips,
            308.0,
            &mut state,
        );
        let _ = run_pass(
            &ctx,
            0.65,
            vec![button(close, true)],
            &strips,
            308.0,
            &mut state,
        );
        let (hide_verbs, _, _) = run_pass(
            &ctx,
            0.7,
            vec![button(close, false)],
            &strips,
            308.0,
            &mut state,
        );
        assert_eq!(hide_verbs, vec!["wall.config minimap false"]);
    }

    #[test]
    fn empty_strips_draws_nothing_and_clears_state() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let mut state = MinimapState::default();
        let (_, shown, _) = run_pass(
            &ctx,
            0.0,
            Vec::new(),
            &DesktopsView::default(),
            48.0,
            &mut state,
        );
        assert!(!shown);
        assert!(state.last_rect.is_none());
    }

    #[test]
    fn secondary_and_middle_drags_do_not_highlight_or_grab_or_pan() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = crate::kit::configured_theme();
        let accent = c(theme.accent);
        let strips = sample_strips();
        let mut state = MinimapState::default();

        for t in [0.0, 0.05] {
            let (_, shown, _) = run_pass(&ctx, t, Vec::new(), &strips, 308.0, &mut state);
            assert!(shown);
        }
        let vp_rect = state.viewport_rect.expect("viewport rect");
        let vp_center = vp_rect.center();
        let drag_to = vp_center + egui::vec2(24.0, 16.0);

        let vp_is_accent = |full: &egui::FullOutput| -> bool {
            let mut found = false;
            walk_shapes(&full.shapes, &mut |shape| {
                if let egui::epaint::Shape::Rect(r) = shape {
                    let close = (r.rect.min - vp_rect.min).length() < 0.5
                        && (r.rect.max - vp_rect.max).length() < 0.5;
                    if close && r.stroke.color == accent {
                        found = true;
                    }
                }
            });
            found
        };

        let mut t = 0.1;
        for btn in [egui::PointerButton::Secondary, egui::PointerButton::Middle] {
            let _ = run_pass(
                &ctx,
                t,
                vec![egui::Event::PointerMoved(vp_center)],
                &strips,
                308.0,
                &mut state,
            );
            t += 0.05;
            let (v_down, _, f_down) = run_pass(
                &ctx,
                t,
                vec![button_kind(vp_center, btn, true)],
                &strips,
                308.0,
                &mut state,
            );
            assert!(v_down.is_empty(), "{btn:?} down must not emit verbs");
            assert_ne!(
                f_down.platform_output.cursor_icon,
                egui::CursorIcon::Grabbing,
                "{btn:?} press must not set Grabbing cursor"
            );
            assert!(
                !vp_is_accent(&f_down),
                "{btn:?} press must not highlight viewport outline"
            );
            t += 0.05;
            let (v_move, _, f_move) = run_pass(
                &ctx,
                t,
                vec![egui::Event::PointerMoved(drag_to)],
                &strips,
                308.0,
                &mut state,
            );
            assert!(v_move.is_empty(), "{btn:?} drag must not emit wall.pan");
            assert_ne!(
                f_move.platform_output.cursor_icon,
                egui::CursorIcon::Grabbing,
                "{btn:?} drag must not set Grabbing cursor"
            );
            assert!(
                !vp_is_accent(&f_move),
                "{btn:?} drag must not highlight viewport outline"
            );
            t += 0.05;
            let _ = run_pass(
                &ctx,
                t,
                vec![button_kind(drag_to, btn, false)],
                &strips,
                308.0,
                &mut state,
            );
            t += 0.05;
        }

        // Countercheck: a Primary drag DOES set Grabbing, highlights viewport outline, and pans.
        let _ = run_pass(
            &ctx,
            t,
            vec![egui::Event::PointerMoved(vp_center)],
            &strips,
            308.0,
            &mut state,
        );
        t += 0.05;
        let _ = run_pass(
            &ctx,
            t,
            vec![button(vp_center, true)],
            &strips,
            308.0,
            &mut state,
        );
        t += 0.05;
        let (v_primary, _, f_primary) = run_pass(
            &ctx,
            t,
            vec![egui::Event::PointerMoved(drag_to)],
            &strips,
            308.0,
            &mut state,
        );
        assert_eq!(
            f_primary.platform_output.cursor_icon,
            egui::CursorIcon::Grabbing,
            "primary drag must set Grabbing cursor"
        );
        assert!(
            vp_is_accent(&f_primary),
            "primary drag must highlight viewport outline with accent"
        );
        assert!(
            v_primary.iter().any(|v| v.starts_with("wall.pan ")),
            "primary drag must emit wall.pan"
        );
        t += 0.05;
        let (_, _, f_up) = run_pass(
            &ctx,
            t,
            vec![button(drag_to, false)],
            &strips,
            308.0,
            &mut state,
        );
        assert_ne!(
            f_up.platform_output.cursor_icon,
            egui::CursorIcon::Grabbing,
            "releasing primary drag clears Grabbing cursor"
        );
        assert!(
            !vp_is_accent(&f_up),
            "releasing primary drag clears viewport accent highlight"
        );
    }

    #[test]
    fn narrow_overview_header_with_waiting_badge_never_overlaps_close_button() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = crate::kit::configured_theme();
        let margin = theme.space.md;
        // Leave exactly MIN_AVAIL_W so panel_w == MIN_AVAIL_W (96 px).
        let covered_left = 1400.0 - MIN_AVAIL_W - margin * 2.0;
        let mut strips = sample_strips();
        // Add 11 more waiting desktops (12 total) to stress a 2-digit badge at minimum width.
        for i in 0..11 {
            strips.rows[0].desktops.push(single_col_desktop(
                &format!("gx-wait-{i}"),
                false,
                &format!("w{i}"),
                Rect {
                    min_x: 200.0 + f64::from(i) * 40.0,
                    min_y: 100.0,
                    max_x: 230.0 + f64::from(i) * 40.0,
                    max_y: 150.0,
                },
                false,
                true,
            ));
        }

        let mut state = MinimapState::default();
        // Pass 0 is egui's area sizing pass; pass 1 paints the header shapes.
        let _ = run_pass_opts(
            &ctx,
            0.0,
            Vec::new(),
            &strips,
            covered_left,
            true,
            &mut state,
        );
        let (_, shown, full) = run_pass_opts(
            &ctx,
            0.05,
            Vec::new(),
            &strips,
            covered_left,
            true,
            &mut state,
        );
        assert!(shown, "minimap draws at minimum available width");
        let panel = state.last_rect.expect("panel rect");
        assert!(
            (panel.width() - MIN_AVAIL_W).abs() < 1e-3,
            "expected panel_w == {MIN_AVAIL_W}, got {}",
            panel.width()
        );
        let header_rect = egui::Rect::from_min_size(panel.min, egui::vec2(panel.width(), HEADER_H));
        let close_rect = state.close_rect.expect("close rect");
        let close_glyph = GLYPH_CLOSE.to_string();

        let mut saw_title = false;
        let mut saw_count = false;
        let mut saw_dot = false;
        walk_shapes(&full.shapes, &mut |shape| match shape {
            egui::epaint::Shape::Text(ts) if header_rect.contains(ts.pos) => {
                let text = ts.galley.text();
                if text == close_glyph {
                    return;
                }
                let right = ts.pos.x + ts.galley.size().x;
                assert!(
                    right < close_rect.min.x,
                    "header text {text:?} right edge {right:.1} overlaps close_rect.min.x {:.1}",
                    close_rect.min.x
                );
                if text == "OVR" || text == "OVERVIEW" {
                    saw_title = true;
                } else if text == "12" {
                    saw_count = true;
                }
            }
            egui::epaint::Shape::Circle(cs) if header_rect.contains(cs.center) => {
                let right = cs.center.x + cs.radius;
                assert!(
                    right < close_rect.min.x,
                    "header badge dot right edge {right:.1} overlaps close_rect.min.x {:.1}",
                    close_rect.min.x
                );
                saw_dot = true;
            }
            _ => {}
        });
        assert!(saw_title, "narrow overview header must paint title");
        assert!(saw_dot, "narrow overview header must paint attention dot");
        assert!(saw_count, "narrow overview header must paint waiting count");

        // At wide width, full "OVERVIEW" still renders alongside the waiting count.
        let (_, shown_wide, full_wide) =
            run_pass_opts(&ctx, 0.05, Vec::new(), &strips, 308.0, true, &mut state);
        assert!(shown_wide);
        let mut saw_full_overview = false;
        walk_shapes(&full_wide.shapes, &mut |shape| {
            if let egui::epaint::Shape::Text(ts) = shape {
                if ts.galley.text() == "OVERVIEW" {
                    saw_full_overview = true;
                }
            }
        });
        assert!(saw_full_overview, "wide minimap shows full OVERVIEW label");
    }

    #[test]
    fn minimap_draws_column_slivers_entered_highlight_and_attention_column() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = crate::kit::configured_theme();
        let accent = c(theme.accent);
        let warn_stroke = c(theme.tone.warn.with_alpha(220));

        // Build a 3-column desktop (1/3 + 2/3-ish widths, 3rd col waiting & tabbed) that is
        // entered, plus a 1-column idle desktop.
        let mut view = sample_strips();
        view.entered = Some("g1".into());
        let g1 = &mut view.rows[0].desktops[0];
        g1.entered = true;
        g1.attention = true;
        g1.pane_count = 5;
        g1.columns = vec![
            DesktopColumnView {
                rect: Rect {
                    min_x: 2.0,
                    min_y: 102.0,
                    max_x: 22.0,
                    max_y: 158.0,
                },
                panes: vec!["p1".into(), "p2".into()],
                active_pane: 0,
                active: true,
                tabbed: false,
                full_width: false,
                attention: false,
            },
            DesktopColumnView {
                rect: Rect {
                    min_x: 24.0,
                    min_y: 102.0,
                    max_x: 64.0,
                    max_y: 158.0,
                },
                panes: vec!["p3".into()],
                active_pane: 0,
                active: false,
                tabbed: false,
                full_width: false,
                attention: false,
            },
            DesktopColumnView {
                rect: Rect {
                    min_x: 66.0,
                    min_y: 102.0,
                    max_x: 80.0,
                    max_y: 158.0,
                },
                panes: vec!["p4".into(), "p5".into()],
                active_pane: 0,
                active: false,
                tabbed: true,
                full_width: false,
                attention: true,
            },
        ];

        let mut state = MinimapState::default();
        let _ = run_pass(&ctx, 0.0, Vec::new(), &view, 48.0, &mut state);
        let (_, shown, full) = run_pass(&ctx, 0.5, Vec::new(), &view, 48.0, &mut state);
        assert!(shown);

        let g1_rect = state
            .unit_rects
            .iter()
            .find(|(id, _)| id == "g1")
            .expect("g1 desktop rect")
            .1;
        let slivers = &state
            .column_rects
            .iter()
            .find(|(id, _)| id == "g1")
            .expect("g1 slivers")
            .1;
        assert_eq!(
            slivers.len(),
            3,
            "three column slivers inside g1: {slivers:?}"
        );
        for s in slivers {
            assert!(
                s.min.x >= g1_rect.min.x
                    && s.max.x <= g1_rect.max.x
                    && s.min.y >= g1_rect.min.y
                    && s.max.y <= g1_rect.max.y,
                "sliver {s:?} must stay strictly inside desktop rect {g1_rect:?}"
            );
        }
        assert!(
            slivers[0].max.x < slivers[1].min.x && slivers[1].max.x < slivers[2].min.x,
            "adjacent column slivers must have a visible gutter: {slivers:?}"
        );
        assert!(
            slivers[1].width() > slivers[0].width() * 1.4,
            "wider column (40 wu) must draw wider sliver than narrow column (20 wu): {slivers:?}"
        );

        let mut saw_entered_border = false;
        let mut saw_warn_sliver = false;
        let mut saw_warn_dot = false;
        walk_shapes(&full.shapes, &mut |shape| match shape {
            egui::epaint::Shape::Rect(r) => {
                let is_g1 = (r.rect.min - g1_rect.min).length() < 0.5
                    && (r.rect.max - g1_rect.max).length() < 0.5;
                if is_g1 && r.stroke.color == accent {
                    saw_entered_border = true;
                }
                let is_warn_col = (r.rect.min - slivers[2].min).length() < 0.5
                    && (r.rect.max - slivers[2].max).length() < 0.5;
                if is_warn_col && r.stroke.color == warn_stroke {
                    saw_warn_sliver = true;
                }
            }
            egui::epaint::Shape::Circle(cs)
                if cs.fill == c(theme.tone.warn)
                    && (cs.center - g1_rect.right_top()).length() < 8.0 =>
            {
                saw_warn_dot = true;
            }
            _ => {}
        });
        assert!(
            saw_entered_border,
            "entered desktop g1 must be bordered in accent"
        );
        assert!(
            saw_warn_sliver,
            "waiting column sliver 2 must be highlighted in warn"
        );
        assert!(
            saw_warn_dot,
            "waiting desktop g1 must show amber attention dot"
        );
    }
}
