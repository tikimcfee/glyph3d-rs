//! Native `egui` command/find palette (`wall/Palette.jsx`), backed by
//! [`wall_core::palette`].
//!
//! Contract (`out/wall-port/briefs/P-panels.md`):
//! `pub fn show(ctx: &egui::Context, state: &mut PaletteState, input: &PaletteInput, out: &mut Vec<String>)`
//!
//! - While `state.open` is true, [`PaletteState::wants_keyboard`] is `true` so
//!   the host sends keyboard events to `egui` rather than to the focused
//!   terminal.
//! - Typing filters items via [`wall_core::palette::palette_items`], `↑`/`↓`
//!   move the highlighted row, `Enter` (or clicking a row) appends the chosen
//!   `wall.*` verb line to `out` (or transitions into `Rename`/`Token` mode),
//!   and `Escape` clears a non-empty search query in `Find` mode before closing
//!   the palette on a second `Escape` (or immediately when the query is empty
//!   or in `Rename`/`Token` mode). Clicking the backdrop scrim also closes it.

use wall_core::palette::{
    Palette, PaletteEffect, PaletteItem, PaletteItemKind, PaletteMode, PaletteSnapshot,
};

use wall_core::dock::{DockSide, PanelSize, PALETTE_LIMITS};

use super::resize::{self, ResizeSpec, ResizeState};
use super::text::elide_galley;
use super::{format_verb_line, keycaps_for_fonts, parse_hex_color, safe_viewport_rect};
use wall_core::router::format_palette_verb_line;

const INPUT_ID_SALT: &str = "wall_palette_query_input";
const SCRIM_ID_SALT: &str = "wall_palette_scrim";
const MODAL_ID_SALT: &str = "wall_palette_modal";

/// Plain-data input read by [`show`].
#[derive(Clone, Debug, Default)]
pub struct PaletteInput {
    pub snapshot: PaletteSnapshot,
    /// The size set on the palette (`wall.palette size`): its width, and
    /// the height its box is held to. Unset, it is 560 px wide and as tall
    /// as its list, up to most of the window.
    pub size: PanelSize,
}

impl From<PaletteSnapshot> for PaletteInput {
    fn from(snapshot: PaletteSnapshot) -> Self {
        Self {
            snapshot,
            size: PanelSize::default(),
        }
    }
}

/// Pending inline confirmation for person-initiated destructive verbs run through the palette
/// (`wall.fleet.untrack --force`, `wall.task.update --state cancelled`, `wall.friction.resolve`,
/// `wall.agent.cleanup`). CLI / `wallctl` callers remain direct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteConfirm {
    pub title: String,
    pub body: String,
    pub cmd_line: String,
    pub close: bool,
}

/// Persistent view state for the palette held across frames by the caller.
#[derive(Clone, Debug, Default)]
pub struct PaletteState {
    /// Whether the palette modal is currently visible.
    pub open: bool,
    /// Pure mode, query, and selection model from `wall_core::palette`.
    pub palette: Palette,
    /// Whether the palette claims keyboard input this frame (`true` whenever
    /// `open` is `true` during [`show`]).
    pub wants_keyboard: bool,
    /// Last pointer position observed inside the list, so keyboard `↑`/`↓`
    /// navigation is not overridden by a stationary cursor hovering a row.
    last_pointer_pos: Option<egui::Pos2>,
    /// Last rendered modal bounding box when open.
    pub last_rect: Option<egui::Rect>,
    /// Number of filtered items shown in `Find` mode on the last open pass.
    pub item_count: usize,
    /// The edge grips, and a resize drag in progress.
    pub resize: ResizeState,
    /// Pending confirmation banner for a destructive verb submitted by a person.
    pub pending_confirm: Option<PaletteConfirm>,
    /// Inline error banner shown when submitting malformed palette input (e.g. an unclosed quote).
    pub error: Option<String>,
}

impl PaletteState {
    /// Open the palette in `Find` mode with an empty query and index `0`.
    pub fn open_find(&mut self) {
        self.open_mode(PaletteMode::Find);
    }

    /// Open the palette in `mode` with an empty query and index `0`.
    pub fn open_mode(&mut self, mode: PaletteMode) {
        self.open = true;
        self.palette = Palette::new(mode);
        self.wants_keyboard = true;
        self.last_pointer_pos = None;
        self.pending_confirm = None;
        self.error = None;
    }

    /// Toggle the palette open (`Find` mode) or closed.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open_find();
        }
    }

    /// Close the palette and reset its transient query/mode.
    pub fn close(&mut self) {
        self.open = false;
        self.wants_keyboard = false;
        self.palette = Palette::new(PaletteMode::Find);
        self.last_pointer_pos = None;
        self.last_rect = None;
        self.item_count = 0;
        self.pending_confirm = None;
        self.error = None;
    }

    /// Whether the palette wants keyboard events routed to `egui` rather than
    /// to a terminal.
    pub const fn wants_keyboard(&self) -> bool {
        self.wants_keyboard
    }
}

enum DestructiveRoute {
    /// Route `wall.fleet.prune <days>` through the Data tab's `--dry-run` confirmation flow so
    /// the person sees what would be deleted before confirming.
    PruneDryRun(u32),
    /// Require an explicit confirmation step inside the palette before running.
    Confirm { title: String, body: String },
}

fn canonical_cmd_and_args(cmd: &[String]) -> Option<(String, &[String])> {
    let head = cmd.first()?.as_str();
    if head == "wall" {
        let sub1 = cmd.get(1)?.as_str();
        let sub2 = cmd.get(2)?.as_str();
        Some((format!("wall.{sub1}.{sub2}"), &cmd[3..]))
    } else {
        Some((head.to_string(), &cmd[1..]))
    }
}

fn classify_person_destructive(cmd: &[String]) -> Option<DestructiveRoute> {
    let (canonical, args) = canonical_cmd_and_args(cmd)?;
    match canonical.as_str() {
        "wall.fleet.prune" => {
            if args.iter().any(|a| a == "--dry-run") {
                return None;
            }
            let days = args
                .iter()
                .find_map(|a| a.parse::<u32>().ok())
                .filter(|&d| d > 0)?;
            Some(DestructiveRoute::PruneDryRun(days))
        }
        "wall.fleet.untrack" => {
            if args.iter().any(|a| a == "--force") {
                Some(DestructiveRoute::Confirm {
                    title: "Force untrack running session?".to_string(),
                    body: format!(
                        "Runs `{}` (force-untracks a running session).",
                        format_verb_line(cmd)
                    ),
                })
            } else {
                None
            }
        }
        "wall.task.update" => {
            let cancels = args
                .windows(2)
                .any(|w| w[0] == "--state" && w[1].trim() == "cancelled")
                || args.iter().any(|a| {
                    a.strip_prefix("--state=")
                        .is_some_and(|v| v.trim() == "cancelled")
                });
            if cancels {
                Some(DestructiveRoute::Confirm {
                    title: "Cancel task?".to_string(),
                    body: format!(
                        "Runs `{}` (closes the task as cancelled).",
                        format_verb_line(cmd)
                    ),
                })
            } else {
                None
            }
        }
        "wall.friction.resolve" => Some(DestructiveRoute::Confirm {
            title: "Resolve friction item?".to_string(),
            body: format!(
                "Runs `{}`: the hub task store closes the report with that resolution.",
                format_palette_verb_line(cmd)
            ),
        }),
        "wall.practice.edit" => Some(DestructiveRoute::Confirm {
            title: "Save practice file?".to_string(),
            body: format!(
                "Runs `{}` (one commit on the practice store, with a CHANGELOG line).",
                format_verb_line(&cmd[..cmd.len().min(6)])
            ),
        }),
        "wall.practice.answer" => {
            let what = match args.get(1).map(String::as_str) {
                Some("accept") => "applies its patch in one commit on the practice store",
                Some("decline") => "closes the proposal as declined",
                Some("withdraw") => "closes the proposal as withdrawn",
                _ => return None,
            };
            Some(DestructiveRoute::Confirm {
                title: "Answer practice proposal?".to_string(),
                body: format!("Runs `{}` ({what}).", format_palette_verb_line(cmd)),
            })
        }
        "wall.agent.cleanup" => Some(DestructiveRoute::Confirm {
            title: "Clean up agent?".to_string(),
            body: format!(
                "Runs `{}` (stops the agent if live and deletes its state/record).",
                format_verb_line(cmd)
            ),
        }),
        _ => None,
    }
}

fn dispatch_effect(state: &mut PaletteState, effect: PaletteEffect, out: &mut Vec<String>) {
    match effect {
        PaletteEffect::Run { cmd, close } => {
            state.error = None;
            if cmd.is_empty() {
                if close {
                    state.close();
                }
                return;
            }
            match classify_person_destructive(&cmd) {
                Some(DestructiveRoute::PruneDryRun(days)) => {
                    out.push("wall.fleet.open data".to_string());
                    out.push(format!("wall.fleet.prune {days} --dry-run --preview"));
                    state.close();
                }
                Some(DestructiveRoute::Confirm { title, body }) => {
                    state.pending_confirm = Some(PaletteConfirm {
                        title,
                        body,
                        cmd_line: format_palette_verb_line(&cmd),
                        close,
                    });
                }
                None => {
                    out.push(format_palette_verb_line(&cmd));
                    if close {
                        state.close();
                    }
                }
            }
        }
        PaletteEffect::Error(msg) => {
            state.pending_confirm = None;
            state.error = Some(msg);
        }
        PaletteEffect::EnterRename { .. } | PaletteEffect::EnterToken | PaletteEffect::Noop => {
            state.error = None;
        }
    }
}

fn paint_item_prefix(
    painter: &egui::Painter,
    rect: egui::Rect,
    item: &PaletteItem,
    color: egui::Color32,
) {
    let c = rect.center();
    match &item.kind {
        PaletteItemKind::Group { .. } => {
            // `▤` group icon: crisp stroked box with horizontal rules.
            let box_rect = egui::Rect::from_center_size(c, egui::vec2(9.0, 9.0));
            let stroke = egui::Stroke::new(1.15, color);
            painter.rect_stroke(
                box_rect,
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Inside,
            );
            for dy in [-1.6_f32, 1.6] {
                painter.line_segment(
                    [
                        egui::pos2(box_rect.left() + 1.5, c.y + dy),
                        egui::pos2(box_rect.right() - 1.5, c.y + dy),
                    ],
                    stroke,
                );
            }
        }
        PaletteItemKind::Agent { .. } => {
            // `◆` agent diamond in the agent's status colour.
            let r = 4.2;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(c.x, c.y - r),
                    egui::pos2(c.x + r, c.y),
                    egui::pos2(c.x, c.y + r),
                    egui::pos2(c.x - r, c.y),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        PaletteItemKind::Terminal { .. } | PaletteItemKind::Action { .. } => {}
    }
}

/// Draw the palette over the canvas if `state.open` is true, appending any
/// triggered `wall.*` verb lines into `out`.
pub fn show(
    ctx: &egui::Context,
    state: &mut PaletteState,
    input: &PaletteInput,
    out: &mut Vec<String>,
) {
    if !state.open {
        state.wants_keyboard = false;
        state.last_rect = None;
        state.item_count = 0;
        state.resize.reset();
        return;
    }
    state.wants_keyboard = true;
    state.palette.sync(&input.snapshot);

    // Intercept Escape, Enter, and Up/Down before `TextEdit` sees them so
    // `TextEdit` never drops focus on Enter/Escape while still processing text
    // insertion, Backspace, and cursor edits in this frame's `RawInput`.
    // Track non-repeat Enter separately (`enter_fresh`) so key auto-repeat while
    // holding Enter can never accidentally confirm a destructive command.
    let (esc_pressed, enter_pressed, enter_fresh, down_steps, up_steps) = ctx.input_mut(|i| {
        let esc = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        let fresh_enter = i.events.iter().any(|ev| {
            matches!(
                ev,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if *modifiers == egui::Modifiers::NONE
            )
        });
        let enter = i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
        let mut down = 0usize;
        while i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
            down += 1;
        }
        let mut up = 0usize;
        while i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
            up += 1;
        }
        (esc, enter, fresh_enter, down, up)
    });

    let viewport = safe_viewport_rect(ctx);
    let box_width = resize::float_width(
        &state.resize,
        &input.size,
        PALETTE_LIMITS.float_default_width as f32,
        viewport,
    )
    .max(140.0);
    let box_left = viewport.left() + ((viewport.width() - box_width) * 0.5).max(0.0);
    // The box's 1 px border is outside what it holds: the size is the box
    // with it.
    let box_width = box_width - 2.0 * resize::FLOAT_RIM_PX;
    let box_top = viewport.top() + (viewport.height() * 0.14).clamp(6.0, viewport.height() * 0.5);
    let list_max_h = (viewport.height() * 0.60).max(56.0);
    // The height the box is held to once one is set (or its bottom is being
    // dragged): the list then fills what the input leaves of it.
    let held_height = resize::float_height(&state.resize, &input.size, viewport)
        .map(|h| h.min((viewport.bottom() - box_top - 8.0).max(96.0)));

    // Full-viewport scrim (`Palette.jsx:239`).
    let mut scrim_clicked = false;
    egui::Area::new(egui::Id::new(SCRIM_ID_SALT))
        .order(super::layer::CHROME)
        .fixed_pos(viewport.min)
        .fade_in(false)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(viewport.size(), egui::Sense::click());
            ui.painter().rect_filled(
                rect,
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(4, 6, 10, 120),
            );
            if resp.clicked() {
                scrim_clicked = true;
            }
        });

    let input_id = egui::Id::new(INPUT_ID_SALT);
    if !ctx.memory(|m| m.has_focus(input_id)) {
        ctx.memory_mut(|m| m.request_focus(input_id));
    }

    let pointer_now = ctx.input(|i| i.pointer.hover_pos());
    let pointer_moved = pointer_now.is_some() && pointer_now != state.last_pointer_pos;
    state.last_pointer_pos = pointer_now;

    let mut chosen_row: Option<usize> = None;
    let mut confirm_clicked = false;
    let mut cancel_confirm_clicked = false;
    let mut modal_rect = egui::Rect::NOTHING;

    // The scrim, then the box, over every other chrome panel: they share its
    // tier, where egui stacks by what was raised last.
    for salt in [SCRIM_ID_SALT, MODAL_ID_SALT] {
        ctx.move_to_top(egui::LayerId::new(
            super::layer::CHROME,
            egui::Id::new(salt),
        ));
    }
    let area_resp = egui::Area::new(egui::Id::new(MODAL_ID_SALT))
        .order(super::layer::CHROME)
        .fixed_pos(egui::pos2(box_left, box_top))
        .fade_in(false)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ui.ctx().request_discard("wall_palette initial sizing");
            }
            let frame = egui::Frame::NONE
                .fill(egui::Color32::from_rgb(0x0e, 0x11, 0x18))
                .stroke(egui::Stroke::new(
                    1.0,
                    egui::Color32::from_rgb(0x2a, 0x30, 0x3c),
                ))
                .corner_radius(ui.visuals().window_corner_radius)
                .shadow(egui::Shadow {
                    offset: [0, 12],
                    blur: 32,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(150),
                });

            let framed = frame.show(ui, |ui| {
                ui.set_width(box_width);
                ui.set_max_width(box_width);
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

                // Optional mode caption (`Palette.jsx:203-204`).
                if let Some(caption) = state.palette.caption(&input.snapshot) {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 12,
                            right: 12,
                            top: 8,
                            bottom: 0,
                        })
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(caption)
                                    .size(12.0)
                                    .color(egui::Color32::from_rgb(0x6b, 0x73, 0x83)),
                            );
                        });
                }

                // Query input box (`Palette.jsx:205-214`).
                let placeholder = state.palette.placeholder(&input.snapshot);
                let mut query_buf = state.palette.query.clone();
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(0x0b, 0x0d, 0x13))
                    .inner_margin(egui::Margin {
                        left: 12,
                        right: 12,
                        top: 10,
                        bottom: 10,
                    })
                    .show(ui, |ui| {
                        ui.set_width(box_width - 24.0);
                        let edit = egui::TextEdit::singleline(&mut query_buf)
                            .id(input_id)
                            .frame(egui::Frame::NONE)
                            .desired_width(f32::INFINITY)
                            .font(egui::FontId::monospace(14.0))
                            .text_color(egui::Color32::from_rgb(0xe6, 0xe9, 0xef))
                            .hint_text(
                                egui::RichText::new(placeholder)
                                    .monospace()
                                    .size(14.0)
                                    .color(egui::Color32::from_rgb(0x6b, 0x73, 0x83)),
                            );
                        ui.add(edit);
                    });
                if query_buf != state.palette.query {
                    state.pending_confirm = None;
                    state.error = None;
                    state.palette.set_query(query_buf);
                }
                if state.palette.mode == PaletteMode::Find && (down_steps > 0 || up_steps > 0) {
                    state.error = None;
                }

                // Bottom border under input (`1px solid #2a303c`).
                let (sep_rect, _) =
                    ui.allocate_exact_size(egui::vec2(box_width, 1.0), egui::Sense::hover());
                ui.painter().rect_filled(
                    sep_rect,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_rgb(0x2a, 0x30, 0x3c),
                );

                // Inline error banner when submitting malformed input (e.g. unclosed quote).
                if let Some(err) = state.error.as_deref() {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(0x36, 0x18, 0x1a))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_rgb(0xe5, 0x53, 0x4b),
                        ))
                        .inner_margin(egui::Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            ui.set_width((box_width - 24.0).max(80.0));
                            ui.label(
                                egui::RichText::new(err)
                                    .size(12.0)
                                    .color(egui::Color32::from_rgb(0xe5, 0x53, 0x4b)),
                            );
                        });
                }

                // Inline confirmation banner for destructive verbs submitted by a person.
                if let Some(confirm) = state.pending_confirm.clone() {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(0x36, 0x18, 0x1a))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_rgb(0xe5, 0x53, 0x4b),
                        ))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width((box_width - 24.0).max(80.0));
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            ui.label(
                                egui::RichText::new(&confirm.title)
                                    .size(12.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(0xe5, 0x53, 0x4b)),
                            );
                            ui.label(
                                egui::RichText::new(&confirm.body)
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(0xe6, 0xe9, 0xef)),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Confirm (Enter)")
                                                .size(11.0)
                                                .color(egui::Color32::WHITE),
                                        )
                                        .fill(egui::Color32::from_rgb(0xe5, 0x53, 0x4b)),
                                    )
                                    .clicked()
                                {
                                    confirm_clicked = true;
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Cancel (Esc)")
                                                .size(11.0)
                                                .color(egui::Color32::from_rgb(0xe6, 0xe9, 0xef)),
                                        )
                                        .fill(egui::Color32::from_rgb(0x1b, 0x21, 0x30)),
                                    )
                                    .clicked()
                                {
                                    cancel_confirm_clicked = true;
                                }
                            });
                        });
                }

                // Apply keyboard navigation after `TextEdit` updated `query`,
                // so the rendered row highlight reflects this frame's arrows.
                if state.palette.mode == PaletteMode::Find {
                    let count_now = state.palette.items(&input.snapshot).len();
                    for _ in 0..down_steps {
                        state.palette.move_down(count_now);
                    }
                    for _ in 0..up_steps {
                        state.palette.move_up();
                    }
                }

                if state.palette.mode == PaletteMode::Find {
                    let items = state.palette.items(&input.snapshot);
                    state.item_count = items.len();
                    state.palette.selected =
                        state.palette.selected.min(items.len().saturating_sub(1));

                    let list_h = held_height.map(|h| {
                        (box_top + h - resize::FLOAT_RIM_PX - ui.cursor().top()).max(40.0)
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("wall_palette_list")
                        .max_height(list_h.unwrap_or(list_max_h))
                        .auto_shrink([false, list_h.is_none()])
                        .show(ui, |ui| {
                            ui.set_width(box_width);
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

                            if items.is_empty() {
                                let (row_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(box_width, 28.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().text(
                                    egui::pos2(row_rect.left() + 12.0, row_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    "no match",
                                    egui::FontId::proportional(12.5),
                                    egui::Color32::from_rgb(0x6b, 0x73, 0x83),
                                );
                                return;
                            }

                            for (idx, item) in items.iter().enumerate() {
                                let row_h = 28.0;
                                let (row_rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(box_width, row_h),
                                    egui::Sense::click(),
                                );
                                if pointer_moved && resp.hovered() {
                                    state.palette.selected = idx;
                                }
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    chosen_row = Some(idx);
                                }

                                if ui.is_rect_visible(row_rect) {
                                    if idx == state.palette.selected {
                                        ui.painter().rect_filled(
                                            row_rect,
                                            egui::CornerRadius::ZERO,
                                            egui::Color32::from_rgb(0x1b, 0x21, 0x30),
                                        );
                                    }

                                    let pad_left = 12.0 + f32::from(item.depth) * 14.0;
                                    let fg = parse_hex_color(item.label_color())
                                        .unwrap_or(egui::Color32::from_rgb(0xe6, 0xe9, 0xef));
                                    let has_prefix = matches!(
                                        item.kind,
                                        PaletteItemKind::Group { .. }
                                            | PaletteItemKind::Agent { .. }
                                    );
                                    let mut label_x = row_rect.left() + pad_left;
                                    if has_prefix {
                                        let icon_rect = egui::Rect::from_min_size(
                                            egui::pos2(label_x, row_rect.center().y - 6.0),
                                            egui::vec2(12.0, 12.0),
                                        );
                                        paint_item_prefix(ui.painter(), icon_rect, item, fg);
                                        label_x += 15.0;
                                    }

                                    // Structural: a palette row is one fixed line in a list run by
                                    // the keyboard; a cut label or detail hovers whole.
                                    // The detail on the right takes up to 52% of the row.
                                    let max_detail_w = box_width * 0.52;
                                    let mut detail_left = row_rect.right() - 12.0;
                                    let mut cut = false;
                                    if !item.detail.is_empty() {
                                        let (galley, detail_cut) = elide_galley(
                                            ui.painter(),
                                            &item.detail,
                                            egui::FontId::monospace(11.5),
                                            egui::Color32::from_rgb(0x6b, 0x73, 0x83),
                                            max_detail_w,
                                        );
                                        cut |= detail_cut;
                                        detail_left = row_rect.right() - 12.0 - galley.size().x;
                                        ui.painter().galley(
                                            egui::pos2(
                                                detail_left,
                                                row_rect.center().y - galley.size().y * 0.5,
                                            ),
                                            galley,
                                            egui::Color32::from_rgb(0x6b, 0x73, 0x83),
                                        );
                                    }

                                    let label_max_w = (detail_left - 12.0 - label_x).max(24.0);
                                    let (label_galley, label_cut) = elide_galley(
                                        ui.painter(),
                                        &item.label,
                                        egui::FontId::proportional(12.5),
                                        fg,
                                        label_max_w,
                                    );
                                    cut |= label_cut;
                                    if cut {
                                        let whole = if item.detail.is_empty() {
                                            item.label.clone()
                                        } else {
                                            format!("{}\n{}", item.label, item.detail)
                                        };
                                        resp.clone().on_hover_text(keycaps_for_fonts(&whole));
                                    }
                                    ui.painter().galley(
                                        egui::pos2(
                                            label_x,
                                            row_rect.center().y - label_galley.size().y * 0.5,
                                        ),
                                        label_galley,
                                        fg,
                                    );
                                }
                            }
                        });
                }
            });

            // The edges that resize it: the sides its width (it stays
            // centred), the bottom its height.
            resize::grips(
                ui,
                &mut state.resize,
                &ResizeSpec {
                    verb: "wall.palette",
                    side: DockSide::Float,
                    rect: framed.response.rect,
                    limits: PALETTE_LIMITS,
                    viewport,
                    centered: true,
                },
                out,
            );
        });
    modal_rect = modal_rect.union(area_resp.response.rect);
    state.last_rect = Some(modal_rect);

    if cancel_confirm_clicked {
        state.pending_confirm = None;
        return;
    }

    if confirm_clicked {
        if let Some(confirm) = state.pending_confirm.take() {
            out.push(confirm.cmd_line);
            if confirm.close {
                state.close();
            }
        }
        return;
    }

    // Handle Escape (`P-panels.md`: Escape cancels pending confirm, or clears the search then closes).
    if esc_pressed {
        state.error = None;
        if state.pending_confirm.is_some() {
            state.pending_confirm = None;
        } else if state.palette.mode == PaletteMode::Find && !state.palette.query.is_empty() {
            state.palette.set_query("");
        } else {
            state.close();
        }
        return;
    }

    if let Some(idx) = chosen_row {
        state.pending_confirm = None;
        let effect = state.palette.choose_at(&input.snapshot, idx);
        dispatch_effect(state, effect, out);
        return;
    }

    if enter_pressed {
        if state.pending_confirm.is_some() {
            // Ignore key auto-repeat (`repeat: true`) so holding Enter never confirms blind.
            if enter_fresh {
                if let Some(confirm) = state.pending_confirm.take() {
                    out.push(confirm.cmd_line);
                    if confirm.close {
                        state.close();
                    }
                }
            }
            return;
        }
        let effect = state.palette.submit(&input.snapshot);
        dispatch_effect(state, effect, out);
        return;
    }

    if scrim_clicked {
        let click_pos = ctx.input(|i| i.pointer.interact_pos());
        if !click_pos.is_some_and(|p| modal_rect.contains(p)) {
            state.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wall_core::config::GroupLayout;
    use wall_core::input::Platform;
    use wall_core::palette::{PaletteGroup, PaletteTerminal};
    use wall_core::sidebar::{BusAgentInput, BusSnapshot};

    fn sample_input() -> PaletteInput {
        PaletteInput::from(sample_snapshot())
    }

    #[test]
    fn practice_saves_and_closing_answers_confirm_and_comments_run() {
        let route = |line: &str| {
            let cmd: Vec<String> = line.split_whitespace().map(str::to_string).collect();
            classify_person_destructive(&cmd)
        };
        for line in [
            "wall.practice.edit rules/x.md --base b --why w -- text",
            "wall.practice.answer 7 accept",
            "wall.practice.answer 7 decline -- no",
            "wall.practice.answer 7 withdraw",
        ] {
            assert!(
                matches!(route(line), Some(DestructiveRoute::Confirm { .. })),
                "{line} confirms"
            );
        }
        assert!(route("wall.practice.answer 7 comment -- looks right").is_none());
        assert!(route("wall.practice.propose rules/x.md --why w -- shorter").is_none());
    }

    fn sample_snapshot() -> PaletteSnapshot {
        PaletteSnapshot {
            terminals: vec![
                PaletteTerminal {
                    id: "t1".to_string(),
                    name: "api-server".to_string(),
                    named: true,
                    group: Some("g1".to_string()),
                    hidden: false,
                    preview: "Listening on 3000".to_string(),
                    attached: None,
                },
                PaletteTerminal {
                    id: "t2".to_string(),
                    name: "bg-worker".to_string(),
                    named: false,
                    group: None,
                    hidden: true,
                    preview: "sleeping".to_string(),
                    attached: None,
                },
            ],
            groups: vec![PaletteGroup {
                id: "g1".to_string(),
                name: "Backend".to_string(),
                named: true,
                layout: GroupLayout::Stack,
                columns: 2,
                members: vec!["t1".to_string()],
            }],
            focused_id: Some("t1".to_string()),
            selection: Vec::new(),
            sidebar_open: false,
            settings_open: false,
            snap: true,
            grid_show: false,
            platform: Platform::Mac,
            relay_port: None,
            bus: BusSnapshot {
                host: "mac".to_string(),
                reason: String::new(),
                agents: vec![BusAgentInput {
                    name: "lead".to_string(),
                    host: "mac".to_string(),
                    live: true,
                    status: "waiting".to_string(),
                    attached: Some(true),
                    detail: "idle".to_string(),
                    ..BusAgentInput::default()
                }],
                ..BusSnapshot::default()
            },
        }
    }

    fn raw_with_events(size: egui::Vec2, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        }
    }

    fn key_press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn palette_lays_out_across_viewport_sizes_including_empty_and_no_match() {
        let ctx = egui::Context::default();
        let mut state = PaletteState::default();
        state.open_find();
        let empty_input = PaletteInput::default();
        let mut out = Vec::new();

        for size in [
            egui::vec2(220.0, 160.0),
            egui::vec2(800.0, 600.0),
            egui::vec2(1920.0, 1080.0),
        ] {
            let full = crate::ui::headless_pass(&ctx, raw_with_events(size, Vec::new()), |ui| {
                show(ui.ctx(), &mut state, &empty_input, &mut out);
            });
            assert!(state.wants_keyboard());
            assert!(
                !full.shapes.is_empty(),
                "open palette must draw shapes at {size:?}"
            );
        }

        // Unmatched query renders the "no match" row rather than nothing.
        state.palette.set_query("zzzz-nonexistent-query");
        let full = crate::ui::headless_pass(
            &ctx,
            raw_with_events(egui::vec2(800.0, 600.0), Vec::new()),
            |ui| {
                show(ui.ctx(), &mut state, &empty_input, &mut out);
            },
        );
        assert!(!full.shapes.is_empty());
        assert!(out.is_empty());
    }

    #[test]
    fn typing_query_arrows_and_enter_emit_expected_verb_and_escape_clears_then_closes() {
        let ctx = egui::Context::default();
        let input = sample_input();
        let mut state = PaletteState::default();
        state.open_find();
        let mut out = Vec::new();

        // Type "bg-worker" and press Enter in a single frame -> reveals hidden terminal t2 and closes!
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(
                egui::vec2(1024.0, 768.0),
                vec![
                    egui::Event::Text("bg-worker".to_string()),
                    key_press(egui::Key::Enter),
                ],
            ),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(out, vec!["wall.reveal t2"]);
        assert!(!state.open);

        // Re-open: ArrowDown from index 0 ("Backend" group) to index 1 ("t1"), then Enter -> reveals t1.
        out.clear();
        state.open_find();
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(
                egui::vec2(1024.0, 768.0),
                vec![key_press(egui::Key::ArrowDown), key_press(egui::Key::Enter)],
            ),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(out, vec!["wall.reveal t1"]);
        assert!(!state.open);

        // Re-open, type a filter, press Escape -> clears filter first, keeps palette open;
        // second Escape closes the palette!
        out.clear();
        state.open_find();
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(
                egui::vec2(1024.0, 768.0),
                vec![egui::Event::Text("lead".to_string())],
            ),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.palette.query, "lead");
        assert!(state.open);

        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(
                egui::vec2(1024.0, 768.0),
                vec![key_press(egui::Key::Escape)],
            ),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.palette.query, "");
        assert!(state.open, "first Escape clears non-empty search");

        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(
                egui::vec2(1024.0, 768.0),
                vec![key_press(egui::Key::Escape)],
            ),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert!(!state.open, "second Escape closes palette");
        assert!(out.is_empty());
    }

    fn click_at(
        ctx: &egui::Context,
        vp: egui::Vec2,
        pos: egui::Pos2,
        state: &mut PaletteState,
        input: &PaletteInput,
        out: &mut Vec<String>,
    ) {
        let _ = crate::ui::headless_pass(
            ctx,
            raw_with_events(
                vp,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            |ui| show(ui.ctx(), state, input, out),
        );
        let _ = crate::ui::headless_pass(
            ctx,
            raw_with_events(
                vp,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            |ui| show(ui.ctx(), state, input, out),
        );
    }

    #[test]
    fn simulated_pointer_click_on_row_emits_verb_and_scrim_click_closes() {
        let ctx = egui::Context::default();
        let input = sample_input();
        let mut state = PaletteState::default();
        state.open_find();
        let mut out = Vec::new();
        let vp = egui::vec2(1000.0, 700.0);

        // Two warm passes settle Area's first-frame sizing pass and populate WidgetRects.
        for _ in 0..2 {
            let _ = crate::ui::headless_pass(&ctx, raw_with_events(vp, Vec::new()), |ui| {
                show(ui.ctx(), &mut state, &input, &mut out);
            });
        }

        // Box top = 700 * 0.14 = 98; input height = ~40 + 1px border => row 0 sits around y = 152, x = 500.
        click_at(
            &ctx,
            vp,
            egui::pos2(500.0, 152.0),
            &mut state,
            &input,
            &mut out,
        );
        assert_eq!(out, vec!["wall.group.frame g1"]);
        assert!(!state.open);

        // Re-open and click outside the modal on the scrim (top-left 10, 10) -> closes with no verb.
        out.clear();
        state.open_find();
        for _ in 0..2 {
            let _ = crate::ui::headless_pass(&ctx, raw_with_events(vp, Vec::new()), |ui| {
                show(ui.ctx(), &mut state, &input, &mut out);
            });
        }
        click_at(
            &ctx,
            vp,
            egui::pos2(10.0, 10.0),
            &mut state,
            &input,
            &mut out,
        );
        assert!(!state.open);
        assert!(out.is_empty());
    }

    /// F2: Person-initiated destructive verbs submitted via the palette require confirmation
    /// (`Esc` cancels, second `Enter` executes), and `wall.fleet.prune <days>` routes through
    /// the Fleet Data tab's `--dry-run` preview first instead of deleting immediately.
    #[test]
    fn destructive_verbs_in_palette_confirm_first_and_prune_runs_dry_run() {
        let ctx = egui::Context::default();
        let input = sample_input();
        let vp = egui::vec2(1000.0, 700.0);

        for destructive in [
            "wall.agent.cleanup worker",
            "wall.task.update hub-t8 --state cancelled",
            "wall.task.update hub-t8 \"--state= cancelled \"",
            "wall.fleet.untrack --force agy:sess-1",
            "wall.friction.resolve 14 fixed",
        ] {
            let mut state = PaletteState::default();
            state.open_find();
            state.palette.set_query(destructive);
            let mut out = Vec::new();

            // First Enter arms pending_confirm without executing.
            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert!(
                out.is_empty(),
                "destructive verb `{destructive}` must not execute on first Enter"
            );
            assert!(
                state.pending_confirm.is_some(),
                "destructive verb `{destructive}` must show confirmation banner"
            );
            assert!(state.open);

            // Auto-repeat Enter (`repeat: true`) MUST NOT confirm a destructive action!
            let repeat_enter = egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = crate::ui::headless_pass(&ctx, raw_with_events(vp, vec![repeat_enter]), |ui| {
                show(ui.ctx(), &mut state, &input, &mut out)
            });
            assert!(
                out.is_empty(),
                "repeat Enter must not confirm `{destructive}`"
            );
            assert!(state.pending_confirm.is_some());

            // Escape cancels the confirmation without emitting or closing.
            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![key_press(egui::Key::Escape)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert!(state.pending_confirm.is_none());
            assert!(out.is_empty());
            assert!(state.open);

            // Re-arm and press fresh Enter (after releasing the prior Enter) -> executes and closes.
            let enter_release = egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![enter_release.clone(), key_press(egui::Key::Enter)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert!(state.pending_confirm.is_some());
            assert!(out.is_empty());

            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![enter_release, key_press(egui::Key::Enter)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert_eq!(out.len(), 1, "confirmed `{destructive}` should emit once");
            assert!(!state.open);
        }

        // `wall.fleet.prune 14` opens Data tab and runs `--dry-run --preview` first (never deletes directly).
        let mut state = PaletteState::default();
        state.open_find();
        state.palette.set_query("wall.fleet.prune 14");
        let mut out = Vec::new();
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(
            out,
            vec![
                "wall.fleet.open data".to_string(),
                "wall.fleet.prune 14 --dry-run --preview".to_string(),
            ]
        );
        assert!(!state.open);
    }

    #[test]
    fn palette_ui_unclosed_quote_shows_error_and_runs_nothing() {
        let ctx = egui::Context::default();
        let input = sample_input();
        let vp = egui::vec2(1000.0, 700.0);

        let mut state = PaletteState::default();
        state.open_find();
        state.palette.set_query("wall.config focusForBot \"");
        let mut out = Vec::new();

        // Enter on the dim `unclosed quote` row reports the error inline, runs nothing,
        // and keeps the palette open so the user can fix the typo.
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert!(out.is_empty(), "unclosed quote must run nothing: {out:?}");
        assert!(state.open, "palette should stay open after unclosed quote");
        assert_eq!(state.error.as_deref(), Some("unclosed quote"));

        // Escape clears the query and the inline error without closing the palette.
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Escape)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert!(state.open);
        assert!(state.palette.query.is_empty());
        assert_eq!(state.error, None);
    }

    #[test]
    fn palette_ui_arrow_navigation_clears_inline_error_banner() {
        let ctx = egui::Context::default();
        let mut snap = sample_snapshot();
        snap.terminals[0].preview = "wall.config focusForBot \"bot\"".to_string();
        let input = PaletteInput::from(snap);
        let vp = egui::vec2(1000.0, 700.0);

        let mut state = PaletteState::default();
        state.open_find();
        state.palette.set_query("wall.config focusForBot \"");
        let mut out = Vec::new();

        let err_text_count = |full: &egui::FullOutput| {
            crate::test_support::collect_shape_texts(&full.shapes)
                .iter()
                .filter(|t| t.as_str() == "unclosed quote")
                .count()
        };

        // Enter on row 0 (dim error row) sets the inline error banner.
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.error.as_deref(), Some("unclosed quote"));
        assert_eq!(state.palette.selected, 0);

        // Next paint while the error is active paints both the dimmed row detail and the banner.
        let banner_frame = crate::ui::headless_pass(&ctx, raw_with_events(vp, vec![]), |ui| {
            show(ui.ctx(), &mut state, &input, &mut out)
        });
        assert_eq!(
            err_text_count(&banner_frame),
            2,
            "error banner should paint alongside the dimmed error row before navigation"
        );

        // ArrowDown navigates to row 1 and clears the inline error banner BEFORE paint on the
        // same frame (only the dimmed row detail remains painted, not the banner).
        let down_frame = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::ArrowDown)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.error, None);
        assert_eq!(state.palette.selected, 1);
        assert_eq!(
            err_text_count(&down_frame),
            1,
            "ArrowDown must clear the inline error banner before painting that frame"
        );

        // Navigate back to row 0, trigger the error again, and confirm ArrowUp also clears it
        // before paint on the same frame.
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::ArrowUp)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.palette.selected, 0);
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.error.as_deref(), Some("unclosed quote"));
        let banner_again = crate::ui::headless_pass(&ctx, raw_with_events(vp, vec![]), |ui| {
            show(ui.ctx(), &mut state, &input, &mut out)
        });
        assert_eq!(err_text_count(&banner_again), 2);
        let up_frame = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::ArrowUp)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.error, None);
        assert_eq!(
            err_text_count(&up_frame),
            1,
            "ArrowUp must clear the inline error banner before painting that frame"
        );
    }

    #[test]
    fn palette_ui_runs_verbatim_note_verbs_with_lone_quotes_verbatim() {
        let ctx = egui::Context::default();
        let input = sample_input();
        let vp = egui::vec2(1000.0, 700.0);

        // 1. A `--`-tail verb (`wall.practice.propose`, which runs without a confirm) with a
        //    lone quote emits verbatim (no extra quoting/escaping).
        let mut state = PaletteState::default();
        state.open_find();
        state
            .palette
            .set_query("wall.practice.propose rules/a.md -- use 5\" pipe");
        let mut out = Vec::new();
        let _ = crate::ui::headless_pass(
            &ctx,
            raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
            |ui| show(ui.ctx(), &mut state, &input, &mut out),
        );
        assert_eq!(state.error, None);
        assert!(!state.open);
        assert_eq!(
            out,
            vec!["wall.practice.propose rules/a.md -- use 5\" pipe"]
        );

        // 2. `wall.friction.resolve` (both bare and `--` forms) with a lone quote confirms and
        //    emits the exact verbatim line without corrupting the lone quote.
        let enter_release = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for line in [
            "wall.friction.resolve 14 fixed the 5\" pipe",
            "wall.friction.resolve 14 5\" pipe",
            "wall.friction.resolve 14 \"pipe",
            "wall.friction.resolve 14 -- fixed the 5\" pipe",
        ] {
            let mut state = PaletteState::default();
            state.open_find();
            state.palette.set_query(line);
            let mut out = Vec::new();
            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![key_press(egui::Key::Enter)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert_eq!(state.error, None);
            assert!(out.is_empty());
            let confirm = state
                .pending_confirm
                .as_ref()
                .expect("wall.friction.resolve should arm confirm banner");
            assert_eq!(confirm.cmd_line, line);

            let _ = crate::ui::headless_pass(
                &ctx,
                raw_with_events(vp, vec![enter_release.clone(), key_press(egui::Key::Enter)]),
                |ui| show(ui.ctx(), &mut state, &input, &mut out),
            );
            assert_eq!(out, vec![line]);
            assert!(!state.open);
        }
    }

    /// t96 cut 2 review: a palette row cut to its line shows its label whole on hover; a row
    /// that fits gets no extra hover.
    #[test]
    fn a_cut_palette_row_hovers_whole_and_a_row_that_fits_does_not() {
        let long =
            "api-server-with-a-name-far-longer-than-a-palette-row-has-room-for-at-this-width";
        let mut snap = sample_snapshot();
        snap.terminals[0].name = long.to_string();
        let input = PaletteInput::from(snap);
        let ctx = crate::test_support::make_ctx();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let mut state = PaletteState::default();
        state.open_find();
        let mut out = Vec::new();
        let size = egui::vec2(520.0, 600.0);
        let mut t = 0.0;
        let mut frame = |state: &mut PaletteState, events: Vec<egui::Event>| {
            t += 0.1;
            let mut raw = raw_with_events(size, events);
            raw.time = Some(t);
            let full = crate::ui::headless_pass(&ctx, raw, |ui| {
                show(ui.ctx(), state, &input, &mut out);
            });
            let mut texts = Vec::new();
            for cs in &full.shapes {
                if let egui::epaint::Shape::Text(t) = &cs.shape {
                    texts.push((t.galley.text().to_string(), t.visual_bounding_rect()));
                }
            }
            texts
        };
        for _ in 0..3 {
            let _ = frame(&mut state, Vec::new());
        }
        let shown = frame(&mut state, Vec::new());
        let row_of = |shown: &[(String, egui::Rect)], prefix: &str| {
            shown
                .iter()
                .find(|(s, _)| s.starts_with(prefix))
                .map(|(_, r)| r.center())
                .unwrap_or_else(|| panic!("no row {prefix:?}: {shown:#?}"))
        };
        let count = |shown: &[(String, egui::Rect)], text: &str| {
            shown.iter().filter(|(s, _)| s.contains(text)).count()
        };
        type Frame<'a> =
            dyn FnMut(&mut PaletteState, Vec<egui::Event>) -> Vec<(String, egui::Rect)> + 'a;
        let hover = |state: &mut PaletteState, frame: &mut Frame<'_>, at: egui::Pos2| {
            let mut shown = Vec::new();
            for _ in 0..3 {
                shown = frame(state, vec![egui::Event::PointerMoved(at)]);
            }
            shown
        };
        let cut_at = row_of(&shown, "api-server-with");
        let unhovered = count(&shown, long);
        let hovered = hover(&mut state, &mut frame, cut_at);
        assert!(
            count(&hovered, long) > unhovered,
            "the cut label hovers whole ({unhovered} before): {hovered:#?}"
        );
        let fits_at = row_of(&shown, "bg-worker");
        let before = count(&shown, "bg-worker");
        let hovered = hover(&mut state, &mut frame, fits_at);
        assert_eq!(
            count(&hovered, "bg-worker"),
            before,
            "no extra hover on a row that fits"
        );
    }
}
