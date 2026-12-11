//! The kit's minimap (`out/WALL-STRIPS-2026-12-11.md`): a small translucent panel
//! in the bottom-right corner drawing [`StripsView`] (rows as bands, units as boxes
//! with the focused unit lit and waiting-agent units dotted, and the visible viewport
//! as an outline). Clicking a unit emits `wall.go <unit id>`; dragging the viewport
//! outline emits `wall.pan <x> <y>`; clicking `×` emits `wall.config minimap false`.

use ui_kit::{Rgba, Theme};
use wall_core::geom::{Point, Rect};
use wall_core::strips::StripsView;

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
/// World-space padding fraction added around `StripsView::bounds`.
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

/// Frozen mapping held across a viewport drag so expanding `StripsView::bounds`
/// never shifts the coordinate frame under the user's cursor.
#[derive(Clone, Copy, Debug)]
struct MinimapDrag {
    transform: MapTransform,
    grab_offset: (f64, f64),
}

/// Read-only inputs to [`show`].
pub struct MinimapInput<'a> {
    pub strips: &'a StripsView,
    /// Left edge covered by the kit's activity rail and open side panel (logical px).
    pub covered_left: f32,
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
    /// Drawn unit rects `(unit_id, screen_rect)` from the last pass.
    pub unit_rects: Vec<(String, egui::Rect)>,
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
        self.viewport_rect = None;
    }
}

struct DrawnUnit<'a> {
    id: &'a str,
    label: &'a str,
    row_label: Option<&'a str>,
    group: bool,
    focused: bool,
    attention: bool,
    floating: bool,
    rect: egui::Rect,
}

/// Draw the minimap in the bottom-right corner above the status bar and clear of
/// `input.covered_left`. Returns `true` when the minimap was drawn.
pub fn show(
    ctx: &egui::Context,
    theme: &Theme,
    input: &MinimapInput<'_>,
    state: &mut MinimapState,
    out: &mut Vec<String>,
) -> bool {
    let canvas_id = egui::Id::new(CANVAS_ID);
    if ctx.dragged_id() != Some(canvas_id) && ctx.drag_stopped_id() != Some(canvas_id) {
        state.drag = None;
    }

    let has_units =
        input.strips.rows.iter().any(|r| !r.units.is_empty()) || !input.strips.floating.is_empty();
    let screen = ctx.content_rect();
    let body = egui::Rect::from_min_max(
        screen.min,
        egui::pos2(screen.max.x, screen.max.y - theme.size.status_bar),
    );
    let margin = theme.space.md;
    let avail_w = body.max.x - (screen.min.x + input.covered_left) - margin * 2.0;
    let avail_h = body.height() - margin * 2.0;
    if !has_units || avail_w < MIN_AVAIL_W || avail_h < MIN_AVAIL_H {
        state.clear();
        return false;
    }

    let panel_w = MAX_PANEL_W.min(avail_w);
    let bw = input.strips.bounds.width().max(1.0) as f32;
    let bh = input.strips.bounds.height().max(1.0) as f32;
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

    let base_transform = MapTransform::new(input.strips.bounds, map_rect);
    let transform = state.drag.map_or(base_transform, |d| d.transform);

    let attention_count = input.strips.units().filter(|u| u.attention).count();
    let mut drawn_units: Vec<DrawnUnit<'_>> = Vec::new();
    for row in &input.strips.rows {
        for u in &row.units {
            drawn_units.push(DrawnUnit {
                id: &u.id,
                label: &u.label,
                row_label: Some(&row.label),
                group: u.group,
                focused: u.focused,
                attention: u.attention,
                floating: false,
                rect: clamp_unit_rect(transform.project_rect(u.rect), map_rect),
            });
        }
    }
    for u in &input.strips.floating {
        drawn_units.push(DrawnUnit {
            id: &u.id,
            label: &u.label,
            row_label: None,
            group: u.group,
            focused: u.focused,
            attention: u.attention,
            floating: true,
            rect: clamp_unit_rect(transform.project_rect(u.rect), map_rect),
        });
    }

    let vp_rect = clamp_viewport_rect(transform.project_rect(input.strips.viewport), map_rect);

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
            let title = if input.in_overview { "OVERVIEW" } else { "MAP" };
            let title_ink = if input.in_overview {
                theme.accent
            } else {
                theme.text.muted
            };
            let title_galley = p.layout_no_wrap(title.to_owned(), medium(9.5), c(title_ink));
            let title_pos = egui::pos2(
                header_rect.min.x + MAP_PAD + 1.0,
                header_rect.center().y - title_galley.size().y * 0.5,
            );
            let after_title_x = title_pos.x + title_galley.size().x;
            p.galley(title_pos, title_galley, c(title_ink));
            if attention_count > 0 {
                let dot_x = after_title_x + 8.0;
                p.circle_filled(
                    egui::pos2(dot_x, header_rect.center().y),
                    2.6,
                    c(theme.tone.warn),
                );
                p.text(
                    egui::pos2(dot_x + 5.0, header_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    attention_count.to_string(),
                    medium(9.5),
                    c(theme.tone.warn),
                );
            }
            let close_rect = egui::Rect::from_center_size(
                egui::pos2(header_rect.max.x - 11.0, header_rect.center().y),
                egui::vec2(16.0, 16.0),
            );
            close_rect_out = Some(close_rect);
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
            let hovered_unit_idx = if state.drag.is_none() {
                hover_pos.and_then(|pos| hit_unit(&drawn_units, pos))
            } else {
                None
            };

            // 1. Row bands (one translucent horizontal band per non-empty row).
            for row in &input.strips.rows {
                let row_rects: Vec<Rect> = row.units.iter().map(|u| u.rect).collect();
                if let Some(u_rect) = wall_core::layout::union_rect(&row_rects) {
                    let band = transform
                        .project_rect(u_rect)
                        .expand2(egui::vec2(3.0, 2.5))
                        .intersect(map_rect);
                    if band.is_positive() {
                        p.rect(
                            band,
                            2.5,
                            c(theme.surface.raised.with_alpha(150)),
                            egui::Stroke::new(0.75, c(theme.border.subtle.with_alpha(150))),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }

            // 2. Unit boxes (focused lit, attention dotted, groups with a slim header stripe).
            for (idx, u) in drawn_units.iter().enumerate() {
                let is_hovered = hovered_unit_idx == Some(idx);
                let (fill, stroke) = if u.focused {
                    (
                        c(theme.accent.with_alpha(84)),
                        egui::Stroke::new(1.5, c(theme.accent)),
                    )
                } else if is_hovered {
                    (
                        c(theme.surface.selected.with_alpha(235)),
                        egui::Stroke::new(1.0, c(theme.text.secondary)),
                    )
                } else if u.attention {
                    (
                        c(theme.surface.selected.with_alpha(215)),
                        egui::Stroke::new(1.0, c(theme.tone.warn.with_alpha(200))),
                    )
                } else if u.floating {
                    (
                        c(theme.surface.selected.with_alpha(150)),
                        egui::Stroke::new(1.0, c(theme.text.muted.with_alpha(175))),
                    )
                } else {
                    (
                        c(theme.surface.selected.with_alpha(210)),
                        egui::Stroke::new(1.0, c(theme.border.strong.with_alpha(225))),
                    )
                };
                p.rect(u.rect, 1.5, fill, stroke, egui::StrokeKind::Inside);
                if u.group && u.rect.height() >= 6.0 {
                    let stripe = egui::Rect::from_min_max(
                        egui::pos2(u.rect.min.x + 1.0, u.rect.min.y + 1.0),
                        egui::pos2(u.rect.max.x - 1.0, (u.rect.min.y + 3.0).min(u.rect.max.y)),
                    );
                    let stripe_ink = if u.focused {
                        theme.accent.with_alpha(170)
                    } else {
                        theme.border.strong.with_alpha(230)
                    };
                    p.rect_filled(stripe, 0.5, c(stripe_ink));
                }
                if u.attention {
                    let dot_center = egui::pos2(
                        (u.rect.max.x - 1.0).clamp(map_rect.min.x + 4.0, map_rect.max.x - 4.0),
                        (u.rect.min.y + 1.0).clamp(map_rect.min.y + 4.0, map_rect.max.y - 4.0),
                    );
                    p.circle_filled(dot_center, 4.0, c(theme.surface.panel));
                    p.circle_filled(dot_center, 2.8, c(theme.tone.warn));
                }
            }

            // 3. Viewport outline (drawn on top so it stays readable over dense rows).
            let dragging = state.drag.is_some() || resp.dragged();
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
            } else if let Some(idx) = hovered_unit_idx {
                let u = &drawn_units[idx];
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                let mut tip = u.label.to_owned();
                if let Some(row_label) = u.row_label {
                    tip.push_str(&format!(" · {row_label}"));
                }
                if u.attention {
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
                        let vp = input.strips.viewport;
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
                    let vp = input.strips.viewport;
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
            // Click a unit -> `wall.go <unit id>`; click empty space -> `wall.pan <x> <y>`.
            if resp.clicked_by(egui::PointerButton::Primary) {
                if let Some(pos) = resp.interact_pointer_pos() {
                    if let Some(idx) = hit_unit(&drawn_units, pos) {
                        out.push(format_verb_line(&[
                            "wall.go".into(),
                            drawn_units[idx].id.to_owned(),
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
    state.unit_rects = drawn_units
        .iter()
        .map(|u| (u.id.to_owned(), u.rect))
        .collect();
    state.viewport_rect = Some(vp_rect);
    true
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

fn hit_unit(units: &[DrawnUnit<'_>], pos: egui::Pos2) -> Option<usize> {
    units
        .iter()
        .enumerate()
        .rev()
        .find(|(_, u)| u.rect.expand(2.0).contains(pos))
        .map(|(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wall_core::strips::{RowView, UnitView};

    fn sample_strips() -> StripsView {
        let u1 = UnitView {
            id: "g1".into(),
            group: true,
            label: "team".into(),
            rect: Rect {
                min_x: 0.0,
                min_y: 100.0,
                max_x: 80.0,
                max_y: 160.0,
            },
            focused: true,
            attention: false,
        };
        let u2 = UnitView {
            id: "gx-bot".into(),
            group: false,
            label: "bot".into(),
            rect: Rect {
                min_x: 100.0,
                min_y: 100.0,
                max_x: 180.0,
                max_y: 160.0,
            },
            focused: false,
            attention: true,
        };
        let u3 = UnitView {
            id: "t3".into(),
            group: false,
            label: "shell".into(),
            rect: Rect {
                min_x: 0.0,
                min_y: 0.0,
                max_x: 90.0,
                max_y: 50.0,
            },
            focused: false,
            attention: false,
        };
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
        StripsView {
            rows: vec![
                RowView {
                    id: "host:".into(),
                    label: "here".into(),
                    units: vec![u1, u2],
                },
                RowView {
                    id: "shells".into(),
                    label: "shells".into(),
                    units: vec![u3],
                },
            ],
            floating: Vec::new(),
            viewport,
            bounds,
        }
    }

    fn run_pass(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        strips: &StripsView,
        covered_left: f32,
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
                    strips,
                    covered_left,
                    in_overview: false,
                },
                state,
                &mut out,
            );
        });
        (out, shown, full)
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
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
            &StripsView::default(),
            48.0,
            &mut state,
        );
        assert!(!shown);
        assert!(state.last_rect.is_none());
    }
}
