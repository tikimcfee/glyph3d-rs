//! The egui backend of the UI kit (`ui_kit`): draws a [`Shell`] (activity bar, side panel,
//! status bar, toasts, modal) in the [`Theme`]'s tokens and reports the [`Intent`]s a person
//! triggers as verb lines. It holds no view state beyond what egui needs between frames
//! (a field's text while typed, an open status menu): what is shown comes from the view.

use std::collections::BTreeMap;

use ui_kit::{
    Action, ActivityBar, ActivityItem, Badge, Block, Detail, Fact, Icon, Intent, ListView, Modal,
    Panel, PanelBody, Rgba, Row, Section, Shell, StatusBar, StatusItem, Theme, Toast, Tone,
};

use crate::panels::layer;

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
    /// The status item whose click menu is open.
    open_menu: Option<String>,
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

/// Draw `shell` over the canvas; the verb lines it asks for go to `out`.
pub fn show(
    ctx: &egui::Context,
    theme: &Theme,
    shell: &Shell,
    state: &mut KitState,
    out: &mut Vec<String>,
) {
    let screen = ctx.content_rect();
    let status_h = theme.size.status_bar;
    let bar_w = rail_width(theme, &shell.activity);
    let body = egui::Rect::from_min_max(
        screen.min,
        egui::pos2(screen.max.x, screen.max.y - status_h),
    );
    activity_bar(ctx, theme, &shell.activity, body, out);
    if let Some(panel) = &shell.panel {
        side_panel(ctx, theme, panel, body.min.x + bar_w, body, state, out);
    }
    status_bar(ctx, theme, &shell.status, screen, state, out);
    toasts(ctx, theme, &shell.toasts, body, out);
    if let Some(modal) = &shell.modal {
        modal_dialog(ctx, theme, modal, screen, state, out);
    }
}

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
    egui::Area::new(egui::Id::new("kit_activity_bar"))
        .order(layer::CHROME)
        .fixed_pos(rect.min)
        .show(ctx, |ui| {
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
                let r =
                    egui::Rect::from_min_size(egui::pos2(rect.min.x, y), egui::vec2(w, toggle_h));
                let tip = if bar.wide { "Icons only" } else { "Show names" };
                let resp = ui
                    .interact(
                        r,
                        egui::Id::new("kit_activity_toggle"),
                        egui::Sense::click(),
                    )
                    .on_hover_text(tip);
                if resp.hovered() {
                    ui.painter().rect_filled(
                        r.shrink(4.0),
                        theme.radius.sm,
                        c(theme.surface.raised),
                    );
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
    egui::Area::new(egui::Id::new("kit_status_bar"))
        .order(layer::CHROME)
        .fixed_pos(rect.min)
        .show(ctx, |ui| {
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
    if let Some((item, anchor)) = menu_anchor {
        status_menu(ctx, theme, item, anchor, state, out);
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
    let area = egui::Area::new(egui::Id::new(("kit_status_menu", &item.id)))
        .order(layer::POPUP)
        .fixed_pos(pos)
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
    let pressed_outside = ctx.input(|i| {
        i.pointer.any_pressed()
            && i.pointer
                .interact_pos()
                .is_some_and(|p| !area.response.rect.contains(p) && !anchor.contains(p))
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
) {
    let w = if panel.wide {
        theme.size.detail
    } else {
        theme.size.panel
    };
    let rect = egui::Rect::from_min_size(egui::pos2(x, body.min.y), egui::vec2(w, body.height()));
    egui::Area::new(egui::Id::new("kit_side_panel"))
        .order(layer::CHROME)
        .fixed_pos(rect.min)
        .show(ctx, |ui| {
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
            ui.painter().text(
                egui::pos2(header.min.x + theme.space.lg, header.center().y),
                egui::Align2::LEFT_CENTER,
                panel.title.to_uppercase(),
                medium(theme.font.small),
                c(theme.text.secondary),
            );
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
        });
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
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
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
            ui.label(
                egui::RichText::new(text)
                    .font(sans(theme.font.body))
                    .color(c(theme.text.muted)),
            );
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
    p.text(
        egui::pos2(x, rect.center().y),
        egui::Align2::LEFT_CENTER,
        section.title.to_uppercase(),
        medium(theme.font.small - 0.5),
        c(theme.text.secondary),
    );
    if let Some(count) = section.count {
        p.text(
            egui::pos2(rect.max.x - theme.space.lg, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            count.to_string(),
            sans(theme.font.small),
            c(theme.text.muted),
        );
    }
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
    let h = if row.subtitle.is_some() {
        theme.size.row_two_line
    } else {
        theme.size.row
    };
    let sense = if row.open.is_some() {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), sense);
    let hovered = ui.rect_contains_pointer(rect);
    let p = ui.painter().clone();
    if row.selected {
        p.rect_filled(rect, 0.0, c(theme.surface.selected));
        p.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(2.0, h)),
            0.0,
            c(theme.accent),
        );
    } else if hovered {
        p.rect_filled(rect, 0.0, c(theme.surface.raised));
    }
    let indent = f32::from(row.depth) * theme.space.md;
    let left = rect.min.x + theme.space.lg + indent;
    let title_y = if row.subtitle.is_some() {
        rect.min.y + 13.0
    } else {
        rect.center().y
    };
    let mut tx = left;
    if let Some(dot) = row.dot {
        // Idle reads as a ring, so only state that matters is a filled dot.
        let center = egui::pos2(left + 4.0, title_y);
        if dot == Tone::Idle {
            p.circle_stroke(center, 3.5, egui::Stroke::new(1.3, c(theme.tone(dot))));
        } else {
            p.circle_filled(center, 4.0, c(theme.tone(dot)));
        }
        tx += 16.0;
    } else if let Some(icon) = row.icon {
        p.text(
            egui::pos2(left + 6.0, title_y),
            egui::Align2::CENTER_CENTER,
            glyph(icon),
            icon_font(14.0),
            c(theme.text.secondary),
        );
        tx += 20.0;
    }
    // The right edge: actions while hovered or selected, else the badge and meta.
    let show_actions = (hovered || row.selected) && !row.actions.is_empty();
    let mut right = rect.max.x - theme.space.sm;
    if show_actions {
        for action in row.actions.iter().rev() {
            let r = egui::Rect::from_center_size(
                egui::pos2(right - 12.0, rect.center().y),
                egui::vec2(24.0, 24.0),
            );
            icon_button(ui, theme, action, r, out);
            right -= 26.0;
        }
    } else {
        if let Some(badge) = &row.badge {
            right = badge_pill(&p, theme, badge, right, title_y) - theme.space.sm;
        }
        if let Some(meta) = &row.meta {
            let g = p.layout_no_wrap(meta.clone(), sans(theme.font.small), c(theme.text.muted));
            let gw = g.size().x;
            p.galley(
                egui::pos2(right - gw, title_y - g.size().y / 2.0),
                g,
                c(theme.text.muted),
            );
            right -= gw + theme.space.sm;
        }
    }
    let max_text = (right - tx).max(24.0);
    let title_font = if row.mono_title {
        mono(theme.font.mono)
    } else {
        sans(theme.font.body)
    };
    let (title, _) = crate::panels::text::elide_galley(
        &p,
        &row.title,
        title_font,
        c(theme.text.primary),
        max_text,
    );
    p.galley(
        egui::pos2(tx, title_y - title.size().y / 2.0),
        title,
        c(theme.text.primary),
    );
    if let Some(sub) = &row.subtitle {
        let (g, _) = crate::panels::text::elide_galley(
            &p,
            sub,
            sans(theme.font.small),
            c(theme.text.muted),
            max_text,
        );
        p.galley(
            egui::pos2(tx, rect.min.y + 29.0 - g.size().y / 2.0),
            g,
            c(theme.text.muted),
        );
    }
    if resp.clicked() {
        if let Some(open) = &row.open {
            emit(out, open);
        }
    }
}

/// Draw `badge` ending at `right`, centred on `y`; returns its left edge.
fn badge_pill(p: &egui::Painter, theme: &Theme, badge: &Badge, right: f32, y: f32) -> f32 {
    let ink = if badge.tone == Tone::Neutral {
        theme.text.secondary
    } else {
        theme.tone(badge.tone)
    };
    let g = p.layout_no_wrap(badge.text.clone(), medium(theme.font.small - 1.0), c(ink));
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
            ui.horizontal(|ui| {
                if let Some(dot) = detail.dot {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 20.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(r.center(), 5.0, c(theme.tone(dot)));
                }
                ui.label(
                    egui::RichText::new(&detail.title)
                        .font(medium(theme.font.title))
                        .color(c(theme.text.primary)),
                );
                if let Some(badge) = &detail.badge {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(80.0, 20.0), egui::Sense::hover());
                    let g_w = badge_pill(ui.painter(), theme, badge, r.min.x + 80.0, r.center().y);
                    let _ = g_w;
                }
            });
            if let Some(sub) = &detail.subtitle {
                ui.label(
                    egui::RichText::new(sub)
                        .font(sans(theme.font.small))
                        .color(c(theme.text.muted)),
                );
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
                ui.label(
                    egui::RichText::new(title)
                        .font(medium(theme.font.body))
                        .color(c(ink)),
                );
                if let Some(body) = body {
                    ui.label(
                        egui::RichText::new(body)
                            .font(mono(theme.font.mono))
                            .color(c(theme.text.primary)),
                    );
                }
                if !actions.is_empty() {
                    ui.horizontal(|ui| {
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
            ui.label(
                egui::RichText::new(body)
                    .font(font)
                    .color(c(theme.text.secondary)),
            );
        }
        Block::Rows { title, rows, empty } => {
            block_title(ui, theme, title);
            if rows.is_empty() {
                if let Some(empty) = empty {
                    ui.label(
                        egui::RichText::new(empty)
                            .font(sans(theme.font.body))
                            .color(c(theme.text.muted)),
                    );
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
    }
}

/// A field's text: the person's while they type, the view's whenever the view's changes.
fn field_text<'a>(state: &'a mut KitState, id: &str, value: &str) -> &'a mut String {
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

fn block_title(ui: &mut egui::Ui, theme: &Theme, title: &str) {
    ui.label(
        egui::RichText::new(title.to_uppercase())
            .font(medium(theme.font.small - 0.5))
            .color(c(theme.text.muted)),
    );
}

fn facts_grid(ui: &mut egui::Ui, theme: &Theme, facts: &[Fact], out: &mut Vec<String>) {
    egui::Grid::new(ui.next_auto_id())
        .num_columns(2)
        .spacing(egui::vec2(theme.space.lg, theme.space.sm))
        .show(ui, |ui| {
            for fact in facts {
                ui.label(
                    egui::RichText::new(&fact.label)
                        .font(sans(theme.font.small))
                        .color(c(theme.text.muted)),
                );
                let font = if fact.mono {
                    mono(theme.font.mono)
                } else {
                    sans(theme.font.body)
                };
                let ink = fact.tone.map_or(theme.text.primary, |t| theme.tone(t));
                let text =
                    egui::RichText::new(&fact.value)
                        .font(font)
                        .color(c(if fact.link.is_some() {
                            theme.accent
                        } else {
                            ink
                        }));
                let resp = ui.add(egui::Label::new(text).sense(if fact.link.is_some() {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                }));
                if let Some(link) = &fact.link {
                    if resp.clicked() {
                        emit(out, link);
                    }
                }
                ui.end_row();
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
                            ui.label(
                                egui::RichText::new(&toast.title)
                                    .font(medium(theme.font.body))
                                    .color(c(theme.text.primary)),
                            );
                        });
                        if let Some(body) = &toast.body {
                            ui.label(
                                egui::RichText::new(body)
                                    .font(sans(theme.font.small))
                                    .color(c(theme.text.secondary)),
                            );
                        }
                        if !toast.actions.is_empty() {
                            ui.horizontal(|ui| {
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
                    ui.label(
                        egui::RichText::new(&modal.title)
                            .font(medium(theme.font.title))
                            .color(c(theme.text.primary)),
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
            show(ui.ctx(), &theme, shell, state, &mut out)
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
}
