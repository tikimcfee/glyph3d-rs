//! The egui backend of the UI kit (`ui_kit`): draws a [`Shell`] (activity bar, side panel,
//! status bar, toasts, modal) in the [`Theme`]'s tokens and reports the [`Intent`]s a person
//! triggers as verb lines. It holds no view state beyond what egui needs between frames
//! (a field's text while typed, an open status menu): what is shown comes from the view.

use std::collections::BTreeMap;
use std::sync::Arc;

use ui_kit::{
    Action, ActivityBar, ActivityItem, Badge, Block, Detail, Fact, Icon, Intent, ListView, Modal,
    Panel, PanelBody, Rgba, Row, Section, Shell, StatusBar, StatusItem, Theme, Toast, Tone,
};
use wall_core::dock::UiCovers;

use crate::panels::layer;
use crate::panels::text::{clean_line, clean_text, MIN_WRAP_W};

/// The theme the kit draws in: `[wall.theme]` from the settings, else the compiled defaults'
/// (an override that doesn't parse is reported, not drawn).
pub fn configured_theme() -> Theme {
    let parse = |table: &toml::Table| toml::Value::Table(table.clone()).try_into::<Theme>();
    match parse(&glyph_config::settings().wall.theme) {
        Ok(theme) => theme,
        Err(err) => {
            log::error!("[wall.theme] doesn't parse, drawing the default theme: {err}");
            let defaults = glyph_config::Settings::defaults().expect("compiled config defaults");
            parse(&defaults.wall.theme).expect("the compiled [wall.theme] parses")
        }
    }
}

/// What the kit keeps between frames.
#[derive(Debug, Default)]
pub struct KitState {
    /// A text field's text and the view's value it last saw (the view wins when it changes).
    fields: BTreeMap<String, (String, String)>,
    /// The fields drawn on this pass: the others' buffers go when it ends.
    drawn_fields: std::collections::BTreeSet<String>,
    /// The status item whose click menu is open.
    open_menu: Option<String>,
    /// The side panel's edge while it is dragged: the width it had and where the pointer
    /// went down.
    panel_drag: Option<(f32, f32)>,
}

fn c(rgba: Rgba) -> egui::Color32 {
    let [r, g, b, a] = rgba.0;
    egui::Color32::from_rgba_unmultiplied(r, g, b, a)
}

fn sans(size: f32) -> egui::FontId {
    egui::FontId::new(size, crate::ui::kit_family(false))
}

fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(size, crate::ui::kit_family(true))
}

fn mono(size: f32) -> egui::FontId {
    egui::FontId::monospace(size)
}

/// The codicons sit small in the Nerd Font's monospace em: an icon asked for at `size` is
/// drawn this much larger so it reads at that size.
const ICON_SCALE: f32 = 1.45;

fn icon_font(size: f32) -> egui::FontId {
    egui::FontId::new(size * ICON_SCALE, crate::ui::kit_icon_family())
}

/// The codicon (VS Code's icon font, in the bundled Meslo Nerd Font) an icon is drawn as.
const fn glyph(icon: Icon) -> char {
    match icon {
        Icon::Wall => '\u{eacd}',
        Icon::Agents => '\u{eb08}',
        Icon::Terminals => '\u{ea85}',
        Icon::Tasks => '\u{eb67}',
        Icon::Decisions => '\u{eb12}',
        Icon::Sessions => '\u{ea82}',
        Icon::Friction => '\u{eaf2}',
        Icon::Practice => '\u{eaa4}',
        Icon::History => '\u{ea82}',
        Icon::Data => '\u{eace}',
        Icon::Usage => '\u{eb03}',
        Icon::Settings => '\u{eb51}',
        Icon::Help => '\u{eb32}',
        Icon::Search => '\u{ea6d}',
        Icon::Add => '\u{ea60}',
        Icon::Back => '\u{eab5}',
        Icon::Close => '\u{ea76}',
        Icon::More => '\u{ea7c}',
        Icon::Attach => '\u{eb2d}',
        Icon::Reveal => '\u{ea70}',
        Icon::Check => '\u{eab2}',
        Icon::Cross => '\u{ea76}',
        Icon::Bus => '\u{eb34}',
        Icon::Mode => '\u{ea79}',
        Icon::Bell => '\u{eaa2}',
    }
}

const CHEVRON_DOWN: char = '\u{eab4}';
const CHEVRON_RIGHT: char = '\u{eab6}';
const CHEVRON_LEFT: char = '\u{eab5}';

fn emit(out: &mut Vec<String>, intent: &Intent) {
    if !intent.0.is_empty() {
        // A verbatim tail (an answer after `--`) goes as typed, unquoted.
        out.push(wall_core::router::format_palette_verb_line(&intent.0));
    }
}

/// `text` laid out to wrap at `width` (at words; a token wider than the line breaks inside
/// it), cleaned of what a display must not draw (`clean_text`): the kit's one way to lay out
/// a view's text, which comes from other agents and hosts.
fn wrap_galley(
    p: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    width: f32,
) -> Arc<egui::Galley> {
    p.layout_job(egui::text::LayoutJob::simple(
        clean_text(text),
        font,
        color,
        width.max(MIN_WRAP_W),
    ))
}

/// `text` on one line cut with `…` to `width`, and whether it was cut.
fn line_galley(
    p: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    width: f32,
) -> (Arc<egui::Galley>, bool) {
    crate::panels::text::elide_galley(p, &clean_line(text), font, color, width.max(MIN_WRAP_W))
}

/// The height of one line in `font`.
fn line_height(p: &egui::Painter, font: egui::FontId) -> f32 {
    p.layout_no_wrap("Ag".to_owned(), font, egui::Color32::WHITE)
        .size()
        .y
}

/// `text` wrapped to the width left in `ui`, its box as tall as its lines.
fn wrapped(
    ui: &mut egui::Ui,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
) -> egui::Response {
    let galley = wrap_galley(ui.painter(), text, font, color, ui.available_width());
    let (rect, resp) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
    ui.painter().galley(rect.min, galley, color);
    resp
}

/// Draw `shell` over the canvas; the verb lines it asks for go to `out`. Returns how
/// far from each edge the shell covers the canvas (the rail and open side panel on the
/// left, the status bar on the bottom), in points, so fullscreen, framing, reveal, and
/// the minimap's viewport keep clear of them.
pub fn show(
    ctx: &egui::Context,
    theme: &Theme,
    shell: &Shell,
    state: &mut KitState,
    out: &mut Vec<String>,
) -> UiCovers {
    let screen = ctx.content_rect();
    let status_h = theme.size.status_bar;
    let bar_w = rail_width(theme, &shell.activity);
    let body = egui::Rect::from_min_max(
        screen.min,
        egui::pos2(screen.max.x, screen.max.y - status_h),
    );
    activity_bar(ctx, theme, &shell.activity, body, out);
    // A drag of the panel's edge lives only while egui has the grip dragged (or lets it go
    // this pass): one cut short (the panel closed under it) leaves nothing behind.
    let grip = egui::Id::new(GRIP_ID);
    if ctx.dragged_id() != Some(grip) && ctx.drag_stopped_id() != Some(grip) {
        state.panel_drag = None;
    }
    let mut covered_left = bar_w;
    if let Some(panel) = &shell.panel {
        covered_left =
            side_panel(ctx, theme, panel, body.min.x + bar_w, body, state, out) - screen.min.x;
    }
    status_bar(ctx, theme, &shell.status, screen, state, out);
    toasts(ctx, theme, &shell.toasts, body, out);
    if let Some(modal) = &shell.modal {
        modal_dialog(ctx, theme, modal, screen, state, out);
    }
    // A field's buffer lives while its field is drawn (a page closed lets its text go).
    let drawn = std::mem::take(&mut state.drawn_fields);
    state.fields.retain(|id, _| drawn.contains(id));
    UiCovers {
        left: f64::from(covered_left),
        right: 0.0,
        top: 0.0,
        bottom: f64::from(status_h),
    }
}

/// An area that is exactly `rect`: it takes the pointer there and nowhere else. Left to egui,
/// an area starts at its default size (600 x 400) and is pushed back on screen, so one along
/// the bottom edge grew to the window's bottom 400 px and took the clicks over the canvas
/// there (2026-12-10).
fn fixed_area(id: egui::Id, order: egui::Order, rect: egui::Rect) -> egui::Area {
    egui::Area::new(id)
        .order(order)
        .fixed_pos(rect.min)
        .default_size(rect.size())
        .constrain(false)
}

/// What a dragged panel leaves of the canvas, at the least.
const CANVAS_KEPT: f32 = 160.0;
/// The egui id of the panel's resize grip.
const GRIP_ID: &str = "kit_panel_resize";
/// The width of the strip along the panel's edge that takes a resize drag.
const GRIP_W: f32 = 8.0;

/// The activity bar's width: icons only, or icons and names.
fn rail_width(theme: &Theme, bar: &ActivityBar) -> f32 {
    if bar.wide {
        theme.size.activity_bar_wide
    } else {
        theme.size.activity_bar
    }
}

fn activity_bar(
    ctx: &egui::Context,
    theme: &Theme,
    bar: &ActivityBar,
    body: egui::Rect,
    out: &mut Vec<String>,
) {
    let w = rail_width(theme, bar);
    let rect = egui::Rect::from_min_size(body.min, egui::vec2(w, body.height()));
    fixed_area(egui::Id::new("kit_activity_bar"), layer::CHROME, rect).show(ctx, |ui| {
        ui.painter().rect_filled(rect, 0.0, c(theme.surface.bar));
        ui.painter().line_segment(
            [rect.right_top(), rect.right_bottom()],
            egui::Stroke::new(1.0, c(theme.border.subtle)),
        );
        let item_h = theme.size.activity_bar;
        let mut y = rect.min.y + theme.space.xs;
        for item in &bar.top {
            let r = egui::Rect::from_min_size(egui::pos2(rect.min.x, y), egui::vec2(w, item_h));
            activity_item(ui, theme, item, r, bar.wide, out);
            y += item_h;
        }
        let toggle_h = if bar.toggle.is_some() {
            item_h * 0.75
        } else {
            0.0
        };
        let mut y = rect.max.y - theme.space.xs - toggle_h - item_h * bar.bottom.len() as f32;
        for item in &bar.bottom {
            let r = egui::Rect::from_min_size(egui::pos2(rect.min.x, y), egui::vec2(w, item_h));
            activity_item(ui, theme, item, r, bar.wide, out);
            y += item_h;
        }
        if let Some(toggle) = &bar.toggle {
            let r = egui::Rect::from_min_size(egui::pos2(rect.min.x, y), egui::vec2(w, toggle_h));
            let tip = if bar.wide { "Icons only" } else { "Show names" };
            let resp = ui
                .interact(
                    r,
                    egui::Id::new("kit_activity_toggle"),
                    egui::Sense::click(),
                )
                .on_hover_text(tip);
            if resp.hovered() {
                ui.painter()
                    .rect_filled(r.shrink(4.0), theme.radius.sm, c(theme.surface.raised));
            }
            let chev = if bar.wide {
                CHEVRON_LEFT
            } else {
                CHEVRON_RIGHT
            };
            let ink = if resp.hovered() {
                theme.text.primary
            } else {
                theme.text.muted
            };
            let at = if bar.wide {
                egui::pos2(r.max.x - item_h / 2.0, r.center().y)
            } else {
                r.center()
            };
            ui.painter().text(
                at,
                egui::Align2::CENTER_CENTER,
                chev,
                icon_font(12.0),
                c(ink),
            );
            if resp.clicked() {
                emit(out, toggle);
            }
        }
        ui.allocate_rect(rect, egui::Sense::hover());
    });
}

/// One view on the rail: its icon in a square at the left; when the rail is wide, its name
/// beside it and its badge at the right end (narrow, the badge sits on the icon's corner).
fn activity_item(
    ui: &mut egui::Ui,
    theme: &Theme,
    item: &ActivityItem,
    rect: egui::Rect,
    wide: bool,
    out: &mut Vec<String>,
) {
    let mut resp = ui.interact(
        rect,
        egui::Id::new(("kit_activity", &item.id)),
        egui::Sense::click(),
    );
    if !wide {
        resp = resp.on_hover_text(&item.label);
    }
    let p = ui.painter();
    let hovered = resp.hovered();
    let ink = if item.active || hovered {
        theme.text.primary
    } else {
        theme.text.muted
    };
    if wide && (item.active || hovered) {
        let fill = if item.active {
            theme.surface.selected
        } else {
            theme.surface.raised
        };
        p.rect_filled(rect.shrink2(egui::vec2(4.0, 3.0)), theme.radius.md, c(fill));
    }
    if item.active {
        p.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(2.0, rect.height())),
            0.0,
            c(theme.accent),
        );
    }
    let square = theme.size.activity_bar;
    let icon_at = egui::pos2(rect.min.x + square / 2.0, rect.center().y);
    p.text(
        icon_at,
        egui::Align2::CENTER_CENTER,
        glyph(item.icon),
        icon_font(20.0),
        c(ink),
    );
    if wide {
        p.text(
            egui::pos2(rect.min.x + square - 2.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &item.label,
            sans(theme.font.body),
            c(ink),
        );
    }
    if let Some(badge) = &item.badge {
        let fill = if badge.tone == Tone::Neutral {
            theme.border.strong
        } else {
            theme.tone(badge.tone)
        };
        let galley = p.layout_no_wrap(badge.text.clone(), medium(9.5), c(theme.text.on_accent));
        let w = (galley.size().x + 8.0).max(15.0);
        let center = if wide {
            egui::pos2(rect.max.x - theme.space.md - w / 2.0, rect.center().y)
        } else {
            icon_at + egui::vec2(8.0, 8.0)
        };
        let pill = egui::Rect::from_center_size(center, egui::vec2(w, 15.0));
        p.rect_filled(pill, 7.5, c(fill));
        p.galley(
            pill.center() - galley.size() / 2.0,
            galley,
            c(theme.text.on_accent),
        );
    }
    if resp.clicked() {
        emit(out, &item.intent);
    }
}

fn status_bar(
    ctx: &egui::Context,
    theme: &Theme,
    bar: &StatusBar,
    screen: egui::Rect,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let h = theme.size.status_bar;
    let rect = egui::Rect::from_min_max(egui::pos2(screen.min.x, screen.max.y - h), screen.max);
    let mut menu_anchor: Option<(&StatusItem, egui::Rect)> = None;
    fixed_area(egui::Id::new("kit_status_bar"), layer::CHROME, rect).show(ctx, |ui| {
        ui.painter().rect_filled(rect, 0.0, c(theme.surface.bar));
        ui.painter().line_segment(
            [rect.left_top(), rect.right_top()],
            egui::Stroke::new(1.0, c(theme.border.subtle)),
        );
        let mut x = rect.min.x + theme.space.sm;
        for item in &bar.left {
            let r = status_item(ui, theme, item, x, rect, false, state, out);
            if state.open_menu.as_deref() == Some(item.id.as_str()) {
                menu_anchor = Some((item, r));
            }
            x = r.max.x;
        }
        let mut x = rect.max.x - theme.space.sm;
        for item in bar.right.iter().rev() {
            let r = status_item(ui, theme, item, x, rect, true, state, out);
            if state.open_menu.as_deref() == Some(item.id.as_str()) {
                menu_anchor = Some((item, r));
            }
            x = r.min.x;
        }
        ui.allocate_rect(rect, egui::Sense::hover());
    });
    match menu_anchor {
        Some((item, anchor)) => status_menu(ctx, theme, item, anchor, state, out),
        // Its item went (a mode switch, say): the menu is forgotten, not reopened later.
        None => state.open_menu = None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "a status item is placed from either edge of the bar and may open its menu"
)]
fn status_item(
    ui: &mut egui::Ui,
    theme: &Theme,
    item: &StatusItem,
    x: f32,
    bar: egui::Rect,
    from_right: bool,
    state: &mut KitState,
    out: &mut Vec<String>,
) -> egui::Rect {
    let p = ui.painter().clone();
    let pad = theme.space.sm;
    let text = p.layout_no_wrap(
        item.text.clone(),
        sans(theme.font.small),
        c(theme.text.secondary),
    );
    let lead = if item.icon.is_some() || item.dot.is_some() {
        16.0
    } else {
        0.0
    };
    let w = pad + lead + text.size().x + pad;
    let min_x = if from_right { x - w } else { x };
    let rect = egui::Rect::from_min_size(egui::pos2(min_x, bar.min.y), egui::vec2(w, bar.height()));
    let clickable = item.intent.is_some() || !item.menu.is_empty();
    let sense = if clickable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let mut resp = ui.interact(rect, egui::Id::new(("kit_status", &item.id)), sense);
    if let Some(tip) = &item.tooltip {
        resp = resp.on_hover_text(tip);
    }
    if clickable && resp.hovered() {
        p.rect_filled(rect, 0.0, c(theme.surface.raised));
    }
    let mid = rect.center().y;
    let mut cx = rect.min.x + pad;
    if let Some(icon) = item.icon {
        let ink = item.dot.map_or(theme.text.secondary, |t| theme.tone(t));
        p.text(
            egui::pos2(cx + 6.0, mid),
            egui::Align2::CENTER_CENTER,
            glyph(icon),
            icon_font(13.0),
            c(ink),
        );
        cx += lead;
    } else if let Some(dot) = item.dot {
        p.circle_filled(egui::pos2(cx + 4.0, mid), 3.5, c(theme.tone(dot)));
        cx += lead;
    }
    let ty = mid - text.size().y / 2.0;
    p.galley(egui::pos2(cx, ty), text, c(theme.text.secondary));
    if resp.clicked() {
        if item.menu.is_empty() {
            if let Some(intent) = &item.intent {
                emit(out, intent);
            }
        } else if state.open_menu.as_deref() == Some(item.id.as_str()) {
            state.open_menu = None;
        } else {
            state.open_menu = Some(item.id.clone());
        }
    }
    rect
}

fn status_menu(
    ctx: &egui::Context,
    theme: &Theme,
    item: &StatusItem,
    anchor: egui::Rect,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let width = 240.0;
    let row_h = 40.0;
    let h = row_h * item.menu.len() as f32 + theme.space.xs * 2.0;
    let pos = egui::pos2(anchor.min.x, anchor.min.y - h - theme.space.xs);
    let menu_rect = egui::Rect::from_min_size(pos, egui::vec2(width, h));
    // Under the open menu, the whole window: a press anywhere else closes the menu and goes no
    // further (the canvas's presses never reach egui, so without it they wouldn't close it).
    let screen = ctx.content_rect();
    fixed_area(
        egui::Id::new("kit_status_menu_outside"),
        layer::POPUP,
        screen,
    )
    .show(ctx, |ui| ui.allocate_rect(screen, egui::Sense::click()));
    let area = fixed_area(
        egui::Id::new(("kit_status_menu", &item.id)),
        layer::POPUP,
        menu_rect,
    )
    .show(ctx, |ui| {
        let rect = egui::Rect::from_min_size(pos, egui::vec2(width, h));
        ui.painter().rect(
            rect,
            theme.radius.md,
            c(theme.surface.raised),
            egui::Stroke::new(1.0, c(theme.border.strong)),
            egui::StrokeKind::Inside,
        );
        let mut y = rect.min.y + theme.space.xs;
        for (i, entry) in item.menu.iter().enumerate() {
            let r = egui::Rect::from_min_size(
                egui::pos2(rect.min.x + theme.space.xs, y),
                egui::vec2(width - theme.space.xs * 2.0, row_h),
            );
            let resp = ui.interact(
                r,
                egui::Id::new(("kit_status_menu_row", &item.id, i)),
                egui::Sense::click(),
            );
            if resp.hovered() {
                ui.painter()
                    .rect_filled(r, theme.radius.sm, c(theme.surface.selected));
            }
            let ink = if entry.tone == Tone::Neutral {
                theme.text.primary
            } else {
                theme.tone(entry.tone)
            };
            ui.painter().text(
                egui::pos2(r.min.x + theme.space.sm, r.min.y + 12.0),
                egui::Align2::LEFT_CENTER,
                &entry.label,
                sans(theme.font.body),
                c(ink),
            );
            if let Some(detail) = &entry.detail {
                ui.painter().text(
                    egui::pos2(r.min.x + theme.space.sm, r.min.y + 28.0),
                    egui::Align2::LEFT_CENTER,
                    detail,
                    sans(theme.font.small),
                    c(theme.text.muted),
                );
            }
            if resp.clicked() {
                emit(out, &entry.intent);
                state.open_menu = None;
            }
            y += row_h;
        }
        ui.allocate_rect(rect, egui::Sense::hover());
    });
    ctx.move_to_top(area.response.layer_id);
    // A press on its own status item closes it too (the item is under the catcher).
    let _ = anchor;
    let pressed_outside = ctx.input(|i| {
        i.pointer.any_pressed()
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !area.response.rect.contains(p))
    });
    if pressed_outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.open_menu = None;
    }
}

fn side_panel(
    ctx: &egui::Context,
    theme: &Theme,
    panel: &Panel,
    x: f32,
    body: egui::Rect,
    state: &mut KitState,
    out: &mut Vec<String>,
) -> f32 {
    // A person's width, else the theme's; never so wide the canvas goes.
    let min_w = ui_kit::PANEL_MIN_WIDTH as f32;
    let max_w = (ui_kit::PANEL_MAX_WIDTH as f32)
        .min(body.max.x - x - CANVAS_KEPT)
        .max(min_w);
    let set_w = panel.width.map_or(
        if panel.wide {
            theme.size.detail
        } else {
            theme.size.panel
        },
        |w| w as f32,
    );
    let pointer_x = ctx.input(|i| i.pointer.interact_pos()).map(|p| p.x);
    let dragged_w = state
        .panel_drag
        .zip(pointer_x)
        .map(|((start_w, from_x), now_x)| start_w + now_x - from_x);
    let w = dragged_w.unwrap_or(set_w).clamp(min_w, max_w);
    let rect = egui::Rect::from_min_size(egui::pos2(x, body.min.y), egui::vec2(w, body.height()));
    fixed_area(egui::Id::new("kit_side_panel"), layer::CHROME, rect).show(ctx, |ui| {
        ui.painter().rect_filled(rect, 0.0, c(theme.surface.panel));
        ui.painter().line_segment(
            [rect.right_top(), rect.right_bottom()],
            egui::Stroke::new(1.0, c(theme.border.subtle)),
        );
        // A shadow on the canvas side: the panel floats over the canvas.
        for i in 0..6 {
            let alpha = 40 - i * 6;
            let fi = i as f32;
            ui.painter().line_segment(
                [
                    egui::pos2(rect.max.x + fi + 1.0, rect.min.y),
                    egui::pos2(rect.max.x + fi + 1.0, rect.max.y),
                ],
                egui::Stroke::new(1.0, egui::Color32::from_black_alpha(alpha as u8)),
            );
        }
        let header_h = 36.0;
        let header = egui::Rect::from_min_size(rect.min, egui::vec2(w, header_h));
        let actions_w = 26.0 * panel.actions.len() as f32;
        // The panel's name is its header's one line: cut, it shows whole on hover.
        let (title, cut) = line_galley(
            ui.painter(),
            &panel.title.to_uppercase(),
            medium(theme.font.small),
            c(theme.text.secondary),
            w - theme.space.lg - theme.space.sm - actions_w,
        );
        let title_pos = egui::pos2(
            header.min.x + theme.space.lg,
            header.center().y - title.size().y / 2.0,
        );
        let title_rect = egui::Rect::from_min_size(title_pos, title.size());
        ui.painter()
            .galley(title_pos, title, c(theme.text.secondary));
        if cut {
            ui.interact(
                title_rect,
                egui::Id::new("kit_panel_title"),
                egui::Sense::hover(),
            )
            .on_hover_text(clean_line(&panel.title));
        }
        let mut ax = header.max.x - theme.space.sm;
        for action in panel.actions.iter().rev() {
            let r = egui::Rect::from_center_size(
                egui::pos2(ax - 12.0, header.center().y),
                egui::vec2(24.0, 24.0),
            );
            icon_button(ui, theme, action, r, out);
            ax -= 26.0;
        }
        let content = egui::Rect::from_min_max(egui::pos2(rect.min.x, header.max.y), rect.max);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(content));
        child.set_clip_rect(content);
        egui::ScrollArea::vertical()
            .id_salt(("kit_panel_scroll", &panel.id, panel.wide))
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                ui.set_width(w);
                match &panel.body {
                    PanelBody::List(list) => list_view(ui, theme, list, state, out),
                    PanelBody::Detail(detail) => detail_view(ui, theme, detail, state, out),
                }
            });
        ui.allocate_rect(rect, egui::Sense::hover());
        if let Some(resize) = &panel.resize {
            resize_grip(
                ui,
                theme,
                rect,
                set_w.clamp(min_w, max_w),
                resize,
                state,
                out,
            );
        } else {
            state.panel_drag = None;
        }
    });
    rect.max.x
}

/// The panel's right edge takes a drag: the panel follows the pointer, and on release the
/// width goes to the view's `resize` intent (a double click: `default`). Registered after the
/// panel's contents, so it takes the pointer over a scroll bar under it.
fn resize_grip(
    ui: &mut egui::Ui,
    theme: &Theme,
    rect: egui::Rect,
    set_w: f32,
    resize: &Intent,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    // Inside the panel's own area, where egui gives it the pointer (as `panels::resize`).
    let hit = egui::Rect::from_min_max(egui::pos2(rect.max.x - GRIP_W, rect.min.y), rect.max);
    let resp = ui.interact(hit, egui::Id::new(GRIP_ID), egui::Sense::click_and_drag());
    if resp.drag_started_by(egui::PointerButton::Primary) {
        let from = ui
            .input(|i| {
                i.pointer
                    .press_origin()
                    .or_else(|| i.pointer.interact_pos())
            })
            .map_or(rect.max.x, |p| p.x);
        state.panel_drag = Some((set_w, from));
    }
    if resp.drag_stopped() && state.panel_drag.take().is_some() {
        let px = rect.width().round() as u32;
        if px != set_w.round() as u32 {
            emit(out, &resize.with(px.to_string()));
        }
    }
    if crate::panels::resize::grip_double_clicked(&resp) {
        state.panel_drag = None;
        emit(out, &resize.with("default"));
    }
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        ui.painter().line_segment(
            [rect.right_top(), rect.right_bottom()],
            egui::Stroke::new(2.0, c(theme.accent)),
        );
    }
}

fn icon_button(
    ui: &mut egui::Ui,
    theme: &Theme,
    action: &Action,
    rect: egui::Rect,
    out: &mut Vec<String>,
) {
    let resp = ui
        .interact(
            rect,
            egui::Id::new((
                "kit_icon_btn",
                &action.id,
                rect.min.x as i32,
                rect.min.y as i32,
            )),
            egui::Sense::click(),
        )
        .on_hover_text(&action.label);
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, theme.radius.sm, c(theme.surface.selected));
    }
    let ink = match action.tone {
        Tone::Neutral => {
            if resp.hovered() {
                theme.text.primary
            } else {
                theme.text.secondary
            }
        }
        t => theme.tone(t),
    };
    if let Some(icon) = action.icon {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            glyph(icon),
            icon_font(15.0),
            c(ink),
        );
    } else {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            &action.label,
            sans(theme.font.small),
            c(ink),
        );
    }
    if resp.clicked() {
        emit(out, &action.intent);
    }
}

/// A text button; `primary` fills it with the accent (or the action's tone).
fn button(
    ui: &mut egui::Ui,
    theme: &Theme,
    action: &Action,
    out: &mut Vec<String>,
) -> egui::Response {
    let font = if action.primary {
        medium(theme.font.body)
    } else {
        sans(theme.font.body)
    };
    let fill_tone = if action.tone == Tone::Neutral {
        theme.accent
    } else {
        theme.tone(action.tone)
    };
    let ink = if action.primary {
        theme.text.on_accent
    } else if action.tone == Tone::Neutral {
        theme.text.primary
    } else {
        theme.tone(action.tone)
    };
    let label = match action.icon {
        Some(icon) if !action.primary => format!("{}  {}", glyph(icon), action.label),
        _ => action.label.clone(),
    };
    let galley = ui.painter().layout_no_wrap(label, font, c(ink));
    let size = egui::vec2(galley.size().x + theme.space.md * 2.0, 28.0);
    // Keyed by its action, not its place: a page that changes between press and release
    // never turns the press into another button's click.
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let resp = ui.interact(
        rect,
        ui.id().with(("kit_button", &action.id)),
        egui::Sense::click(),
    );
    let (fill, stroke) = if action.primary {
        let f = if resp.hovered() {
            fill_tone.with_alpha(0xe6)
        } else {
            fill_tone
        };
        (c(f), egui::Stroke::NONE)
    } else {
        let f = if resp.hovered() {
            theme.surface.selected
        } else {
            theme.surface.raised
        };
        (c(f), egui::Stroke::new(1.0, c(theme.border.strong)))
    };
    ui.painter().rect(
        rect,
        theme.radius.md,
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, c(ink));
    if resp.clicked() {
        emit(out, &action.intent);
    }
    resp
}

fn search_field(
    ui: &mut egui::Ui,
    theme: &Theme,
    field: &ui_kit::SearchField,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let text = field_text(state, &field.id, &field.value);
    egui::Frame::new()
        .fill(c(theme.surface.raised))
        .stroke(egui::Stroke::new(1.0, c(theme.border.subtle)))
        .corner_radius(theme.radius.md)
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(glyph(Icon::Search).to_string())
                        .font(icon_font(13.0))
                        .color(c(theme.text.muted)),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(text)
                        .id(egui::Id::new(("kit_search", &field.id)))
                        .frame(egui::Frame::NONE)
                        .hint_text(
                            egui::RichText::new(&field.placeholder).color(c(theme.text.muted)),
                        )
                        .font(sans(theme.font.body))
                        .text_color(c(theme.text.primary))
                        .desired_width(ui.available_width()),
                );
                if resp.changed() {
                    emit(out, &field.intent.with(text.clone()));
                }
            });
        });
}

fn list_view(
    ui: &mut egui::Ui,
    theme: &Theme,
    list: &ListView,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let tb = &list.toolbar;
    if tb.search.is_some() || !tb.segments.is_empty() || !tb.actions.is_empty() {
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 12,
                right: 12,
                top: 2,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                if let Some(search) = &tb.search {
                    search_field(ui, theme, search, state, out);
                }
                if !tb.segments.is_empty() || !tb.actions.is_empty() {
                    ui.horizontal(|ui| {
                        segmented(ui, theme, &tb.segments, out);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for action in tb.actions.iter().rev() {
                                let (r, _) = ui.allocate_exact_size(
                                    egui::vec2(24.0, 24.0),
                                    egui::Sense::hover(),
                                );
                                icon_button(ui, theme, action, r, out);
                            }
                        });
                    });
                }
            });
    }
    if list.sections.is_empty() {
        if let Some(empty) = &list.empty {
            empty_note(ui, theme, empty);
        }
    }
    for section in &list.sections {
        section_view(ui, theme, section, out);
    }
}

fn segmented(ui: &mut egui::Ui, theme: &Theme, choices: &[ui_kit::Choice], out: &mut Vec<String>) {
    if choices.is_empty() {
        return;
    }
    let galleys: Vec<_> = choices
        .iter()
        .map(|ch| {
            ui.painter().layout_no_wrap(
                ch.label.clone(),
                sans(theme.font.small),
                c(theme.text.secondary),
            )
        })
        .collect();
    let pad = theme.space.sm;
    let total: f32 = galleys.iter().map(|g| g.size().x + pad * 2.0).sum::<f32>() + 4.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(total, 24.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, theme.radius.md, c(theme.surface.raised));
    let mut x = rect.min.x + 2.0;
    for (ch, g) in choices.iter().zip(galleys) {
        let w = g.size().x + pad * 2.0;
        let r = egui::Rect::from_min_size(
            egui::pos2(x, rect.min.y + 2.0),
            egui::vec2(w, rect.height() - 4.0),
        );
        let resp = ui.interact(
            r,
            egui::Id::new(("kit_segment", &ch.id)),
            egui::Sense::click(),
        );
        if ch.on {
            ui.painter().rect(
                r,
                theme.radius.sm,
                c(theme.surface.selected),
                egui::Stroke::new(1.0, c(theme.border.strong)),
                egui::StrokeKind::Inside,
            );
        }
        let ink = if ch.on || resp.hovered() {
            theme.text.primary
        } else {
            theme.text.muted
        };
        ui.painter().galley(r.center() - g.size() / 2.0, g, c(ink));
        if resp.clicked() && !ch.on {
            emit(out, &ch.intent);
        }
        x += w;
    }
}

fn empty_note(ui: &mut egui::Ui, theme: &Theme, text: &str) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 10))
        .show(ui, |ui| {
            wrapped(ui, text, sans(theme.font.body), c(theme.text.muted));
        });
}

fn section_view(ui: &mut egui::Ui, theme: &Theme, section: &Section, out: &mut Vec<String>) {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::click());
    let p = ui.painter();
    if resp.hovered() && section.toggle.is_some() {
        p.rect_filled(rect, 0.0, c(theme.surface.raised));
    }
    let mut x = rect.min.x + theme.space.sm;
    if section.toggle.is_some() {
        let chev = if section.collapsed {
            CHEVRON_RIGHT
        } else {
            CHEVRON_DOWN
        };
        p.text(
            egui::pos2(x + 6.0, rect.center().y),
            egui::Align2::CENTER_CENTER,
            chev,
            icon_font(12.0),
            c(theme.text.muted),
        );
        x += 16.0;
    }
    let mut right = rect.max.x - theme.space.lg;
    if let Some(count) = section.count {
        let g = p.layout_no_wrap(
            count.to_string(),
            sans(theme.font.small),
            c(theme.text.muted),
        );
        right -= g.size().x;
        p.galley(
            egui::pos2(right, rect.center().y - g.size().y / 2.0),
            g,
            c(theme.text.muted),
        );
        right -= theme.space.sm;
    }
    // A section's header is one line, its fold the whole row: cut, it shows whole on hover.
    let (title, cut) = line_galley(
        p,
        &section.title.to_uppercase(),
        medium(theme.font.small - 0.5),
        c(theme.text.secondary),
        right - x,
    );
    p.galley(
        egui::pos2(x, rect.center().y - title.size().y / 2.0),
        title,
        c(theme.text.secondary),
    );
    let resp = if cut {
        resp.on_hover_text(clean_line(&section.title))
    } else {
        resp
    };
    if resp.clicked() {
        if let Some(toggle) = &section.toggle {
            emit(out, toggle);
        }
    }
    if section.collapsed {
        return;
    }
    if section.rows.is_empty() {
        if let Some(empty) = &section.empty {
            empty_note(ui, theme, empty);
        }
    }
    for row in &section.rows {
        row_view(ui, theme, row, out);
    }
    ui.add_space(theme.space.xs);
}

fn row_view(ui: &mut egui::Ui, theme: &Theme, row: &Row, out: &mut Vec<String>) {
    let w = ui.available_width();
    let p = ui.painter().clone();
    let indent = f32::from(row.depth) * theme.space.md;
    let lead = if row.dot.is_some() {
        16.0
    } else if row.icon.is_some() {
        20.0
    } else {
        0.0
    };
    // The right edge holds the badge and the meta; the text wraps in what is left of the
    // row, so it doesn't move when the row's actions show over them.
    let badge_w = row
        .badge
        .as_ref()
        .map_or(0.0, |b| badge_width(&p, theme, b) + theme.space.sm);
    // The badge and meta take at most two fifths of the row, the meta cut to fit, so the title
    // always has the most of it.
    let room = w - theme.space.lg - indent - lead - theme.space.sm;
    let meta_room = (room * 0.4 - badge_w - theme.space.sm).max(MIN_WRAP_W);
    let meta = row.meta.as_ref().map(|m| {
        line_galley(
            &p,
            m,
            sans(theme.font.small),
            c(theme.text.muted),
            meta_room,
        )
        .0
    });
    let meta_w = meta.as_ref().map_or(0.0, |g| g.size().x + theme.space.sm);
    let text_w = (room - badge_w - meta_w).max(MIN_WRAP_W);
    let title_font = if row.mono_title {
        mono(theme.font.mono)
    } else {
        sans(theme.font.body)
    };
    let sub_font = sans(theme.font.small);
    let (title, title_cut) = if row.one_line {
        line_galley(
            &p,
            &row.title,
            title_font.clone(),
            c(theme.text.primary),
            text_w,
        )
    } else {
        (
            wrap_galley(
                &p,
                &row.title,
                title_font.clone(),
                c(theme.text.primary),
                text_w,
            ),
            false,
        )
    };
    let (sub, sub_cut) = match &row.subtitle {
        None => (None, false),
        Some(s) if row.one_line => {
            let (g, cut) = line_galley(&p, s, sub_font, c(theme.text.muted), text_w);
            (Some(g), cut)
        }
        Some(s) => (
            Some(wrap_galley(&p, s, sub_font, c(theme.text.muted), text_w)),
            false,
        ),
    };
    let line_h = line_height(&p, title_font);
    let sub_gap = 2.0;
    let meter_h = if row.meter.is_some() { 10.0 } else { 0.0 };
    let content_h = title.size().y + sub.as_ref().map_or(0.0, |g| sub_gap + g.size().y) + meter_h;
    let min_h = if row.subtitle.is_some() {
        theme.size.row_two_line
    } else {
        theme.size.row
    };
    let pad = ((theme.size.row - line_h) / 2.0).max(4.0);
    let h = (content_h + pad * 2.0).max(min_h);
    let sense = if row.open.is_some() {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    // Keyed by the row, not its place: a list that reorders between press and release never
    // opens another row.
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    let resp = ui.interact(rect, ui.id().with(("kit_row", &row.id)), sense);
    let hovered = ui.rect_contains_pointer(rect);
    let fill = if row.selected {
        Some(theme.surface.selected)
    } else if hovered {
        Some(theme.surface.raised)
    } else {
        None
    };
    if let Some(fill) = fill {
        p.rect_filled(rect, 0.0, c(fill));
    }
    if row.selected {
        p.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(2.0, h)),
            0.0,
            c(theme.accent),
        );
    }
    let left = rect.min.x + theme.space.lg + indent;
    let top = rect.min.y + (h - content_h) / 2.0;
    // Marks, badge and meta sit on the title's first line.
    let title_y = top + line_h / 2.0;
    if let Some(dot) = row.dot {
        // Idle reads as a ring, so only state that matters is a filled dot.
        let center = egui::pos2(left + 4.0, title_y);
        if dot == Tone::Idle {
            p.circle_stroke(center, 3.5, egui::Stroke::new(1.3, c(theme.tone(dot))));
        } else {
            p.circle_filled(center, 4.0, c(theme.tone(dot)));
        }
    } else if let Some(icon) = row.icon {
        p.text(
            egui::pos2(left + 6.0, title_y),
            egui::Align2::CENTER_CENTER,
            glyph(icon),
            icon_font(14.0),
            c(theme.text.secondary),
        );
    }
    let tx = left + lead;
    let title_rect = egui::Rect::from_min_size(egui::pos2(tx, top), title.size());
    p.galley(title_rect.min, title, c(theme.text.primary));
    let mut y = title_rect.max.y;
    if let Some(sub) = sub {
        p.galley(
            egui::pos2(tx, y + sub_gap),
            sub.clone(),
            c(theme.text.muted),
        );
        y += sub_gap + sub.size().y;
    }
    if let Some(meter) = row.meter {
        let track = egui::Rect::from_min_max(
            egui::pos2(tx, y + 4.0),
            egui::pos2(rect.max.x - theme.space.lg, y + 8.0),
        );
        p.rect_filled(track, 2.0, c(theme.surface.raised));
        let share = (meter.permille.min(1000) as f32) / 1000.0;
        let mut fill = track;
        fill.max.x = track.min.x + track.width() * share;
        p.rect_filled(fill, 2.0, c(theme.tone(meter.tone)));
    }
    let mut right = rect.max.x - theme.space.sm;
    if let Some(badge) = &row.badge {
        right = badge_pill(&p, theme, badge, right, title_y) - theme.space.sm;
    }
    if let Some(meta) = meta {
        let gw = meta.size().x;
        p.galley(
            egui::pos2(right - gw, title_y - meta.size().y / 2.0),
            meta,
            c(theme.text.muted),
        );
    }
    // Actions while hovered or selected, over the badge and meta (on the row's own fill).
    if (hovered || row.selected) && !row.actions.is_empty() {
        let n = row.actions.len() as f32;
        let mut right = rect.max.x - theme.space.sm;
        let cover = egui::Rect::from_min_max(
            egui::pos2(right - 26.0 * n - theme.space.xs, rect.min.y),
            rect.max,
        );
        p.rect_filled(cover, 0.0, c(fill.unwrap_or(theme.surface.panel)));
        for action in row.actions.iter().rev() {
            let r = egui::Rect::from_center_size(
                egui::pos2(right - 12.0, title_y),
                egui::vec2(24.0, 24.0),
            );
            icon_button(ui, theme, action, r, out);
            right -= 26.0;
        }
    }
    let resp = if title_cut || sub_cut {
        let whole = [Some(row.title.as_str()), row.subtitle.as_deref()]
            .into_iter()
            .flatten()
            .map(clean_line)
            .collect::<Vec<_>>()
            .join("\n");
        resp.on_hover_text(whole)
    } else {
        resp
    };
    if resp.clicked() {
        if let Some(open) = &row.open {
            emit(out, open);
        }
    }
}

/// The width [`badge_pill`] draws `badge` at.
fn badge_width(p: &egui::Painter, theme: &Theme, badge: &Badge) -> f32 {
    p.layout_no_wrap(
        clean_line(&badge.text),
        medium(theme.font.small - 1.0),
        egui::Color32::WHITE,
    )
    .size()
    .x + 12.0
}

fn badge_pill(p: &egui::Painter, theme: &Theme, badge: &Badge, right: f32, y: f32) -> f32 {
    let ink = if badge.tone == Tone::Neutral {
        theme.text.secondary
    } else {
        theme.tone(badge.tone)
    };
    let g = p.layout_no_wrap(
        clean_line(&badge.text),
        medium(theme.font.small - 1.0),
        c(ink),
    );
    let w = g.size().x + 12.0;
    let r = egui::Rect::from_min_size(egui::pos2(right - w, y - 9.0), egui::vec2(w, 18.0));
    p.rect_filled(r, 9.0, c(ink.with_alpha(0x26)));
    p.galley(r.center() - g.size() / 2.0, g, c(ink));
    r.min.x
}

fn detail_view(
    ui: &mut egui::Ui,
    theme: &Theme,
    detail: &Detail,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 16,
            right: 16,
            top: 0,
            bottom: 16,
        })
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
            if let Some(back) = &detail.back {
                let label = format!("{}  Back", glyph(Icon::Back));
                let resp = ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .font(sans(theme.font.small))
                            .color(c(theme.text.secondary)),
                    )
                    .sense(egui::Sense::click()),
                );
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    emit(out, back);
                }
            }
            detail_title(ui, theme, detail);
            if let Some(sub) = &detail.subtitle {
                wrapped(ui, sub, sans(theme.font.small), c(theme.text.muted));
            }
            if !detail.actions.is_empty() {
                ui.add_space(theme.space.xs);
                ui.horizontal_wrapped(|ui| {
                    for action in &detail.actions {
                        let _ = button(ui, theme, action, out);
                    }
                });
            }
            for block in &detail.blocks {
                ui.add_space(theme.space.sm);
                block_view(ui, theme, block, state, out);
            }
        });
}

/// A detail page's dot, title (wrapped) and badge (after the title's last line).
fn detail_title(ui: &mut egui::Ui, theme: &Theme, detail: &Detail) {
    let w = ui.available_width();
    let p = ui.painter().clone();
    let font = medium(theme.font.title);
    let dot_w = if detail.dot.is_some() { 18.0 } else { 0.0 };
    let badge_w = detail
        .badge
        .as_ref()
        .map_or(0.0, |b| badge_width(&p, theme, b) + theme.space.md);
    let title = wrap_galley(
        &p,
        &detail.title,
        font.clone(),
        c(theme.text.primary),
        w - dot_w - badge_w,
    );
    let line_h = line_height(&p, font);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(w, title.size().y.max(line_h)),
        egui::Sense::hover(),
    );
    if let Some(dot) = detail.dot {
        p.circle_filled(
            egui::pos2(rect.min.x + 5.0, rect.min.y + line_h / 2.0),
            5.0,
            c(theme.tone(dot)),
        );
    }
    let title_w = title.size().x;
    let last_y = rect.min.y + title.size().y - line_h / 2.0;
    p.galley(
        egui::pos2(rect.min.x + dot_w, rect.min.y),
        title,
        c(theme.text.primary),
    );
    if let Some(badge) = &detail.badge {
        badge_pill(
            &p,
            theme,
            badge,
            rect.min.x + dot_w + title_w + badge_w,
            last_y,
        );
    }
}

fn block_view(
    ui: &mut egui::Ui,
    theme: &Theme,
    block: &Block,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    match block {
        Block::Facts(facts) => facts_grid(ui, theme, facts, out),
        Block::Callout {
            tone,
            title,
            body,
            mono: body_mono,
            actions,
        } => {
            let ink = theme.tone(*tone);
            let frame = egui::Frame::new()
                .fill(c(ink.with_alpha(0x14)))
                .stroke(egui::Stroke::new(1.0, c(ink.with_alpha(0x55))))
                .corner_radius(theme.radius.md)
                .inner_margin(egui::Margin::same(12));
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                wrapped(ui, title, medium(theme.font.body), c(ink));
                if let Some(body) = body {
                    let font = if *body_mono {
                        mono(theme.font.mono)
                    } else {
                        sans(theme.font.body)
                    };
                    wrapped(ui, body, font, c(theme.text.primary));
                }
                if !actions.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        for action in actions {
                            let _ = button(ui, theme, action, out);
                        }
                    });
                }
            });
        }
        Block::Text {
            title,
            body,
            mono: is_mono,
        } => {
            if let Some(title) = title {
                block_title(ui, theme, title);
            }
            let font = if *is_mono {
                mono(theme.font.mono)
            } else {
                sans(theme.font.body)
            };
            wrapped(ui, body, font, c(theme.text.secondary));
        }
        Block::Rows { title, rows, empty } => {
            block_title(ui, theme, title);
            if rows.is_empty() {
                if let Some(empty) = empty {
                    wrapped(ui, empty, sans(theme.font.body), c(theme.text.muted));
                }
            }
            egui::Frame::new()
                .fill(c(theme.surface.raised.with_alpha(0x80)))
                .corner_radius(theme.radius.md)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                    for row in rows {
                        row_view(ui, theme, row, out);
                    }
                });
        }
        Block::Field(field) => field_block(ui, theme, field, state, out),
        Block::Editor(editor) => editor_block(ui, theme, editor, state, out),
    }
}

/// A field's text: the person's while they type, the view's whenever the view's changes.
fn field_text<'a>(state: &'a mut KitState, id: &str, value: &str) -> &'a mut String {
    state.drawn_fields.insert(id.to_owned());
    let (text, seen) = state
        .fields
        .entry(id.to_owned())
        .or_insert_with(|| (value.to_owned(), value.to_owned()));
    if seen != value {
        value.clone_into(text);
        value.clone_into(seen);
    }
    text
}

fn field_block(
    ui: &mut egui::Ui,
    theme: &Theme,
    field: &ui_kit::FieldBlock,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    if let Some(title) = &field.title {
        block_title(ui, theme, title);
    }
    let text = field_text(state, &field.id, &field.value);
    let hint = egui::RichText::new(&field.placeholder).color(c(theme.text.muted));
    let edit = if field.multiline {
        egui::TextEdit::multiline(text).desired_rows(3)
    } else {
        egui::TextEdit::singleline(text)
    };
    let resp = egui::Frame::new()
        .fill(c(theme.surface.raised))
        .stroke(egui::Stroke::new(1.0, c(theme.border.subtle)))
        .corner_radius(theme.radius.md)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.add(
                edit.id(egui::Id::new(("kit_field", &field.id)))
                    .frame(egui::Frame::NONE)
                    .hint_text(hint)
                    .font(sans(theme.font.body))
                    .text_color(c(theme.text.primary))
                    .desired_width(ui.available_width()),
            )
        })
        .inner;
    if resp.changed() {
        emit(out, &field.intent.with(text.clone()));
    }
}

/// A file's text to edit: monospace, as tall as its lines (the page scrolls), wrapping at
/// the page's width; Tab indents.
fn editor_block(
    ui: &mut egui::Ui,
    theme: &Theme,
    editor: &ui_kit::EditorBlock,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    if let Some(title) = &editor.title {
        block_title(ui, theme, title);
    }
    let text = field_text(state, &editor.id, &editor.value);
    let resp = egui::Frame::new()
        .fill(c(theme.surface.raised))
        .stroke(egui::Stroke::new(1.0, c(theme.border.subtle)))
        .corner_radius(theme.radius.md)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(text)
                    .id(egui::Id::new(("kit_editor", &editor.id)))
                    .code_editor()
                    .frame(egui::Frame::NONE)
                    .font(mono(theme.font.mono))
                    .text_color(c(theme.text.primary))
                    .desired_rows(8)
                    .desired_width(ui.available_width()),
            )
        })
        .inner;
    if resp.changed() {
        emit(out, &editor.intent.with(text.clone()));
    }
}

fn block_title(ui: &mut egui::Ui, theme: &Theme, title: &str) {
    wrapped(
        ui,
        &title.to_uppercase(),
        medium(theme.font.small - 0.5),
        c(theme.text.muted),
    );
}

/// Labels in a column as wide as the widest (up to two fifths of the width), each value
/// wrapped in what is left beside it.
fn facts_grid(ui: &mut egui::Ui, theme: &Theme, facts: &[Fact], out: &mut Vec<String>) {
    let w = ui.available_width();
    let p = ui.painter().clone();
    let label_font = sans(theme.font.small);
    let gap = theme.space.lg;
    let label_w = facts
        .iter()
        .map(|f| {
            p.layout_no_wrap(
                clean_line(&f.label),
                label_font.clone(),
                egui::Color32::WHITE,
            )
            .size()
            .x
        })
        .fold(0.0_f32, f32::max)
        .min(w * 0.4);
    let value_w = (w - label_w - gap).max(MIN_WRAP_W);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = theme.space.sm;
        for (i, fact) in facts.iter().enumerate() {
            let font = if fact.mono {
                mono(theme.font.mono)
            } else {
                sans(theme.font.body)
            };
            let ink = if fact.link.is_some() {
                theme.accent
            } else {
                fact.tone.map_or(theme.text.primary, |t| theme.tone(t))
            };
            let label = wrap_galley(
                &p,
                &fact.label,
                label_font.clone(),
                c(theme.text.muted),
                label_w,
            );
            let value_line = line_height(&p, font.clone());
            let label_line = line_height(&p, label_font.clone());
            let value = wrap_galley(&p, &fact.value, font, c(ink), value_w);
            // The label sits on the value's first line.
            let label_dy = ((value_line - label_line) / 2.0).max(0.0);
            let h = value.size().y.max(label.size().y + label_dy);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
            p.galley(
                egui::pos2(rect.min.x, rect.min.y + label_dy),
                label,
                c(theme.text.muted),
            );
            let value_rect = egui::Rect::from_min_size(
                egui::pos2(rect.min.x + label_w + gap, rect.min.y),
                value.size(),
            );
            p.galley(value_rect.min, value, c(ink));
            if let Some(link) = &fact.link {
                let resp = ui.interact(
                    value_rect,
                    ui.id().with(("kit_fact_link", i)),
                    egui::Sense::click(),
                );
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    emit(out, link);
                }
            }
        }
    });
}

fn toasts(
    ctx: &egui::Context,
    theme: &Theme,
    toasts: &[Toast],
    body: egui::Rect,
    out: &mut Vec<String>,
) {
    let width = 340.0;
    let mut bottom = body.max.y - theme.space.md;
    for toast in toasts.iter().rev() {
        let id = egui::Id::new(("kit_toast", &toast.id));
        let pivot = egui::pos2(body.max.x - theme.space.md, bottom);
        let resp = egui::Area::new(id)
            .order(layer::POPUP)
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(pivot)
            .show(ctx, |ui| {
                let ink = theme.tone(toast.tone);
                egui::Frame::new()
                    .fill(c(theme.surface.raised))
                    .stroke(egui::Stroke::new(1.0, c(theme.border.strong)))
                    .corner_radius(theme.radius.lg)
                    .shadow(egui::Shadow {
                        offset: [0, 4],
                        blur: 16,
                        spread: 0,
                        color: egui::Color32::from_black_alpha(110),
                    })
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(width - 24.0);
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                        ui.horizontal(|ui| {
                            let (r, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 16.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, c(ink));
                            wrapped(
                                ui,
                                &toast.title,
                                medium(theme.font.body),
                                c(theme.text.primary),
                            );
                        });
                        if let Some(body) = &toast.body {
                            wrapped(ui, body, sans(theme.font.small), c(theme.text.secondary));
                        }
                        if !toast.actions.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                for action in &toast.actions {
                                    let _ = button(ui, theme, action, out);
                                }
                            });
                        }
                    });
            });
        bottom = resp.response.rect.min.y - theme.space.sm;
    }
}

fn modal_dialog(
    ctx: &egui::Context,
    theme: &Theme,
    modal: &Modal,
    screen: egui::Rect,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let scrim = egui::Area::new(egui::Id::new("kit_modal_scrim"))
        .order(layer::POPUP)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.painter()
                .rect_filled(screen, 0.0, c(theme.surface.scrim));
            ui.allocate_rect(screen, egui::Sense::click())
        });
    let width = 420.0;
    let dialog = egui::Area::new(egui::Id::new(("kit_modal", &modal.id)))
        .order(layer::POPUP)
        .pivot(egui::Align2::CENTER_CENTER)
        .fixed_pos(screen.center())
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(c(theme.surface.panel))
                .stroke(egui::Stroke::new(1.0, c(theme.border.strong)))
                .corner_radius(theme.radius.lg)
                .shadow(egui::Shadow {
                    offset: [0, 8],
                    blur: 32,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(160),
                })
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_width(width - 40.0);
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                    wrapped(
                        ui,
                        &modal.title,
                        medium(theme.font.title),
                        c(theme.text.primary),
                    );
                    for block in &modal.blocks {
                        block_view(ui, theme, block, state, out);
                    }
                    ui.add_space(theme.space.sm);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for action in modal.actions.iter().rev() {
                            // A dialog's button answers it: the dialog closes too.
                            if button(ui, theme, action, out).clicked()
                                && action.intent != modal.dismiss
                            {
                                emit(out, &modal.dismiss);
                            }
                        }
                    });
                });
        });
    // Ordered after the scrim, so the dialog takes its own clicks.
    ctx.move_to_top(dialog.response.layer_id);
    let outside = scrim.inner.clicked()
        && ctx
            .input(|i| i.pointer.interact_pos())
            .is_some_and(|p| !dialog.response.rect.contains(p));
    if outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        emit(out, &modal.dismiss);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(
        ctx: &egui::Context,
        time: f64,
        events: Vec<egui::Event>,
        shell: &Shell,
        state: &mut KitState,
    ) -> Vec<String> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let theme = configured_theme();
        let mut out = Vec::new();
        let _ = crate::ui::headless_pass(ctx, raw, |ui| {
            show(ui.ctx(), &theme, shell, state, &mut out);
        });
        out
    }

    fn click(
        ctx: &egui::Context,
        t: f64,
        at: egui::Pos2,
        shell: &Shell,
        state: &mut KitState,
    ) -> Vec<String> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = pass(ctx, t, vec![egui::Event::PointerMoved(at)], shell, state);
        let _ = pass(ctx, t + 0.02, vec![button(true)], shell, state);
        pass(ctx, t + 0.04, vec![button(false)], shell, state)
    }

    /// What the shell covers on the left is what it drew there: the rail alone, or the
    /// rail and the open panel; the wall frames beside it.
    #[test]
    fn the_shell_says_how_much_of_the_canvas_it_covers_on_the_left() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let mut state = KitState::default();
        let covered = |shell: &Shell, state: &mut KitState| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..Default::default()
            };
            let mut out = Vec::new();
            let mut got = UiCovers::default();
            let _ = crate::ui::headless_pass(&ctx, raw, |ui| {
                got = show(ui.ctx(), &theme, shell, state, &mut out);
            });
            got
        };
        let mut shell = ui_kit::gallery("list");
        shell.activity.wide = false;
        let mut panel = shell.panel.take().expect("the gallery's list has a panel");
        assert_eq!(
            covered(&shell, &mut state),
            UiCovers {
                left: f64::from(theme.size.activity_bar),
                right: 0.0,
                top: 0.0,
                bottom: f64::from(theme.size.status_bar),
            }
        );
        panel.width = Some(500);
        shell.panel = Some(panel);
        assert_eq!(
            covered(&shell, &mut state),
            UiCovers {
                left: f64::from(theme.size.activity_bar + 500.0),
                right: 0.0,
                top: 0.0,
                bottom: f64::from(theme.size.status_bar),
            }
        );
    }

    #[test]
    fn a_row_click_reports_its_intent_and_a_status_item_opens_its_menu() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let mut state = KitState::default();
        let shell = ui_kit::gallery("list");
        let _ = pass(&ctx, 0.0, Vec::new(), &shell, &mut state);

        // The panel starts past the activity bar; under its header, toolbar and first
        // section header sits the first row (the gallery's "needs you" agent).
        let x = theme.size.activity_bar + 150.0;
        let opened_row = (60..260).step_by(6).any(|y| {
            let verbs = click(
                &ctx,
                1.0 + f64::from(y) * 0.01,
                egui::pos2(x, y as f32),
                &shell,
                &mut state,
            );
            verbs == vec!["wall.kit detail".to_owned()]
        });
        assert!(
            opened_row,
            "a row's click reports its own intent, and only it"
        );

        // The status bar's first item ("live") has a menu: a click opens it, and an entry runs.
        let bar_y = 900.0 - theme.size.status_bar / 2.0;
        let opened = click(&ctx, 5.0, egui::pos2(20.0, bar_y), &shell, &mut state);
        assert!(
            opened.is_empty(),
            "a menu item opens its menu, it runs nothing: {opened:?}"
        );
        assert_eq!(state.open_menu.as_deref(), Some("mode"));
        let entry = egui::pos2(60.0, 900.0 - theme.size.status_bar - 70.0);
        let ran = click(&ctx, 6.0, entry, &shell, &mut state);
        assert_eq!(
            ran,
            vec!["wall.kit list".to_owned()],
            "an entry runs its intent"
        );
        assert!(state.open_menu.is_none(), "and the menu closes");
    }

    /// Every text shape a pass draws: where it is and its text.
    fn texts(full: &egui::FullOutput) -> Vec<(egui::Rect, String, usize, bool)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(egui::Rect, String, usize, bool)>) {
            match shape {
                egui::Shape::Text(t) => out.push((
                    t.galley.rect.translate(t.pos.to_vec2()),
                    t.galley.job.text.clone(),
                    t.galley.rows.len(),
                    t.galley.elided,
                )),
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &full.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn panel_shell(width: u32, body: PanelBody) -> Shell {
        Shell {
            panel: Some(Panel {
                id: "test".into(),
                title: "Test".into(),
                actions: Vec::new(),
                body,
                wide: false,
                width: Some(width),
                resize: Some(Intent::verb(["wall.view", "width"])),
            }),
            ..Shell::default()
        }
    }

    /// Text wraps inside the panel and its box grows (a row, a fact, a page's title), unless a
    /// row says one line is its layout: then it is cut with `…`. Nothing runs past the edge.
    #[test]
    fn text_wraps_inside_the_panel_unless_a_row_is_one_line() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let long = "wraps ".repeat(30);
        let row = |id: &str, one_line: bool| Row {
            id: id.into(),
            title: format!("{id} {long}"),
            subtitle: Some(format!("{id}-sub {long}")),
            meta: Some("2d".into()),
            one_line,
            ..Row::default()
        };
        let list = ListView {
            sections: vec![Section {
                id: "s".into(),
                title: "Section".into(),
                rows: vec![row("wrapped", false), row("cut", true)],
                ..Section::default()
            }],
            ..ListView::default()
        };
        let detail = Detail {
            title: format!("title {long}"),
            blocks: vec![
                Block::Facts(vec![Fact::new("Path", format!("fact {long}"))]),
                Block::Callout {
                    tone: Tone::Warn,
                    title: "Callout".into(),
                    body: Some(format!("body{}", "-x".repeat(200))),
                    mono: true,
                    actions: Vec::new(),
                },
            ],
            ..Detail::default()
        };
        let right = theme.size.activity_bar + 300.0;
        let mut state = KitState::default();
        for body in [PanelBody::List(list), PanelBody::Detail(detail)] {
            let shell = panel_shell(300, body);
            let _ = pass(&ctx, 0.0, Vec::new(), &shell, &mut state);
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                time: Some(0.1),
                ..Default::default()
            };
            let mut out = Vec::new();
            let full = crate::ui::headless_pass(&ctx, raw, |ui| {
                show(ui.ctx(), &theme, &shell, &mut state, &mut out);
            });
            let shown = texts(&full);
            let mut seen = 0;
            for (rect, text, rows, elided) in &shown {
                if !text.contains("wraps") && !text.contains("-x-x") {
                    continue;
                }
                seen += 1;
                assert!(
                    rect.max.x <= right + 0.5,
                    "{text:.20}… runs past the panel's edge ({} > {right})",
                    rect.max.x
                );
                if text.starts_with("cut") {
                    assert_eq!(*rows, 1, "a one-line row stays one line");
                    assert!(*elided, "and is cut: {text:.30}");
                } else {
                    assert!(*rows > 1, "{text:.20}… wraps ({rows} rows)");
                }
            }
            assert!(seen >= 3, "the long texts were drawn ({seen})");
        }
    }

    /// The kit's areas take the pointer only where they draw: above the status bar, beside the
    /// rail and the panel, and around an open menu, the canvas has it (an egui area sized by
    /// default and kept on screen took the bottom 400 px of the window, 2026-12-10).
    #[test]
    fn the_kit_takes_the_pointer_only_where_it_draws() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let (w, h) = (1400.0_f32, 900.0_f32);
        let mut shell = ui_kit::gallery("list");
        let mut state = KitState::default();
        for t in 0..4 {
            let _ = pass(&ctx, f64::from(t) * 0.05, Vec::new(), &shell, &mut state);
        }
        // As `pointer_target` reads it: the canvas is no layer or the background's.
        let ui_at = |p: egui::Pos2| {
            ctx.layer_id_at(p)
                .is_some_and(|l| l.order != egui::Order::Background)
        };
        let bar_w = rail_width(&theme, &shell.activity);
        let panel_right = bar_w + theme.size.panel;
        let canvas = |y: f32| egui::pos2((panel_right + w) / 2.0, y);
        for y in [h / 2.0, h - 300.0, h - theme.size.status_bar - 2.0] {
            assert!(
                !ui_at(canvas(y)),
                "the canvas at y={y}: {:?}",
                ctx.layer_id_at(canvas(y))
            );
        }
        assert!(
            ctx.layer_id_at(egui::pos2(w / 2.0, h - 4.0)).is_some(),
            "the status bar"
        );
        assert!(
            ctx.layer_id_at(egui::pos2(bar_w / 2.0, h / 2.0)).is_some(),
            "the rail"
        );

        // An open status menu closes on a press anywhere else, the canvas too, and then the
        // canvas has the pointer again.
        shell.panel = None;
        shell.toasts.clear();
        state.open_menu = shell
            .status
            .left
            .iter()
            .find(|i| !i.menu.is_empty())
            .map(|i| i.id.clone());
        assert!(
            state.open_menu.is_some(),
            "the gallery has a status item with a menu"
        );
        for t in 4..8 {
            let _ = pass(&ctx, f64::from(t) * 0.05, Vec::new(), &shell, &mut state);
        }
        let away = egui::pos2(w / 2.0, h / 2.0);
        assert!(ui_at(away), "an open menu catches a press away from it");
        let ran = click(&ctx, 1.0, away, &shell, &mut state);
        assert!(ran.is_empty(), "the press runs nothing: {ran:?}");
        assert!(state.open_menu.is_none(), "and closes the menu");
        for t in 0..3 {
            let _ = pass(
                &ctx,
                2.0 + f64::from(t) * 0.05,
                Vec::new(),
                &shell,
                &mut state,
            );
        }
        assert!(!ui_at(away), "the canvas has the pointer again");
    }

    /// A drag of the panel's edge cut short by the panel closing leaves nothing behind: when
    /// it opens again it keeps its width, whatever the pointer does.
    #[test]
    fn a_panel_closed_mid_drag_reopens_at_its_width() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let open = panel_shell(300, PanelBody::List(ListView::default()));
        let closed = Shell::default();
        let mut state = KitState::default();
        let edge = egui::pos2(theme.size.activity_bar + 300.0 - 3.0, 400.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for t in [0.0, 0.05, 0.1] {
            let moved = vec![egui::Event::PointerMoved(edge)];
            let _ = pass(&ctx, t, moved, &open, &mut state);
        }
        let _ = pass(&ctx, 0.3, vec![button(edge, true)], &open, &mut state);
        let far = edge + egui::vec2(80.0, 0.0);
        let _ = pass(
            &ctx,
            0.35,
            vec![egui::Event::PointerMoved(far)],
            &open,
            &mut state,
        );
        assert!(state.panel_drag.is_some(), "the drag began");
        // The panel goes while the button is down; the button comes up over the canvas.
        let _ = pass(&ctx, 0.4, Vec::new(), &closed, &mut state);
        let _ = pass(&ctx, 0.45, vec![button(far, false)], &closed, &mut state);
        let verbs = pass(&ctx, 0.5, Vec::new(), &open, &mut state);
        assert!(state.panel_drag.is_none(), "no drag is left behind");
        assert!(verbs.is_empty(), "and no width is sent: {verbs:?}");
    }

    /// A long meta beside a badge is cut, and the title keeps most of the row.
    #[test]
    fn a_long_meta_is_cut_and_leaves_the_title_its_room() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let list = ListView {
            sections: vec![Section {
                id: "s".into(),
                title: "Section".into(),
                rows: vec![Row {
                    id: "r".into(),
                    title: "Practice approval wording".into(),
                    meta: Some("2026-12-10T21:49:00Z on a host with a long name".into()),
                    badge: Some(Badge::new("unpublished", Tone::Warn)),
                    ..Row::default()
                }],
                ..Section::default()
            }],
            ..ListView::default()
        };
        let shell = panel_shell(300, PanelBody::List(list));
        let mut state = KitState::default();
        let raw = |t: f64| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            time: Some(t),
            ..Default::default()
        };
        let mut out = Vec::new();
        let _ = crate::ui::headless_pass(&ctx, raw(0.0), |ui| {
            show(ui.ctx(), &theme, &shell, &mut state, &mut out);
        });
        let full = crate::ui::headless_pass(&ctx, raw(0.1), |ui| {
            show(ui.ctx(), &theme, &shell, &mut state, &mut out);
        });
        let shown = texts(&full);
        let (title_rect, _, title_rows, _) = shown
            .iter()
            .find(|(_, t, _, _)| t.starts_with("Practice"))
            .expect("the title");
        let (_, _, _, meta_cut) = shown
            .iter()
            .find(|(_, t, _, _)| t.starts_with("2026"))
            .expect("the meta");
        assert!(*meta_cut, "the meta is cut to its share");
        assert!(
            *title_rows <= 2,
            "the title wraps at most once ({title_rows} rows)"
        );
        assert!(
            title_rect.width() > 120.0,
            "the title keeps its room ({} px)",
            title_rect.width()
        );
    }

    /// A drag on the panel's edge sends its new width; a double click puts the theme's back.
    #[test]
    fn the_panels_edge_drags_to_a_width_and_a_double_click_resets_it() {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        let theme = configured_theme();
        let shell = panel_shell(300, PanelBody::List(ListView::default()));
        let mut state = KitState::default();
        let edge = egui::pos2(theme.size.activity_bar + 300.0 - 3.0, 400.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // egui hands an area the pointer once it has been laid out (its first passes size it).
        let mut verbs = Vec::new();
        for t in [0.0, 0.05, 0.1] {
            let moved = vec![egui::Event::PointerMoved(edge)];
            verbs.extend(pass(&ctx, t, moved, &shell, &mut state));
        }
        verbs.extend(pass(
            &ctx,
            0.3,
            vec![button(edge, true)],
            &shell,
            &mut state,
        ));
        for (i, dx) in [10.0, 40.0, 80.0, 120.0].into_iter().enumerate() {
            let at = edge + egui::vec2(dx, 0.0);
            verbs.extend(pass(
                &ctx,
                0.35 + i as f64 * 0.05,
                vec![egui::Event::PointerMoved(at)],
                &shell,
                &mut state,
            ));
        }
        let end = edge + egui::vec2(120.0, 0.0);
        verbs.extend(pass(
            &ctx,
            0.5,
            vec![button(end, false)],
            &shell,
            &mut state,
        ));
        assert_eq!(verbs, ["wall.view width 420"]);
        assert!(state.panel_drag.is_none(), "the drag ended");

        let mut verbs = Vec::new();
        for t in [2.0, 2.1] {
            verbs.extend(click(&ctx, t, edge, &shell, &mut state));
        }
        assert_eq!(verbs, ["wall.view width default"]);
    }
}
